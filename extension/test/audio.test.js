import test from 'node:test';
import assert from 'node:assert/strict';
import { VadGate, analyze, drainTail } from '../lib/vad.js';
import { FrameAssembler, interleaveInt16, encodeFrame, floatToInt16, SAMPLES_PER_FRAME } from '../lib/pcm.js';
import { LiveTranscript, stamp } from '../lib/transcript.js';

const SR = 16000;

// Deterministic noise so the tests do not flake.
function rng(seed) {
  let s = seed >>> 0;
  return () => {
    s = (s * 1664525 + 1013904223) >>> 0;
    return s / 2 ** 32;
  };
}

function noise(n, amp, rand) {
  // Sum of 4 uniforms ~ gaussian-ish white noise.
  return Float32Array.from({ length: n }, () => ((rand() + rand() + rand() + rand() - 2) / 2) * amp);
}

/** A voiced vowel-like sound: harmonics of a 120 Hz pitch shaped by /a/-like formants
 * (700, 1200, 2600 Hz), with syllable-rate amplitude modulation. */
function voice(n, amp, startSample = 0) {
  const formant = (f) => [700, 1200, 2600].reduce((g, c, k) => g + [1, 0.6, 0.25][k] / (1 + ((f - c) / 150) ** 2), 0.15);
  const gains = Array.from({ length: 30 }, (_, h) => formant(120 * (h + 1)));
  const norm = Math.sqrt(gains.reduce((a, g) => a + g * g, 0) / 2);
  return Float32Array.from({ length: n }, (_, i) => {
    const t = (startSample + i) / SR;
    let v = 0;
    for (let h = 0; h < 30; h++) v += gains[h] * Math.sin(2 * Math.PI * 120 * (h + 1) * t);
    const syllable = 0.6 + 0.4 * Math.sin(2 * Math.PI * 4 * t);
    return (v / norm) * amp * syllable;
  });
}

const rms = (x) => Math.sqrt(x.reduce((a, v) => a + v * v, 0) / x.length);

function runGate(gate, signal) {
  const out = [];
  for (let i = 0; i + 1600 <= signal.length; i += 1600) out.push(gate.process(signal.subarray(i, i + 1600)));
  const all = new Float32Array(out.length * 1600);
  out.forEach((b, i) => all.set(b, i * 1600));
  return all;
}

test('spectral features tell hiss from voice', () => {
  const win = new Float64Array(320).map((_, i) => 0.5 - 0.5 * Math.cos((2 * Math.PI * i) / 319));
  const hiss = analyze(noise(320, 0.05, rng(1)), SR, win);
  const vowel = analyze(voice(320, 0.3), SR, win);
  assert.ok(hiss.flatness > 0.4, `hiss flatness ${hiss.flatness}`);
  assert.ok(vowel.flatness < 0.2, `vowel flatness ${vowel.flatness}`);
  assert.ok(vowel.bandRatio > 0.8, `vowel band ${vowel.bandRatio}`);
});

test('the gate silences background noise and keeps speech, including its first syllable', () => {
  const rand = rng(7);
  const n = SR * 4;
  // 2 s of room noise, 1 s of speech over the same noise, 1 s of noise.
  const bg = noise(n, 0.01, rand);
  const signal = Float32Array.from(bg);
  const speech = voice(SR, 0.25);
  for (let i = 0; i < SR; i++) signal[2 * SR + i] += speech[i];
  const gate = new VadGate({ closedGain: 0 });
  const out = runGate(gate, signal);
  const delay = gate.latencySamples;
  assert.equal(delay, 3200, '200 ms pre-roll');
  const at = (sec, len) => out.subarray(Math.round(sec * SR) + delay, Math.round((sec + len) * SR) + delay);

  assert.ok(rms(at(0.5, 1.2)) < 1e-4, `noise passed: ${rms(at(0.5, 1.2))}`); // until the 200 ms pre-roll
  assert.ok(rms(at(2.1, 0.8)) > 0.8 * rms(signal.subarray(2.1 * SR, 2.9 * SR)), 'speech kept at full level');
  assert.ok(rms(at(2.0, 0.02)) > 0.05, 'the first 20 ms of speech survive (pre-roll)');
  assert.ok(rms(at(3.0, 0.3)) > 0.002, 'hangover keeps the tail');
  assert.ok(rms(at(3.6, 0.3)) < 1e-4, 'closes again after the hangover');
  assert.equal(out.length, signal.length - (signal.length % 1600), 'never drops samples');
});

test('by default the gate lowers noise by 20 dB instead of erasing it', () => {
  const rand = rng(11);
  const signal = noise(SR * 2, 0.01, rand);
  const gate = new VadGate();
  const out = runGate(gate, signal);
  const ratio = rms(out.subarray(SR, SR * 1.7)) / rms(signal.subarray(SR - 3200, SR * 1.7 - 3200));
  assert.ok(ratio > 0.08 && ratio < 0.12, `noise kept at ${ratio}`);
});

test('a single click does not open the gate', () => {
  const rand = rng(3);
  const signal = noise(SR * 2, 0.005, rand);
  signal[SR] = 0.9; // one-sample click
  const out = runGate(new VadGate({ closedGain: 0 }), signal);
  assert.ok(rms(out.subarray(SR * 0.5)) < 1e-3);
});

test('a disabled gate passes audio at full level with the same delay, so channels stay aligned', () => {
  const x = voice(1600 * 3, 0.2);
  const on = new VadGate();
  const off = new VadGate({ enabled: false });
  assert.equal(off.latencySamples, on.latencySamples);
  const out = runGate(off, x);
  for (const i of [3200, 3201, 4000, 4799]) assert.equal(out[i], x[i - 3200]);
  assert.ok(out.subarray(0, 3200).every((v) => v === 0), 'the delay line starts silent');
});

test('on Stop the end of the last word still in the chain (worklet block + gate pre-roll) reaches the frames', () => {
  // 1.0 s of noise, then speech right up to the Stop, which lands 60 ms into a worklet block.
  const rand = rng(7);
  const speech = voice(SR, 0.2);
  const signal = new Float32Array(SR + SR + 960);
  signal.set(noise(SR, 0.002, rand), 0);
  signal.set(speech, SR);
  signal.set(voice(960, 0.2, SR), 2 * SR);
  const gates = [new VadGate(), new VadGate({ enabled: false })]; // two channels: they must stay aligned
  const frames = [];
  const assembler = new FrameAssembler(2, (bytes) => frames.push(bytes));
  for (let i = 0; i + 1600 <= signal.length; i += 1600) {
    const block = signal.subarray(i, i + 1600);
    assembler.push(gates.map((g) => g.process(block)));
  }
  const partial = [signal.subarray(2 * SR), signal.subarray(2 * SR)]; // the worklet's part block: 60 ms
  const before = frames.length * SAMPLES_PER_FRAME + assembler.fill;
  drainTail(gates, assembler, partial);
  const after = frames.length * SAMPLES_PER_FRAME + assembler.fill;
  // everything captured is out (behind the fixed delay the stream started with): the part block and the 200 ms pre-roll
  assert.equal(after, signal.length + gates[0].latencySamples);
  assert.equal(after - before, 960 + gates[0].latencySamples);
  // the drained tail is speech at full level on the gated channel, not attenuated or silent
  const last = frames.at(-1);
  const view = new DataView(last.buffer, last.byteOffset, last.byteLength);
  let sum = 0;
  for (let i = 0; i < 400; i++) sum += (view.getInt16(i * 4, true) / 32768) ** 2;
  assert.ok(Math.sqrt(sum / 400) > 0.05, 'last word kept');
  assert.ok(gates[0].speaking, 'the gate was still open for the end of the word');
});

test('frames are 100 ms of interleaved little-endian 16-bit PCM with a u32 sequence header', () => {
  assert.equal(SAMPLES_PER_FRAME, 1600);
  assert.equal(floatToInt16(1), 32767);
  assert.equal(floatToInt16(-1), -32768);
  assert.equal(floatToInt16(2), 32767, 'clipped');
  const bytes = interleaveInt16([Float32Array.of(0.5, -0.5), Float32Array.of(0.25, 0)]);
  const v = new DataView(bytes.buffer);
  assert.deepEqual([v.getInt16(0, true), v.getInt16(2, true), v.getInt16(4, true), v.getInt16(6, true)], [16384, 8192, -16384, 0]);

  const frames = [];
  const asm = new FrameAssembler(2, (f) => frames.push(f));
  for (let i = 0; i < 25; i++) asm.push([new Float32Array(128).fill(0.1), new Float32Array(128).fill(-0.1)]);
  assert.equal(frames.length, 2, '3200 samples -> 2 frames, 0 left over');
  assert.equal(frames[0].length, 6400);
  const wire = encodeFrame(258, frames[0]);
  assert.equal(new DataView(wire.buffer).getUint32(0, true), 258);
  assert.equal(wire.length, 6404);
});

test('the live view merges a speaker turn and shows interim words until they are final', () => {
  const t = new LiveTranscript();
  t.apply({ type: 'transcript', final: true, channel: 0, pieces: [{ label: 'Me', start: 1, end: 2, text: 'Hello' }] });
  t.apply({ type: 'transcript', final: true, channel: 0, pieces: [{ label: 'Me', start: 2.5, end: 3, text: 'there.' }] });
  t.apply({ type: 'transcript', final: false, channel: 1, pieces: [{ label: 'Remote 1', start: 1.5, end: 2, text: 'Hi' }] });
  assert.deepEqual(
    t.paragraphs().map((p) => [p.label, p.text, p.interim]),
    [
      ['Me', 'Hello', false],
      ['Remote 1', 'Hi', true],
      ['Me', 'there.', false],
    ],
  );
  t.apply({ type: 'transcript', final: true, channel: 1, pieces: [{ label: 'Remote 1', start: 4, end: 5, text: 'Hi Chris.' }] });
  assert.deepEqual(
    t.paragraphs().map((p) => [p.label, p.text]),
    [
      ['Me', 'Hello there.'],
      ['Remote 1', 'Hi Chris.'],
    ],
  );
  assert.deepEqual(t.speakers(), ['Me', 'Remote 1']);
  assert.equal(stamp(65), '01:05');
  assert.equal(stamp(3725), '01:02:05');
});
