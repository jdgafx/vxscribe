// Live words for a recording made on this phone: while it records, the microphone is also
// streamed to the desktop in real time (16 kHz 16-bit PCM in numbered 100 ms frames over
// /ws/live, the extension's protocol) as a live-words session (`mirror: true`). The desktop
// transcribes it as it arrives and every viewer (this phone, the dashboard) shows the words.
//   - The recording itself is not this stream: MediaRecorder keeps every second on the phone
//     (recorder.js) and uploads it, also when offline. Nothing here can stop or slow it: every
//     failure only turns live words off.
//   - A dropped connection reconnects with backoff and resends the frames the desktop has not
//     acknowledged (up to 5 minutes of them are kept in memory). A longer outage, or a desktop
//     that no longer knows the session, continues as a new live-words session.
(function (root) {
  const SAMPLE_RATE = 16000;
  const FRAME_SAMPLES = 1600; // 100 ms
  const MAX_QUEUE = 3000; // 5 minutes of frames
  const STOP_WAIT_MS = 20000;

  function toFrame(seq, samples) {
    const out = new ArrayBuffer(4 + FRAME_SAMPLES * 2);
    const view = new DataView(out);
    view.setUint32(0, seq, true);
    for (let i = 0; i < FRAME_SAMPLES; i++) {
      const v = Math.max(-1, Math.min(1, samples[i] || 0));
      view.setInt16(4 + i * 2, v < 0 ? Math.round(v * 0x8000) : Math.round(v * 0x7fff), true);
    }
    return out;
  }

  /**
   * Start the tap on an open microphone stream. Resolves to a tap ({ stop, state }) or null when
   * this browser cannot do it; never rejects.
   */
  async function start({ stream, kind, title, startedAt, token, onState = () => {} }) {
    let ctx = null;
    try {
      if (!root.AudioWorkletNode || !root.WebSocket) throw new Error("this browser has no AudioWorklet");
      ctx = new AudioContext({ sampleRate: SAMPLE_RATE, latencyHint: "interactive" });
      await ctx.audioWorklet.addModule("/live-worklet.js");
      const source = ctx.createMediaStreamSource(stream);
      const mono = ctx.createGain();
      mono.channelCount = 1;
      mono.channelCountMode = "explicit";
      mono.channelInterpretation = "speakers";
      const node = new AudioWorkletNode(ctx, "vx-tap", {
        numberOfInputs: 1, numberOfOutputs: 1, outputChannelCount: [1],
        channelCount: 1, channelCountMode: "explicit",
        processorOptions: { block: FRAME_SAMPLES },
      });
      const sink = ctx.createGain();
      sink.gain.value = 0;
      source.connect(mono).connect(node);
      node.connect(sink).connect(ctx.destination); // keeps the graph pulled; outputs silence
      if (ctx.state === "suspended") await ctx.resume().catch(() => {});
      return new Tap({ ctx, node, kind, title, startedAt, token, onState });
    } catch (err) {
      console.warn("live words unavailable:", err);
      try { await ctx?.close(); } catch {}
      onState({ live: false, note: `Live words are not available in this browser (${err.message}); the recording is saved as usual.` });
      return null;
    }
  }

  class Tap {
    constructor({ ctx, node, kind, title, startedAt, token, onState }) {
      Object.assign(this, { ctx, node, title, startedAt, token, onState });
      this.mode = kind === "think" ? "think" : "dictation";
      this.newSession();
      this.stopping = false;
      this.done = false;
      this.retry = 0;
      node.port.onmessage = ({ data }) => this.onSamples(data);
      this.connect();
    }

    newSession() {
      this.id = crypto.randomUUID();
      this.queue = []; // [{ seq, buf }] not yet acknowledged, oldest first
      this.next = 0; // seq of the next frame made
      this.sentTo = 0; // frames below this were sent on the current socket
      this.ready = false;
    }

    onSamples({ samples, flushed }) {
      if (samples.length) {
        let padded = samples;
        if (samples.length !== FRAME_SAMPLES) (padded = new Float32Array(FRAME_SAMPLES)).set(samples); // the last, part-filled block
        this.queue.push({ seq: this.next, buf: toFrame(this.next, padded) });
        this.next += 1;
        if (this.queue.length > MAX_QUEUE) this.queue.shift(); // too long offline: the gap restarts live words
        this.pump();
      }
      if (flushed) this.flushed?.();
    }

    state(live, note) {
      try { this.onState({ live, note }); } catch {}
    }

    connect() {
      if (this.done) return;
      const proto = location.protocol === "https:" ? "wss" : "ws";
      const protocols = this.token ? ["vx-live", `vx-bearer.${this.token}`] : ["vx-live"];
      let ws;
      try { ws = new WebSocket(`${proto}://${location.host}/ws/live`, protocols); } catch { return this.reconnect(); }
      ws.binaryType = "arraybuffer";
      this.ws = ws;
      this.ready = false;
      ws.onopen = () => {
        ws.send(JSON.stringify({
          session_id: this.id, mode: this.mode, title: this.title, started_at: this.startedAt,
          sample_rate: SAMPLE_RATE, frame_ms: 100, mirror: true,
        }));
      };
      ws.onmessage = (event) => {
        let msg;
        try { msg = JSON.parse(event.data); } catch { return; }
        this.onMessage(msg);
      };
      ws.onclose = () => {
        if (this.ws === ws) this.ws = null;
        this.ready = false;
        if (!this.done) {
          this.state(false, "Live words paused: can't reach your computer. The recording is still saved on this phone.");
          this.reconnect();
        }
      };
    }

    reconnect() {
      if (this.done) return;
      const wait = Math.min(10000, 500 * 2 ** Math.min(this.retry++, 5)) * (0.5 + Math.random() * 0.5);
      clearTimeout(this.timer);
      this.timer = setTimeout(() => this.connect(), wait);
    }

    /** Continue as a new live-words session (the desktop lost frames this phone no longer has). */
    restart() {
      const kept = this.queue.map((f) => f.buf);
      this.newSession();
      // The audio still queued goes to the new session, renumbered from 0.
      for (const buf of kept) {
        new DataView(buf).setUint32(0, this.next, true);
        this.queue.push({ seq: this.next, buf });
        this.next += 1;
      }
      try { this.ws?.close(); } catch {}
    }

    resendFrom(from) {
      const oldest = this.queue.length ? this.queue[0].seq : this.next;
      if (from < oldest) return this.restart();
      this.sentTo = from;
      this.pump();
    }

    onMessage(msg) {
      switch (msg.type) {
        case "ready":
          if (msg.status === "finalized") return this.done || this.stopping ? this.finish() : this.restart();
          this.retry = 0;
          this.ready = true;
          this.ack(msg.next_seq);
          this.state(true, null);
          this.resendFrom(msg.next_seq);
          break;
        case "ack":
          this.ack(msg.next_seq);
          break;
        case "resend":
          this.resendFrom(msg.from);
          break;
        case "error":
          if (msg.fatal) {
            this.state(false, `Live words stopped: ${msg.message}. The recording is saved on this phone.`);
            this.finish();
          }
          break;
        case "finalized":
          this.finish();
          break;
        default:
      }
    }

    ack(next) {
      while (this.queue.length && this.queue[0].seq < next) this.queue.shift();
      this.acked = next;
      if (this.stopping) this.maybeSendStop();
    }

    pump() {
      const ws = this.ws;
      if (!ws || !this.ready || ws.readyState !== WebSocket.OPEN) return;
      for (const f of this.queue) {
        if (f.seq < this.sentTo) continue;
        ws.send(f.buf);
        this.sentTo = f.seq + 1;
      }
      if (this.stopping) this.maybeSendStop();
    }

    maybeSendStop() {
      const ws = this.ws;
      if (this.stopSent || !this.flushDone || !ws || !this.ready || this.sentTo < this.next) return;
      ws.send(JSON.stringify({ type: "stop", frames: this.next }));
      this.stopSent = true;
    }

    /** Stop: release the audio graph at once; send what is left and let the desktop finish the words. */
    async stop() {
      if (this.stopping) return;
      this.stopping = true;
      await new Promise((r) => {
        this.flushed = r;
        try { this.node.port.postMessage({ type: "flush" }); } catch { r(); }
        setTimeout(r, 500);
      });
      this.flushDone = true;
      try { this.node.disconnect(); } catch {}
      try { await this.ctx.close(); } catch {}
      this.pump();
      this.maybeSendStop();
      setTimeout(() => this.finish(), STOP_WAIT_MS);
    }

    finish() {
      if (this.done) return;
      this.done = true;
      clearTimeout(this.timer);
      try { this.ws?.close(); } catch {}
      if (!this.stopping) {
        try { this.node.disconnect(); } catch {}
        this.ctx.close().catch(() => {});
      }
    }
  }

  root.VxLiveTap = { start };
})(self);
