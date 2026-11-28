// Releasing what the recorder opened: every MediaStreamTrack (microphone and tab) is stopped and
// every AudioContext closed, so the microphone is free the moment recording ends, fails or the
// offscreen document goes away. Nothing here throws: a release must never stop half-way.

/** Stop every track of every stream given (missing streams are skipped). */
export function stopStreams(...streams) {
  for (const stream of streams) {
    if (!stream) continue;
    for (const track of stream.getTracks()) {
      try {
        track.stop();
      } catch {}
    }
  }
}

/** Close every AudioContext given that is still open; waits for all, never rejects. */
export async function closeContexts(...contexts) {
  await Promise.all(
    contexts
      .filter((ctx) => ctx && ctx.state !== 'closed')
      .map((ctx) => Promise.resolve().then(() => ctx.close()).catch(() => {})),
  );
}

/** Release a capture ({ node, mic, tab, ctx, playCtx, ... }): worklet detached, tracks stopped,
 *  contexts closed. Safe to call twice. */
export async function releaseCapture(capture) {
  if (!capture) return;
  if (capture.node?.port) capture.node.port.onmessage = null;
  try {
    capture.micIn?.source.disconnect();
    capture.tabIn?.source.disconnect();
  } catch {}
  stopStreams(capture.mic, capture.tab);
  await closeContexts(capture.ctx, capture.playCtx);
}
