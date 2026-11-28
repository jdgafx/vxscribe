// The recorder. Runs in the offscreen document so it keeps going when the popup closes.
//
// Microphone (with the browser's echo cancellation, noise suppression and auto gain) -> channel 0;
// the meeting tab (tabCapture) -> channel 1 and back to the speakers so you still hear it.
// Both are resampled to 16 kHz by the AudioContext, gated by the speech detector, cut into
// 100 ms frames, saved to IndexedDB and streamed to the daemon (lib/uplink.js).

import { VadGate, drainTail } from './lib/vad.js';
import { FrameAssembler, SAMPLE_RATE, SAMPLES_PER_FRAME } from './lib/pcm.js';
import { Uplink } from './lib/uplink.js';
import { IdbFrameStore } from './lib/frame-store.js';
import { LiveTranscript } from './lib/transcript.js';
import { stopStreams, releaseCapture } from './lib/media.js';

const store = new IdbFrameStore();
let rec = null; // the current session: { session, uplink, transcript, capture, status, ... }

function report(message) {
  chrome.runtime.sendMessage({ type: 'log', source: 'offscreen', message: String(message) }).catch(() => {});
}
window.addEventListener('error', (e) => report(e.message));
window.addEventListener('unhandledrejection', (e) => report(e.reason?.stack || e.reason));
// The document is going away (closed, extension reloaded or crashed): let go of the microphone
// now. Frames already taken are in IndexedDB and are sent after a restart.
window.addEventListener('pagehide', () => {
  const c = rec?.capture;
  if (rec) rec.capture = null;
  releaseCapture(c);
});

function emit(event) {
  if (rec) {
    if (event.type === 'transcript') rec.transcript.apply(event);
    if (event.type === 'ready') rec.transcript.reset(event.finals || []);
    if (event.type === 'status') rec.deepgram = event;
    if (event.type === 'uplink') rec.uplinkState = event.state;
  }
  chrome.runtime.sendMessage({ type: 'live-event', event: { ...event, session_id: event.session_id || rec?.session.id } }).catch(() => {});
}

function micConstraints() {
  return {
    audio: {
      echoCancellation: true,
      noiseSuppression: true,
      autoGainControl: true,
      channelCount: 1,
    },
    video: false,
  };
}

async function tabStream(streamId) {
  return navigator.mediaDevices.getUserMedia({
    audio: { mandatory: { chromeMediaSource: 'tab', chromeMediaSourceId: streamId } },
    video: false,
  });
}

/** A mono node feeding one input of the merger. */
function monoInput(ctx, stream) {
  const source = ctx.createMediaStreamSource(stream);
  const mono = ctx.createGain();
  mono.channelCount = 1;
  mono.channelCountMode = 'explicit';
  mono.channelInterpretation = 'speakers';
  source.connect(mono);
  return { source, mono };
}

/** False once Stop was pressed (or the session closed) while the devices were opening. */
function stillWanted(r) {
  return rec === r && r.status !== 'saving';
}

/** Open the microphone (and the tab) only now, on Record. Anything that fails after that
 *  releases them again before the error goes on, so a failed start never leaves the mic open.
 *  Returns false when Stop came in while they were opening: they are closed again at once and
 *  nothing is recorded (the session is already being saved, so this is not a failed start). */
async function startCapture(streamId) {
  const r = rec;
  if (!r) return false;
  const mode = r.session.mode;
  const mic = await navigator.mediaDevices.getUserMedia(micConstraints());
  let tab = null;
  let ctx = null;
  try {
    if (!stillWanted(r)) {
      stopStreams(mic);
      return false;
    }
    if (mode === 'meeting') {
      try {
        tab = await tabStream(streamId);
      } catch (err) {
        throw new Error(`Could not capture the tab's audio: ${err.message}`);
      }
      if (!stillWanted(r)) {
        stopStreams(mic, tab);
        return false;
      }
    }
    ctx = new AudioContext({ sampleRate: SAMPLE_RATE, latencyHint: 'playback' });
    await buildGraph(r, ctx, mic, tab);
  } catch (err) {
    const c = r.capture;
    r.capture = null;
    await releaseCapture(c || { mic, tab, ctx });
    stopStreams(mic, tab);
    if (!stillWanted(r)) return false;
    throw err;
  }
  // Stop came in while the graph was being built: close it again right away.
  if (!stillWanted(r)) {
    if (rec === r) await stopCapture();
    else {
      const c = r.capture;
      r.capture = null;
      await releaseCapture(c);
    }
    return false;
  }
  return true;
}

async function buildGraph(r, ctx, mic, tab) {
  const { session, settings } = r;
  const channels = session.mode === 'meeting' ? 2 : 1;
  await ctx.audioWorklet.addModule('capture-worklet.js');
  const merger = ctx.createChannelMerger(channels);
  const node = new AudioWorkletNode(ctx, 'vx-capture', {
    numberOfInputs: 1,
    numberOfOutputs: 1,
    outputChannelCount: [1],
    channelCount: channels,
    channelCountMode: 'explicit',
    channelInterpretation: 'discrete',
    processorOptions: { channels, block: SAMPLES_PER_FRAME },
  });
  const sink = ctx.createGain();
  sink.gain.value = 0;
  merger.connect(node);
  node.connect(sink).connect(ctx.destination); // keeps the graph pulled; outputs silence

  const micIn = monoInput(ctx, mic);
  micIn.mono.connect(merger, 0, 0);
  const capture = { ctx, merger, node, mic, micIn, tab: null, tabIn: null, playCtx: null, gates: null };
  r.capture = capture;
  if (tab) attachTabStream(tab);

  const gates = [new VadGate({ enabled: settings.gateMic })];
  if (channels === 2) gates.push(new VadGate({ enabled: settings.gateTab, snrDb: 6 }));
  capture.gates = gates;
  const levels = { at: 0 };
  const assembler = new FrameAssembler(channels, (bytes) => {
    r.uplink.push(bytes).catch((err) => report(`frame not queued: ${err.message}`));
  });
  r.assembler = assembler;
  node.port.onmessage = ({ data }) => {
    if (data.flushed) return capture.onFlushed?.(data.channels);
    const gated = data.channels.map((block, i) => gates[i].process(block));
    assembler.push(gated);
    const now = performance.now();
    if (now - levels.at > 250) {
      levels.at = now;
      const rms = data.channels.map((b) => Math.sqrt(b.reduce((a, v) => a + v * v, 0) / b.length));
      emit({ type: 'levels', rms, speaking: gates.map((g) => g.speaking), stats: r.uplink.stats });
    }
  };
  mic.getAudioTracks()[0].addEventListener('ended', () => {
    emit({ type: 'capture', event: 'mic-ended', message: 'The microphone stopped (unplugged or switched). Trying the default microphone again.' });
    reacquireMic().catch((err) => report(err));
  });
  if (r.status !== 'saving') r.status = 'recording';
}

async function reacquireMic() {
  for (let i = 0; i < 10 && rec?.capture; i++) {
    await new Promise((r) => setTimeout(r, 1000));
    if (!rec?.capture) return;
    let mic = null;
    try {
      mic = await navigator.mediaDevices.getUserMedia(micConstraints());
    } catch {
      continue;
    }
    // Stopped while the new microphone opened: it is not wanted, close it again.
    const c = rec?.capture;
    if (!c) {
      stopStreams(mic);
      return;
    }
    try {
      c.micIn.source.disconnect();
      stopStreams(c.mic);
      c.mic = mic;
      c.micIn = monoInput(c.ctx, mic);
      c.micIn.mono.connect(c.merger, 0, 0);
      emit({ type: 'capture', event: 'mic-restored' });
      return;
    } catch (err) {
      stopStreams(mic);
      report(`could not switch to the new microphone: ${err.message}`);
    }
  }
}

function attachTabStream(tab) {
  const c = rec.capture;
  if (c.tabIn) c.tabIn.source.disconnect();
  stopStreams(c.tab);
  if (c.playCtx) c.playCtx.close().catch(() => {});
  c.tab = tab;
  c.tabIn = monoInput(c.ctx, tab);
  c.tabIn.mono.connect(c.merger, 0, 1);
  // Capturing a tab mutes it for you; play it back at full quality through a normal context.
  c.playCtx = new AudioContext();
  c.playCtx.createMediaStreamSource(tab).connect(c.playCtx.destination);
  rec.tabEnded = false;
  tab.getAudioTracks()[0].addEventListener('ended', () => {
    // Tab closed or navigated away: channel 1 goes silent, the microphone keeps recording.
    rec.tabEnded = true;
    emit({ type: 'capture', event: 'tab-ended', message: 'The meeting tab stopped. The microphone is still recording; attach a tab again or stop.' });
  });
}

/** The worklet's part-filled block, or null if it does not answer in time. */
function flushWorklet(c) {
  return new Promise((resolve) => {
    const timer = setTimeout(() => resolve(null), 250);
    c.onFlushed = (channels) => {
      clearTimeout(timer);
      resolve(channels);
    };
    try {
      c.node.port.postMessage({ type: 'flush' });
    } catch {
      clearTimeout(timer);
      resolve(null);
    }
  });
}

async function stopCapture() {
  const r = rec;
  const c = r?.capture;
  if (!c) return;
  r.capture = null;
  // The microphone is let go at once; what the chain still holds (the worklet's part-filled block and the
  // speech gate's 200 ms pre-roll: the end of the last word) is sent before the recording closes.
  stopStreams(c.mic, c.tab);
  // A Stop that came while the microphone was opening has already closed the uplink: nothing more can be queued.
  const drain = Boolean(c.node && c.gates && r.assembler && !r.uplink?.stopping);
  const partial = drain ? await flushWorklet(c) : null;
  if (drain && r.assembler) drainTail(c.gates, r.assembler, partial); // queued before the contexts close
  await releaseCapture(c);
  // Keep the last partial frame: pad it to 100 ms with silence.
  const a = r.assembler;
  if (a && a.fill > 0 && !r.uplink?.stopping) a.push(Array.from({ length: a.channels }, () => new Float32Array(SAMPLES_PER_FRAME - a.fill)));
  r.assembler = null;
}

async function openSession(session, daemon, settings) {
  if (rec && rec.session.id !== session.id) throw new Error('another recording is open in the recorder');
  if (rec) {
    rec.settings = settings;
    return rec;
  }
  const r = { session, daemon, settings, transcript: new LiveTranscript(), status: 'connecting', deepgram: null, uplinkState: null };
  r.uplink = new Uplink({ session, store, daemon, onEvent: emit });
  rec = r;
  await r.uplink.init();
  r.uplink.start();
  return r;
}

function finishInBackground() {
  rec.status = 'saving';
  const session = rec.session;
  rec.uplink
    .stop()
    .then((msg) => {
      emit({ ...msg, type: 'finalized', session_id: session.id });
      rec = null;
    })
    .catch((err) => {
      report(`saving failed: ${err.message}`);
      emit({ type: 'error', message: `Saving failed: ${err.message}` });
    });
}

const handlers = {
  async start({ session, daemon, streamId, settings }) {
    const r = await openSession(session, daemon, settings);
    let capturing;
    try {
      capturing = await startCapture(streamId);
    } catch (err) {
      // Stop came in while the devices were opening and the session is being saved: whatever
      // failed here (the mic itself, say) must not cut that save short.
      if (r && (rec !== r || r.status === 'saving')) return { session: session.id, stopped: true };
      if (r && rec === r) {
        r.uplink.close();
        rec = null;
      }
      throw err;
    }
    // stopped: Stop was pressed while the microphone was opening; the session is saved without audio.
    return { session: session.id, stopped: !capturing };
  },
  async resume({ session, daemon, capture, finish, streamId, settings }) {
    const r = await openSession(session, daemon, settings);
    if (capture && !r.capture) await startCapture(streamId);
    if (finish && rec === r && r.status !== 'saving') {
      await stopCapture();
      finishInBackground();
    }
    return { status: rec === r ? r.status : 'saved' };
  },
  async stop() {
    if (!rec) throw new Error('nothing is recording');
    await stopCapture();
    finishInBackground();
    return { status: 'saving' };
  },
  async 'attach-tab'({ streamId }) {
    if (!rec?.capture || rec.session.mode !== 'meeting') throw new Error('no meeting recording to attach a tab to');
    const tab = await tabStream(streamId);
    if (!rec?.capture) {
      stopStreams(tab);
      throw new Error('the recording stopped before the tab was attached');
    }
    attachTabStream(tab);
    return {};
  },
  async snapshot() {
    if (!rec) return { session: null };
    return {
      session: rec.session,
      status: rec.status,
      tabEnded: Boolean(rec.tabEnded),
      deepgram: rec.deepgram,
      uplinkState: rec.uplinkState,
      stats: rec.uplink.stats,
      paragraphs: rec.transcript.paragraphs(),
      speakers: rec.transcript.speakers(),
    };
  },
};

chrome.runtime.onMessage.addListener((msg, _sender, sendResponse) => {
  if (msg.target !== 'offscreen') return false;
  const handler = handlers[msg.type];
  if (!handler) return false;
  handler(msg)
    .then((r) => sendResponse({ ok: true, ...(r || {}) }))
    .catch((err) => {
      report(err.message || err);
      sendResponse({ ok: false, error: err.message || String(err) });
    });
  return true;
});
