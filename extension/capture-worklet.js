// Collects the merged input (channel 0 = microphone, 1 = tab) into fixed blocks and posts them
// to the recorder. Runs on the audio thread; does no other work there.
class VxCapture extends AudioWorkletProcessor {
  constructor(options) {
    super();
    const { channels, block } = options.processorOptions;
    this.channels = channels;
    this.block = block;
    this.buf = Array.from({ length: channels }, () => new Float32Array(block));
    this.fill = 0;
    // Stop: hand over the part-filled block too (up to 100 ms, the end of the last word), then nothing more.
    this.port.onmessage = ({ data }) => {
      if (data?.type !== 'flush') return;
      const out = this.buf.map((b) => b.slice(0, this.fill));
      this.port.postMessage({ channels: out, flushed: true }, out.map((b) => b.buffer));
      this.fill = 0;
      this.flushed = true;
    };
  }

  process(inputs) {
    if (this.flushed) return false;
    const input = inputs[0] || [];
    const n = input[0] ? input[0].length : 128;
    let offset = 0;
    while (offset < n) {
      const take = Math.min(this.block - this.fill, n - offset);
      for (let c = 0; c < this.channels; c++) {
        const src = input[c];
        if (src) this.buf[c].set(src.subarray(offset, offset + take), this.fill);
        else this.buf[c].fill(0, this.fill, this.fill + take); // nothing connected: silence
      }
      this.fill += take;
      offset += take;
      if (this.fill === this.block) {
        const out = this.buf;
        this.port.postMessage({ channels: out }, out.map((b) => b.buffer));
        this.buf = Array.from({ length: this.channels }, () => new Float32Array(this.block));
        this.fill = 0;
      }
    }
    return true;
  }
}

registerProcessor('vx-capture', VxCapture);
