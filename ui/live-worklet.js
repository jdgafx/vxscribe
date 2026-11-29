// Audio thread of the phone's live-words tap: collects the microphone (16 kHz) into 100 ms blocks
// and posts them to the page. Does no other work here.
class VxTap extends AudioWorkletProcessor {
  constructor(options) {
    super();
    this.block = options.processorOptions.block;
    this.buf = new Float32Array(this.block);
    this.fill = 0;
    this.port.onmessage = ({ data }) => {
      if (data?.type !== "flush") return;
      const out = this.buf.slice(0, this.fill);
      this.port.postMessage({ samples: out, flushed: true }, [out.buffer]);
      this.fill = 0;
      this.done = true;
    };
  }

  process(inputs) {
    if (this.done) return false;
    const src = (inputs[0] || [])[0];
    const n = src ? src.length : 128;
    let offset = 0;
    while (offset < n) {
      const take = Math.min(this.block - this.fill, n - offset);
      if (src) this.buf.set(src.subarray(offset, offset + take), this.fill);
      else this.buf.fill(0, this.fill, this.fill + take);
      this.fill += take;
      offset += take;
      if (this.fill === this.block) {
        const out = this.buf;
        this.port.postMessage({ samples: out }, [out.buffer]);
        this.buf = new Float32Array(this.block);
        this.fill = 0;
      }
    }
    return true;
  }
}

registerProcessor("vx-tap", VxTap);
