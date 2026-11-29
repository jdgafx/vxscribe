// See live words on a RUNNING daemon (the installed one, or any) without recording anyone: a
// synthetic three-voice meeting (local TTS: "Chris" on the microphone channel, two remote voices
// on the meeting channel) is streamed in real time to /ws/live as a live-words session
// (`mirror: true`). Open the dashboard and the phone app while it runs and watch the words appear.
// No microphone or speaker is opened, nothing is played, and no meeting is saved (a live-words
// session keeps no audio and makes no meeting). About 60 s of Deepgram streaming.
//
//   node extension/test/e2e/live-words-demo.mjs              # daemon from ~/.config/universal-vxscribe
//   VX_URL=http://127.0.0.1:47821 node extension/test/e2e/live-words-demo.mjs
//
// Needs the daemon's owner token (the config folder's owner_token, readable only by this user),
// piper with the en_US-ryan-high and en_US-amy-medium voices, and sox.

import { execFileSync } from 'node:child_process';
import { existsSync, mkdtempSync, readFileSync, rmSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { homedir, tmpdir } from 'node:os';
import { randomUUID } from 'node:crypto';

const here = dirname(fileURLToPath(import.meta.url));
const cfgDir = join(process.env.XDG_CONFIG_HOME || join(homedir(), '.config'), 'universal-vxscribe');
const cfg = JSON.parse(readFileSync(join(cfgDir, 'config.json'), 'utf8'));
const base = process.env.VX_URL || `http://${cfg.bind_addr || '127.0.0.1:47821'}`;
const token = readFileSync(join(cfgDir, 'owner_token'), 'utf8').trim();
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

const work = mkdtempSync(join(tmpdir(), 'vx-live-demo-'));
try {
  execFileSync(join(here, 'make-meeting-audio.sh'), [work], { stdio: ['ignore', 'ignore', 'inherit'] });
  if (!existsSync(join(work, 'mic.wav'))) throw new Error('fixture not made');
  // Left = microphone (Chris), right = the meeting (two remote voices); 16 kHz 16-bit.
  const raw = execFileSync('sox', ['-M', join(work, 'mic.wav'), join(work, 'tab.wav'), '-t', 'raw', '-e', 'signed', '-b', '16', '-L', '-c', '2', '-r', '16000', '-'], { maxBuffer: 64 << 20 });
  const frameBytes = 1600 * 2 * 2;
  const frames = Math.ceil(raw.length / frameBytes);
  const id = randomUUID();
  const ws = new WebSocket(`${base.replace(/^http/, 'ws')}/ws/live`, ['vx-live', `vx-bearer.${token}`]);
  ws.binaryType = 'arraybuffer';
  let ready = false;
  let finalized = false;
  ws.onmessage = (event) => {
    const msg = JSON.parse(event.data);
    if (msg.type === 'ready') ready = true;
    else if (msg.type === 'transcript' && msg.final) for (const p of msg.pieces) console.log(`[final] ${p.label}: ${p.text}`);
    else if (msg.type === 'finalized') finalized = true;
    else if (msg.type === 'error') console.error(`daemon: ${msg.message}`);
  };
  ws.onopen = () => ws.send(JSON.stringify({ session_id: id, mode: 'meeting', title: 'Live words demo (synthetic voices, nothing saved)', started_at: new Date().toISOString(), sample_rate: 16000, frame_ms: 100, mirror: true }));
  ws.onclose = () => { if (!finalized) console.error('the daemon closed the connection'); };
  for (let i = 0; i < 100 && !ready; i++) await sleep(100);
  if (!ready) throw new Error(`no answer from ${base}/ws/live (is the daemon running, is this its owner token?)`);
  console.log(`Streaming ${(frames / 10).toFixed(0)} s of synthetic meeting audio to ${base}. Open the dashboard and the phone app now.`);
  const t0 = Date.now();
  for (let i = 0; i < frames; i++) {
    const frame = new Uint8Array(4 + frameBytes);
    new DataView(frame.buffer).setUint32(0, i, true);
    frame.set(raw.subarray(i * frameBytes, Math.min(raw.length, (i + 1) * frameBytes)), 4);
    ws.send(frame);
    const due = t0 + (i + 1) * 100 - Date.now(); // real time
    if (due > 0) await sleep(due);
  }
  ws.send(JSON.stringify({ type: 'stop', frames }));
  for (let i = 0; i < 300 && !finalized; i++) await sleep(100);
  console.log(finalized ? 'Done: the session ended (no meeting was saved).' : 'Stop sent; the daemon is still finishing.');
  ws.close();
} finally {
  rmSync(work, { recursive: true, force: true });
}
