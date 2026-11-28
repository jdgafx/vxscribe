// The extension's side of /ws/live: numbered frames go to the daemon over a WebSocket that
// reconnects by itself. Every frame is saved locally first; on each (re)connection the daemon
// says how many frames it already holds and everything after that is replayed, so a drop of the
// connection, the daemon or the browser loses no audio and sends none twice.

import { Backoff } from './backoff.js';
import { encodeFrame, FRAME_MS, SAMPLE_RATE } from './pcm.js';

const HIGH_WATER = 512 * 1024; // pause sending while this much is still queued in the socket
const MEMORY_FRAMES = 600; // keep the last minute in memory; older unacked frames come from IndexedDB

export class Uplink {
  constructor({
    session, // { id, mode, title, url, startedAt }
    store,
    daemon, // { url: 'http://127.0.0.1:47821', token }
    connect = (url, protocols) => new WebSocket(url, protocols),
    onEvent = () => {},
    backoff = new Backoff(),
    // Wrapped: browsers throw "Illegal invocation" when timer functions are called as methods.
    timers = {
      setTimeout: (fn, ms) => setTimeout(fn, ms),
      clearTimeout: (id) => clearTimeout(id),
      setInterval: (fn, ms) => setInterval(fn, ms),
      clearInterval: (id) => clearInterval(id),
    },
    now = () => Date.now(),
    heartbeatMs = 10000,
    staleMs = 30000,
  }) {
    Object.assign(this, { session, store, daemon, connect, onEvent, backoff, timers, now, heartbeatMs, staleMs });
    this.nextSeq = 0; // next frame number to assign
    this.sentSeq = 0; // next frame to send on this connection
    this.ackedSeq = 0; // the daemon holds every frame below this, on disk
    this.mem = new Map();
    this.ws = null;
    this.ready = false;
    this.closed = false;
    this.finished = false;
    this.stopping = false;
    this.stopSent = false;
    this.pumping = false;
    this.pumpAgain = false;
    this.reconnectTimer = null;
    this.lastMessage = 0;
    this.stopWaiters = [];
  }

  /** Continue numbering after whatever an earlier run left in the local store. */
  async init() {
    const max = await this.store.maxSeq(this.session.id);
    this.nextSeq = Math.max(this.nextSeq, max + 1);
    return this;
  }

  get stats() {
    return {
      nextSeq: this.nextSeq,
      ackedSeq: this.ackedSeq,
      connected: this.ready,
      unconfirmedFrames: Math.max(0, this.nextSeq - this.ackedSeq),
    };
  }

  wsUrl() {
    return `${this.daemon.url.replace(/^http/, 'ws')}/ws/live`;
  }

  start() {
    this.closed = false;
    this.connectNow();
    this.heartbeat = this.timers.setInterval(() => this.checkHealth(), this.heartbeatMs);
  }

  connectNow() {
    this.reconnectTimer = null;
    if (this.closed || this.finished) return;
    let ws;
    try {
      ws = this.connect(this.wsUrl(), ['vx-live', `vx-bearer.${this.daemon.token}`]);
    } catch (err) {
      this.onEvent({ type: 'uplink', state: 'error', message: String(err) });
      this.scheduleReconnect();
      return;
    }
    this.ws = ws;
    ws.binaryType = 'arraybuffer';
    ws.onopen = () => {
      this.lastMessage = this.now();
      ws.send(
        JSON.stringify({
          type: 'hello',
          session_id: this.session.id,
          mode: this.session.mode,
          title: this.session.title,
          url: this.session.url,
          started_at: this.session.startedAt,
          sample_rate: SAMPLE_RATE,
          frame_ms: FRAME_MS,
        }),
      );
    };
    ws.onmessage = (ev) => this.onMessage(ws, ev).catch((err) => this.onEvent({ type: 'uplink', state: 'error', message: String(err) }));
    ws.onclose = () => this.onClosed(ws);
    ws.onerror = () => {};
  }

  scheduleReconnect() {
    if (this.closed || this.finished || this.reconnectTimer) return;
    const delay = this.backoff.next();
    this.onEvent({ type: 'uplink', state: 'reconnecting', delay_ms: delay, ...this.stats });
    this.reconnectTimer = this.timers.setTimeout(() => this.connectNow(), delay);
  }

  onClosed(ws) {
    if (ws !== this.ws) return;
    this.ready = false;
    this.ws = null;
    this.scheduleReconnect();
  }

  checkHealth() {
    if (!this.ws || !this.ready) return;
    if (this.now() - this.lastMessage > this.staleMs) {
      // Half-open connection (sleep, network change): drop it and reconnect.
      this.onEvent({ type: 'uplink', state: 'stale' });
      const ws = this.ws;
      try {
        ws.close();
      } catch {}
      this.onClosed(ws);
      return;
    }
    ws_send(this.ws, JSON.stringify({ type: 'ping' }));
  }

  async onMessage(ws, ev) {
    if (ws !== this.ws) return;
    this.lastMessage = this.now();
    if (typeof ev.data !== 'string') return;
    const msg = JSON.parse(ev.data);
    switch (msg.type) {
      case 'ready': {
        if (msg.status === 'finalized') return this.finish(msg);
        const held = Number(msg.next_seq) || 0;
        this.ackedSeq = held;
        this.dropBelow(held);
        await this.store.deleteBelow(this.session.id, held);
        // The daemon may hold frames this run never saw (local data cleared): never reuse a number.
        this.nextSeq = Math.max(this.nextSeq, held);
        this.sentSeq = held;
        this.stopSent = false;
        this.ready = true;
        this.backoff.reset();
        this.onEvent({ ...msg, type: 'ready', ...this.stats });
        return this.pump();
      }
      case 'ack': {
        const held = Number(msg.next_seq) || 0;
        if (held > this.ackedSeq) {
          this.ackedSeq = held;
          this.dropBelow(held);
          await this.store.deleteBelow(this.session.id, held);
        }
        this.onEvent({ type: 'uplink', state: 'acked', ...this.stats });
        return;
      }
      case 'resend':
        this.sentSeq = Math.max(this.ackedSeq, Number(msg.from) || 0);
        return this.pump();
      case 'finalized':
        return this.finish(msg);
      case 'error':
        this.onEvent(msg);
        if (msg.fatal) {
          // Not something a retry fixes (a newer connection took over, or the request was refused).
          this.closed = true;
          this.ready = false;
          try {
            ws.close();
          } catch {}
          this.rejectStop(new Error(msg.message || 'the daemon refused the live session'));
        }
        return;
      default:
        this.onEvent(msg);
    }
  }

  dropBelow(seq) {
    for (const key of this.mem.keys()) if (key < seq) this.mem.delete(key);
  }

  /** Add the next 100 ms frame (interleaved Int16 PCM bytes). Saved locally before sending. */
  async push(pcm) {
    if (this.stopping) throw new Error('recording is stopping; no more audio is accepted');
    const seq = this.nextSeq++;
    this.mem.set(seq, pcm);
    if (this.mem.size > MEMORY_FRAMES) {
      const oldest = this.mem.keys().next().value;
      if (oldest < this.sentSeq) this.mem.delete(oldest);
    }
    try {
      await this.store.put(this.session.id, seq, pcm);
    } catch (err) {
      this.onEvent({ type: 'uplink', state: 'local-save-failed', message: String(err) });
    }
    return this.pump();
  }

  async frame(seq) {
    if (this.mem.has(seq)) return this.mem.get(seq);
    const rows = await this.store.range(this.session.id, seq, Math.min(this.nextSeq, seq + 100));
    for (const r of rows) if (r.seq >= this.ackedSeq) this.mem.set(r.seq, r.bytes);
    return this.mem.get(seq);
  }

  async pump() {
    if (this.pumping) {
      this.pumpAgain = true;
      return;
    }
    this.pumping = true;
    try {
      do {
        this.pumpAgain = false;
        while (this.ready && this.sentSeq < this.nextSeq) {
          const ws = this.ws;
          if (ws.bufferedAmount > HIGH_WATER) {
            await new Promise((r) => this.timers.setTimeout(r, 20));
            continue;
          }
          const seq = this.sentSeq;
          const bytes = await this.frame(seq);
          if (!this.ready || ws !== this.ws || this.sentSeq !== seq) continue; // changed meanwhile
          if (!bytes) {
            this.onEvent({ type: 'uplink', state: 'missing-frame', seq });
            this.sentSeq = seq + 1;
            continue;
          }
          ws.send(encodeFrame(seq, bytes));
          this.sentSeq = seq + 1;
        }
        if (this.ready && this.stopping && !this.stopSent && this.sentSeq >= this.nextSeq) {
          this.ws.send(JSON.stringify({ type: 'stop', frames: this.nextSeq }));
          this.stopSent = true;
        }
      } while (this.pumpAgain);
    } finally {
      this.pumping = false;
    }
  }

  /** No more audio; resolves with the daemon's `finalized` message once the meeting is saved. */
  stop() {
    this.stopping = true;
    const done = new Promise((resolve, reject) => this.stopWaiters.push({ resolve, reject }));
    this.pump();
    return done;
  }

  rejectStop(err) {
    for (const w of this.stopWaiters.splice(0)) w.reject(err);
  }

  async finish(msg) {
    this.finished = true;
    this.ready = false;
    this.teardown();
    this.mem.clear();
    await this.store.clear(this.session.id);
    this.onEvent({ ...msg, type: 'finalized' });
    for (const w of this.stopWaiters.splice(0)) w.resolve(msg);
  }

  teardown() {
    if (this.reconnectTimer) this.timers.clearTimeout(this.reconnectTimer);
    if (this.heartbeat) this.timers.clearInterval(this.heartbeat);
    this.reconnectTimer = null;
    this.heartbeat = null;
    const ws = this.ws;
    this.ws = null;
    if (ws)
      try {
        ws.close();
      } catch {}
  }

  /** Stop talking to the daemon without finishing (local frames are kept for later). */
  close() {
    this.closed = true;
    this.ready = false;
    this.teardown();
  }
}

function ws_send(ws, data) {
  try {
    ws.send(data);
  } catch {}
}
