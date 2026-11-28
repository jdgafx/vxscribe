// Reconnect / replay / buffering of the uplink against a daemon that follows the same frame rules
// as crates/vx-app/src/live.rs (write the next frame, ignore repeats, ask for a resend on a gap).

import test from 'node:test';
import assert from 'node:assert/strict';
import { Uplink } from '../lib/uplink.js';
import { Backoff } from '../lib/backoff.js';
import { SAMPLES_PER_FRAME } from '../lib/pcm.js';

class ListStore {
  constructor() {
    this.rows = new Map();
  }
  key(s, q) {
    return `${s}:${q}`;
  }
  async put(s, seq, bytes) {
    this.rows.set(this.key(s, seq), { session: s, seq, bytes });
  }
  async range(s, from, to) {
    return [...this.rows.values()].filter((r) => r.session === s && r.seq >= from && r.seq < to).sort((a, b) => a.seq - b.seq);
  }
  async deleteBelow(s, seq) {
    for (const [k, r] of this.rows) if (r.session === s && r.seq < seq) this.rows.delete(k);
  }
  async maxSeq(s) {
    return Math.max(-1, ...[...this.rows.values()].filter((r) => r.session === s).map((r) => r.seq));
  }
  async clear(s) {
    await this.deleteBelow(s, Infinity);
  }
  seqs(s) {
    return [...this.rows.values()].filter((r) => r.session === s).map((r) => r.seq).sort((a, b) => a - b);
  }
}

/** Holds frames like the daemon: frames[] on "disk", acks on demand. */
class Daemon {
  constructor() {
    this.frames = [];
    this.sockets = [];
    this.hellos = [];
    this.stops = [];
    this.finalizeOnStop = true;
  }
  connect(url, protocols) {
    const daemon = this;
    const ws = {
      url,
      protocols,
      bufferedAmount: 0,
      binaryType: 'blob',
      open: false,
      send(data) {
        if (!this.open) throw new Error('send on closed socket');
        daemon.receive(this, data);
      },
      close() {
        if (!this.open) return;
        this.open = false;
        queueMicrotask(() => this.onclose && this.onclose());
      },
      serverSend(obj) {
        // Like a real socket: delivered on a later turn, never inside send().
        setImmediate(() => this.open && this.onmessage && this.onmessage({ data: JSON.stringify(obj) }));
      },
    };
    this.sockets.push(ws);
    queueMicrotask(() => {
      if (daemon.down) {
        ws.onclose && ws.onclose();
        return;
      }
      ws.open = true;
      ws.onopen && ws.onopen();
    });
    return ws;
  }
  get live() {
    return this.sockets.filter((s) => s.open).at(-1);
  }
  receive(ws, data) {
    if (typeof data === 'string') {
      const msg = JSON.parse(data);
      if (msg.type === 'hello') {
        this.hellos.push(msg);
        ws.serverSend({ type: 'ready', next_seq: this.frames.length, status: 'open', finals: [] });
      } else if (msg.type === 'stop') {
        this.stops.push(msg.frames);
        if (this.finalizeOnStop && this.frames.length === msg.frames) ws.serverSend({ type: 'finalized', meeting_id: 'm1' });
      }
      return;
    }
    const view = new DataView(data.buffer, data.byteOffset, data.byteLength);
    const seq = view.getUint32(0, true);
    const marker = data[4];
    if (seq < this.frames.length) return;
    if (seq > this.frames.length) {
      ws.serverSend({ type: 'resend', from: this.frames.length });
      return;
    }
    this.frames.push(marker);
  }
  ack() {
    this.live.serverSend({ type: 'ack', next_seq: this.frames.length });
  }
  drop() {
    for (const s of this.sockets) s.close();
  }
}

/** Timers driven by the test. */
class Clock {
  constructor() {
    this.t = 0;
    this.queue = [];
    this.id = 0;
  }
  setTimeout = (fn, ms) => {
    const id = ++this.id;
    this.queue.push({ id, at: this.t + ms, fn });
    return id;
  };
  clearTimeout = (id) => {
    this.queue = this.queue.filter((q) => q.id !== id);
  };
  setInterval = (fn, ms) => {
    const id = ++this.id;
    const tick = () => {
      fn();
      this.queue.push({ id, at: this.t + ms, fn: tick });
    };
    this.queue.push({ id, at: this.t + ms, fn: tick });
    return id;
  };
  clearInterval = (id) => this.clearTimeout(id);
  async advance(ms) {
    const end = this.t + ms;
    for (;;) {
      this.queue.sort((a, b) => a.at - b.at);
      const next = this.queue[0];
      if (!next || next.at > end) break;
      this.queue.shift();
      this.t = next.at;
      next.fn();
      await settle();
    }
    this.t = end;
    await settle();
  }
}

const settle = async () => {
  for (let i = 0; i < 20; i++) await new Promise((r) => setImmediate(r));
};

const frame = (n) => {
  const b = new Uint8Array(SAMPLES_PER_FRAME * 4);
  b[0] = n % 256;
  return b;
};

function setup({ store = new ListStore(), daemon = new Daemon(), id = 's1' } = {}) {
  const clock = new Clock();
  const events = [];
  const up = new Uplink({
    session: { id, mode: 'meeting', title: 'Standup', url: 'https://meet.google.com/x', startedAt: '2026-11-27T20:00:00Z' },
    store,
    daemon: { url: 'http://127.0.0.1:47821', token: 'tok' },
    connect: (u, p) => daemon.connect(u, p),
    onEvent: (e) => events.push(e),
    backoff: new Backoff({ baseMs: 500, maxMs: 8000, random: () => 1 }),
    timers: clock,
    now: () => clock.t,
  });
  return { up, clock, events, daemon, store };
}

test('frames reach the daemon in order with the bearer subprotocol, and acks free local copies', async () => {
  const { up, daemon, store } = setup();
  await up.init();
  up.start();
  await settle();
  assert.deepEqual(daemon.sockets[0].protocols, ['vx-live', 'vx-bearer.tok']);
  assert.equal(daemon.sockets[0].url, 'ws://127.0.0.1:47821/ws/live');
  assert.equal(daemon.hellos[0].sample_rate, 16000);
  assert.equal(daemon.hellos[0].frame_ms, 100);
  for (let i = 0; i < 5; i++) await up.push(frame(i));
  assert.deepEqual(daemon.frames, [0, 1, 2, 3, 4]);
  assert.deepEqual(store.seqs('s1'), [0, 1, 2, 3, 4], 'kept until acknowledged');
  daemon.ack();
  await settle();
  assert.deepEqual(store.seqs('s1'), []);
  assert.equal(up.stats.unconfirmedFrames, 0);
});

test('a dropped connection buffers locally, reconnects with growing backoff and replays only what is missing', async () => {
  const { up, daemon, clock, events, store } = setup();
  await up.init();
  up.start();
  await settle();
  for (let i = 0; i < 3; i++) await up.push(frame(i));
  daemon.ack();
  await settle();

  daemon.down = true;
  daemon.drop();
  await settle();
  for (let i = 3; i < 8; i++) await up.push(frame(i));
  assert.deepEqual(store.seqs('s1'), [3, 4, 5, 6, 7], 'audio recorded while offline is kept');

  await clock.advance(500); // attempt 1 fails (daemon down)
  await clock.advance(1000); // attempt 2 fails
  const waits = events.filter((e) => e.state === 'reconnecting').map((e) => e.delay_ms);
  assert.deepEqual(waits, [500, 1000, 2000]);

  daemon.down = false;
  await clock.advance(2000);
  assert.deepEqual(daemon.frames, [0, 1, 2, 3, 4, 5, 6, 7], 'nothing lost, nothing twice');
  await up.push(frame(8));
  assert.deepEqual(daemon.frames.at(-1), 8);

  // A good connection resets the backoff.
  daemon.drop();
  await settle();
  assert.equal(events.filter((e) => e.state === 'reconnecting').at(-1).delay_ms, 500);
});

test('frames the daemon wrote before the drop are not sent again (ready says how many it holds)', async () => {
  const { up, daemon, clock } = setup();
  await up.init();
  up.start();
  await settle();
  for (let i = 0; i < 4; i++) await up.push(frame(i));
  // Never acked: the daemon had all four on disk when the socket died.
  daemon.drop();
  await settle();
  const sent = [];
  const real = daemon.receive.bind(daemon);
  daemon.receive = (ws, data) => {
    if (typeof data !== 'string') sent.push(new DataView(data.buffer, data.byteOffset).getUint32(0, true));
    real(ws, data);
  };
  await up.push(frame(4));
  await clock.advance(500);
  assert.deepEqual(sent, [4]);
  assert.deepEqual(daemon.frames, [0, 1, 2, 3, 4]);
});

test('a gap the daemon notices is resent from where it asks', async () => {
  const { up, daemon } = setup();
  await up.init();
  up.start();
  await settle();
  await up.push(frame(0));
  daemon.frames.pop(); // the daemon lost frame 0 (torn last frame after a crash)
  await up.push(frame(1)); // seq 1 > 0: daemon asks to resend from 0
  await settle();
  assert.deepEqual(daemon.frames, [0, 1]);
});

test('a new run after a browser crash continues numbering and uploads what the last run left', async () => {
  const store = new ListStore();
  const daemon = new Daemon();
  const first = setup({ store, daemon });
  await first.up.init();
  // Recorded offline (daemon never reached), then the browser died.
  daemon.down = true;
  first.up.start();
  await settle();
  for (let i = 0; i < 3; i++) await first.up.push(frame(i));
  first.up.close();

  daemon.down = false;
  const second = setup({ store, daemon });
  await second.up.init();
  assert.equal(second.up.nextSeq, 3);
  second.up.start();
  await settle();
  await second.up.push(frame(3));
  assert.deepEqual(daemon.frames, [0, 1, 2, 3]);
});

test('stop sends the frame count after the last frame and resolves when the meeting is saved', async () => {
  const { up, daemon, store, events } = setup();
  await up.init();
  up.start();
  await settle();
  for (let i = 0; i < 3; i++) await up.push(frame(i));
  const saved = await up.stop();
  assert.deepEqual(daemon.stops, [3]);
  assert.equal(saved.meeting_id, 'm1');
  assert.deepEqual(store.seqs('s1'), [], 'local copy cleared once saved');
  assert.ok(events.some((e) => e.type === 'finalized'));
  await assert.rejects(up.push(frame(9)), /stopping/);
});

test('stop while offline is delivered after reconnecting', async () => {
  const { up, daemon, clock } = setup();
  await up.init();
  up.start();
  await settle();
  await up.push(frame(0));
  daemon.down = true;
  daemon.drop();
  await settle();
  await up.push(frame(1));
  const saved = up.stop();
  daemon.down = false;
  await clock.advance(500);
  assert.equal((await saved).meeting_id, 'm1');
  assert.deepEqual(daemon.frames, [0, 1]);
  assert.deepEqual(daemon.stops, [2]);
});

test('a silent half-open connection is replaced', async () => {
  const { up, daemon, clock, events } = setup();
  await up.init();
  up.start();
  await settle();
  await clock.advance(41000); // no message from the daemon for > 30 s (checked every 10 s)
  assert.ok(events.some((e) => e.state === 'stale'));
  await clock.advance(500);
  assert.equal(daemon.hellos.length, 2);
});

test('a fatal error stops reconnecting and fails a pending stop', async () => {
  const { up, daemon, clock } = setup();
  daemon.finalizeOnStop = false;
  await up.init();
  up.start();
  await settle();
  const saved = up.stop();
  await settle();
  daemon.live.serverSend({ type: 'error', fatal: true, message: 'this session was picked up by another connection' });
  await assert.rejects(saved, /another connection/);
  await clock.advance(20000);
  assert.equal(daemon.hellos.length, 1);
});

test('backoff doubles with jitter between half and full, capped', () => {
  let r = 0;
  const b = new Backoff({ baseMs: 500, maxMs: 4000, random: () => r });
  assert.deepEqual([b.next(), b.next(), b.next(), b.next(), b.next()], [250, 500, 1000, 2000, 2000]);
  r = 1;
  b.reset();
  assert.equal(b.next(), 500);
});
