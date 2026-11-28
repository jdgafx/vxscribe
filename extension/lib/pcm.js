// 16 kHz float audio -> fixed 100 ms frames of interleaved 16-bit little-endian PCM, the unit
// the daemon stores and acknowledges (channel 0 = microphone, channel 1 = meeting tab).

export const SAMPLE_RATE = 16000;
export const FRAME_MS = 100;
export const SAMPLES_PER_FRAME = (SAMPLE_RATE * FRAME_MS) / 1000;

export function floatToInt16(x) {
  const v = Math.max(-1, Math.min(1, x));
  return v < 0 ? Math.round(v * 0x8000) : Math.round(v * 0x7fff);
}

/** Interleave equal-length channel arrays into one Int16 little-endian byte buffer. */
export function interleaveInt16(channels) {
  const n = channels[0].length;
  const c = channels.length;
  const out = new ArrayBuffer(n * c * 2);
  const view = new DataView(out);
  for (let i = 0; i < n; i++) {
    for (let ch = 0; ch < c; ch++) {
      view.setInt16((i * c + ch) * 2, floatToInt16(channels[ch][i]), true);
    }
  }
  return new Uint8Array(out);
}

/**
 * Collects blocks of any size per channel and emits whole frames via `onFrame(bytes)`.
 * Every channel must be pushed the same number of samples per call.
 */
export class FrameAssembler {
  constructor(channels, onFrame) {
    this.channels = channels;
    this.onFrame = onFrame;
    this.buf = Array.from({ length: channels }, () => new Float32Array(SAMPLES_PER_FRAME));
    this.fill = 0;
  }

  push(blocks) {
    if (blocks.length !== this.channels) throw new Error(`expected ${this.channels} channels`);
    const len = blocks[0].length;
    let offset = 0;
    while (offset < len) {
      const take = Math.min(SAMPLES_PER_FRAME - this.fill, len - offset);
      for (let ch = 0; ch < this.channels; ch++) {
        this.buf[ch].set(blocks[ch].subarray(offset, offset + take), this.fill);
      }
      this.fill += take;
      offset += take;
      if (this.fill === SAMPLES_PER_FRAME) {
        this.onFrame(interleaveInt16(this.buf));
        this.fill = 0;
      }
    }
  }
}

/** Prefix a frame with its sequence number (u32 LE), the daemon's wire format. */
export function encodeFrame(seq, pcm) {
  const out = new Uint8Array(4 + pcm.length);
  new DataView(out.buffer).setUint32(0, seq, true);
  out.set(pcm, 4);
  return out;
}
