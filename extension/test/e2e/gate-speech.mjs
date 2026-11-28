// Does the speech gate (lib/vad.js) clip real speech? Runs the gate over TTS speech with room noise
// (make-meeting-audio.sh's mic.wav, me speaking; tab.wav, two remote voices) at normal and at
// quiet levels, and measures, per 20 ms of speech, how much the gate lowered it. No device is
// used: files in, numbers out.
//
//   node test/e2e/gate-speech.mjs AUDIO_DIR     (AUDIO_DIR from make-meeting-audio.sh)
//
// Pass: at least 98 % of speech subframes come out within 1 dB of their input level, speech
// energy overall is kept to within 0.5 dB, and the noise while the other side talks is lowered
// (not zeroed) by about 20 dB.

import { execFileSync } from 'node:child_process';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { VadGate } from '../../lib/vad.js';

const dir = process.argv[2];
if (!dir) throw new Error('usage: node test/e2e/gate-speech.mjs AUDIO_DIR');
const SR = 16000;
const SUB = 320;
const script = readFileSync(join(dir, 'script.tsv'), 'utf8')
  .trim()
  .split('\n')
  .map((l) => l.split('\t'));

function load(file, gainDb) {
  const raw = execFileSync('sox', [join(dir, file), '-t', 'raw', '-e', 'floating-point', '-b', '32', '-L', '-c', '1', '-r', String(SR), '-', 'vol', `${gainDb}dB`], { maxBuffer: 256 << 20 });
  return new Float32Array(raw.buffer, raw.byteOffset, raw.length / 4);
}

function gate(signal, opts) {
  const g = new VadGate(opts);
  const out = new Float32Array(signal.length);
  for (let i = 0; i + 1600 <= signal.length; i += 1600) out.set(g.process(signal.subarray(i, i + 1600)), i);
  return { out, delay: g.latencySamples };
}

const energy = (x, a, n) => {
  let e = 0;
  for (let i = a; i < a + n && i < x.length; i++) e += x[i] * x[i];
  return e / n;
};
const db = (r) => 10 * Math.log10(r);

let failures = 0;
function check(name, ok, detail) {
  if (!ok) failures += 1;
  console.log(`${ok ? 'PASS' : 'FAIL'} ${name} - ${detail}`);
}

function measure(label, file, who, gainDb, opts) {
  const x = load(file, gainDb);
  const { out, delay } = gate(x, opts);
  // Speech: each line's own span on this channel; quiet subframes inside it (pauses) are skipped.
  const lines = script.filter(([, w]) => w === who || (who === 'tab' && w !== 'me'));
  const peak = Math.max(...Array.from({ length: Math.floor(x.length / SUB) }, (_, k) => energy(x, k * SUB, SUB)));
  let speech = 0;
  let clipped = 0;
  let eIn = 0;
  let eOut = 0;
  const spans = [];
  script.forEach(([at], i) => {
    const next = script[i + 1] ? Number(script[i + 1][0]) - 1.0 : x.length / SR - 1.5;
    spans.push([Number(at), next, script[i][1]]);
  });
  for (const [a, b, w] of spans) {
    if (!(w === who || (who === 'tab' && w !== 'me'))) continue;
    for (let s = Math.floor((a * SR) / SUB); s < Math.floor((b * SR) / SUB); s++) {
      const ei = energy(x, s * SUB, SUB);
      if (ei < peak * 1e-3) continue; // a pause between words (more than 30 dB under the loudest part)
      const eo = energy(out, s * SUB + delay, SUB);
      speech += 1;
      eIn += ei;
      eOut += eo;
      if (db(eo / ei) < -1) clipped += 1;
    }
  }
  // Noise: while the other side talks this channel has only room noise; skip the 400 ms hangover
  // at the start and the 200 ms pre-roll at the end.
  let nIn = 0;
  let nOut = 0;
  for (const [a, b, w] of spans) {
    if (w === who || (who === 'tab' && w !== 'me')) continue;
    for (let s = Math.floor(((a + 0.6) * SR) / SUB); s < Math.floor(((b + 0.7) * SR) / SUB); s++) {
      nIn += energy(x, s * SUB, SUB);
      nOut += energy(out, s * SUB + delay, SUB);
    }
  }
  const kept = (100 * (speech - clipped)) / speech;
  check(`${label}: speech is not clipped`, kept >= 98 && db(eOut / eIn) > -0.5, `${kept.toFixed(1)} % of ${speech} speech subframes within 1 dB; speech energy ${db(eOut / eIn).toFixed(2)} dB (${lines.length} lines)`);
  if (who === 'me') check(`${label}: noise while I am silent is lowered, not zeroed`, nOut > 0 && db(nOut / nIn) < -15 && db(nOut / nIn) > -25, `${db(nOut / nIn).toFixed(1)} dB`);
}

measure('mic, normal level', 'mic.wav', 'me', 0, {});
measure('mic, quiet speaker (-18 dB)', 'mic.wav', 'me', -18, {});
measure('meeting tab, normal level', 'tab.wav', 'tab', 0, { snrDb: 6 });
measure('meeting tab, quiet remote (-24 dB)', 'tab.wav', 'tab', -24, { snrDb: 6 });
process.exit(failures ? 1 : 0);
