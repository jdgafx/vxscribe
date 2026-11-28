// Speech gate: keeps the speaker's voice, silences the noise between words.
//
// Each 20 ms subframe is classified as speech when it is clearly above the tracked noise floor
// AND its spectrum looks voiced (energy concentrated in 80-4000 Hz and not flat like hiss or
// fan noise), for at least two subframes in a row (rejects clicks). The output is delayed by the
// pre-roll so the first syllable is kept, and the gate stays open through a hangover so word
// endings and short pauses are kept. Samples are attenuated (-20 dB), never dropped or zeroed:
// the timeline (every timestamp, the alignment of the two channels) is unchanged apart from the
// fixed delay, which a disabled gate keeps too.

const LOG10 = Math.log(10);
const db = (p) => (10 * Math.log(p + 1e-12)) / LOG10;

function fftPower(re, im) {
  const n = re.length;
  for (let i = 1, j = 0; i < n; i++) {
    let bit = n >> 1;
    for (; j & bit; bit >>= 1) j ^= bit;
    j ^= bit;
    if (i < j) {
      [re[i], re[j]] = [re[j], re[i]];
      [im[i], im[j]] = [im[j], im[i]];
    }
  }
  for (let len = 2; len <= n; len <<= 1) {
    const ang = (-2 * Math.PI) / len;
    const wr = Math.cos(ang);
    const wi = Math.sin(ang);
    for (let i = 0; i < n; i += len) {
      let cr = 1;
      let ci = 0;
      for (let k = 0; k < len / 2; k++) {
        const a = i + k;
        const b = a + len / 2;
        const tr = re[b] * cr - im[b] * ci;
        const ti = re[b] * ci + im[b] * cr;
        re[b] = re[a] - tr;
        im[b] = im[a] - ti;
        re[a] += tr;
        im[a] += ti;
        const ncr = cr * wr - ci * wi;
        ci = cr * wi + ci * wr;
        cr = ncr;
      }
    }
  }
  const power = new Float64Array(n / 2);
  for (let k = 0; k < n / 2; k++) power[k] = re[k] * re[k] + im[k] * im[k];
  return power;
}

/** Features of one subframe: power, share of energy in the speech band, spectral flatness. */
export function analyze(samples, sampleRate, window, fftSize = 512) {
  let energy = 0;
  for (let i = 0; i < samples.length; i++) energy += samples[i] * samples[i];
  energy /= samples.length;
  const re = new Float64Array(fftSize);
  const im = new Float64Array(fftSize);
  for (let i = 0; i < samples.length; i++) re[i] = samples[i] * window[i];
  const power = fftPower(re, im);
  const hz = sampleRate / fftSize;
  const lo = Math.ceil(80 / hz); // male fundamentals start near 85 Hz
  const hi = Math.floor(4000 / hz);
  let band = 0;
  let total = 0;
  let logSum = 0;
  for (let k = Math.ceil(60 / hz); k < power.length; k++) total += power[k];
  for (let k = lo; k <= hi; k++) {
    band += power[k];
    logSum += Math.log(power[k] + 1e-20);
  }
  const bins = hi - lo + 1;
  const flatness = Math.exp(logSum / bins) / (band / bins + 1e-20);
  return { energy, bandRatio: total > 0 ? band / total : 0, flatness };
}

export class VadGate {
  constructor({
    sampleRate = 16000,
    subframeMs = 20,
    snrDb = 9,
    minDbfs = -62,
    maxFlatness = 0.5,
    minBandRatio = 0.6,
    minRun = 2,
    hangoverMs = 400,
    prerollMs = 200,
    // -20 dB between words: noise is pushed well down, but a word the detector misjudges is
    // still in the saved recording and can still be transcribed.
    closedGain = 0.1,
    enabled = true,
  } = {}) {
    this.sampleRate = sampleRate;
    this.sub = Math.round((sampleRate * subframeMs) / 1000);
    this.opts = { snrDb, minDbfs, maxFlatness, minBandRatio, minRun, closedGain };
    this.hangover = Math.round(hangoverMs / subframeMs);
    this.lookahead = Math.round(prerollMs / subframeMs);
    this.enabled = enabled;
    this.window = new Float64Array(this.sub).map(
      (_, i) => 0.5 - 0.5 * Math.cos((2 * Math.PI * i) / (this.sub - 1)),
    );
    // Delay line of analyzed subframes; starts full of silence so the output lags by the pre-roll.
    this.delay = Array.from({ length: this.lookahead }, () => new Float32Array(this.sub));
    this.index = 0; // subframes analyzed so far
    this.lastSpeech = -Infinity;
    this.run = 0;
    this.noise = null;
    this.gain = enabled ? closedGain : 1;
    this.speaking = false;
  }

  /** Delay the output introduces, in samples (the same for every channel). */
  get latencySamples() {
    return this.lookahead * this.sub;
  }

  classify(frame) {
    const f = analyze(frame, this.sampleRate, this.window);
    if (this.noise === null) this.noise = f.energy;
    // Noise floor: follows quiet stretches quickly and rises only slowly during speech.
    this.noise = f.energy < this.noise ? 0.8 * this.noise + 0.2 * f.energy : Math.min(f.energy, this.noise * 1.005);
    const snr = db(f.energy) - db(Math.max(this.noise, 1e-10));
    const o = this.opts;
    const voiced = f.flatness < o.maxFlatness || snr > o.snrDb + 12;
    const speech = db(f.energy) > o.minDbfs && snr > o.snrDb && f.bandRatio > o.minBandRatio && voiced;
    this.run = speech ? this.run + 1 : 0;
    if (this.run >= o.minRun) this.lastSpeech = this.index;
    this.index += 1;
    return f;
  }

  /** Gate a block of whole subframes (the capture sends 100 ms = 5 x 20 ms); same length out. */
  process(block) {
    if (block.length % this.sub !== 0) throw new Error(`block must be a multiple of ${this.sub} samples`);
    const whole = block.length / this.sub;
    const out = new Float32Array(block.length);
    for (let s = 0; s < whole; s++) {
      const frame = block.subarray(s * this.sub, (s + 1) * this.sub);
      if (this.enabled) this.classify(frame);
      this.delay.push(Float32Array.from(frame));
      const emitted = this.delay.shift();
      // `emitted` is `lookahead` subframes behind the newest: open if speech starts within the
      // look-ahead (pre-roll) or ended less than the hangover ago.
      const k = this.index - 1 - this.lookahead;
      // Disabled: always open, but still delayed, so both channels stay aligned.
      const open = !this.enabled || this.lastSpeech >= k - this.hangover;
      this.speaking = open;
      const target = open ? 1 : this.opts.closedGain;
      const step = open ? 1 : 1 / 3; // attack within 20 ms, release over ~60 ms
      const from = this.gain;
      const to = target > from ? Math.min(target, from + step) : Math.max(target, from - step);
      for (let i = 0; i < this.sub; i++) {
        out[s * this.sub + i] = emitted[i] * (from + ((to - from) * (i + 1)) / this.sub);
      }
      this.gain = to;
    }
    return out;
  }
}

/**
 * Stop: push out what is still inside the capture chain, so the end of the last word reaches the
 * transcript: the worklet's part-filled block (`partial`, per channel, any length; padded with
 * silence to whole subframes) and then each gate's pre-roll delay line (fed silence to empty it).
 * Every channel gets the same number of samples, so the channels stay aligned.
 */
export function drainTail(gates, assembler, partial) {
  const sub = gates[0].sub;
  if (partial && partial[0]?.length) {
    const n = Math.ceil(partial[0].length / sub) * sub;
    const padded = gates.map((_, i) => {
      const p = new Float32Array(n);
      if (partial[i]) p.set(partial[i]);
      return p;
    });
    assembler.push(padded.map((b, i) => gates[i].process(b)));
  }
  const delay = gates[0].latencySamples;
  if (delay) assembler.push(gates.map((g) => g.process(new Float32Array(delay))));
}
