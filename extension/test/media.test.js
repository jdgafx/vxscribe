import test from 'node:test';
import assert from 'node:assert/strict';
import { stopStreams, closeContexts, releaseCapture } from '../lib/media.js';

// Stand-ins with the MediaStream / AudioContext surface the recorder uses (Node has neither).
function track() {
  return { readyState: 'live', stop() { this.readyState = 'ended'; } };
}
function stream(n = 1) {
  const tracks = Array.from({ length: n }, track);
  return { tracks, getTracks: () => tracks };
}
function context({ failClose = false } = {}) {
  return {
    state: 'running',
    closes: 0,
    async close() {
      this.closes += 1;
      if (failClose) throw new Error('close failed');
      this.state = 'closed';
    },
  };
}
const ended = (s) => s.tracks.every((t) => t.readyState === 'ended');

test('stopStreams ends every track of every stream and skips missing ones', () => {
  const mic = stream(1);
  const tab = stream(2);
  stopStreams(mic, null, tab, undefined);
  assert.ok(ended(mic) && ended(tab));
});

test('stopStreams keeps going when one track refuses to stop', () => {
  const bad = { getTracks: () => [{ stop() { throw new Error('boom'); } }] };
  const mic = stream(1);
  stopStreams(bad, mic);
  assert.ok(ended(mic));
});

test('closeContexts closes open contexts, skips closed ones and never rejects', async () => {
  const a = context();
  const b = context({ failClose: true });
  const c = { ...context(), state: 'closed' };
  await closeContexts(a, null, b, c);
  assert.equal(a.state, 'closed');
  assert.equal(b.closes, 1);
  assert.equal(c.closes, 0);
});

test('releaseCapture frees the microphone, the tab, both contexts and the worklet, twice safely', async () => {
  const mic = stream(1);
  const tab = stream(1);
  const ctx = context();
  const playCtx = context({ failClose: true });
  const disconnected = [];
  const capture = {
    node: { port: { onmessage: () => {} } },
    mic,
    tab,
    micIn: { source: { disconnect: () => disconnected.push('mic') } },
    tabIn: { source: { disconnect: () => disconnected.push('tab') } },
    ctx,
    playCtx,
  };
  await releaseCapture(capture);
  assert.ok(ended(mic), 'mic track stopped');
  assert.ok(ended(tab), 'tab track stopped');
  assert.equal(ctx.state, 'closed');
  assert.equal(playCtx.closes, 1, 'a failing close is still attempted and does not throw');
  assert.equal(capture.node.port.onmessage, null);
  assert.deepEqual(disconnected, ['mic', 'tab']);
  await releaseCapture(capture);
  await releaseCapture(null);
});

test('releaseCapture of a half-built capture (start failed before the graph) still stops the mic', async () => {
  const mic = stream(1);
  await releaseCapture({ mic, tab: null, ctx: null });
  assert.ok(ended(mic));
});
