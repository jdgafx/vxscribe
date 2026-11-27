// Meeting mode (two channels) through the real daemon and Deepgram, without a browser: headless
// Chrome cannot grant tab capture (it needs a click on the toolbar button), so this client speaks
// the extension's exact /ws/live protocol (lib/uplink.js) with a stereo WAV: left = my microphone,
// right = the meeting tab. Midway it drops its socket and reconnects, as a reloaded extension
// would, and resumes from what the daemon says it holds.
//
//   E2E_DEEPGRAM=1 node test/e2e/meeting-stream.mjs   # live transcript (one Deepgram connection)
//   E2E_NO_KEY=1 node test/e2e/meeting-stream.mjs     # no key: audio kept, batch transcription queued

import { execFileSync } from 'node:child_process';
import { existsSync, mkdtempSync, readFileSync, writeFileSync } from 'node:fs';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { tmpdir } from 'node:os';
import { randomUUID } from 'node:crypto';
import { TestDaemon, waitFor, sleep, channelRms } from './test-daemon.mjs';
import { Uplink } from '../../lib/uplink.js';

const here = dirname(fileURLToPath(import.meta.url));
const repo = resolve(here, '../../..');
const work = process.env.E2E_WORKDIR ? resolve(process.env.E2E_WORKDIR) : mkdtempSync(join(tmpdir(), 'vxscribe-meeting-e2e-'));
const NO_KEY = process.env.E2E_DEEPGRAM !== '1' && process.env.E2E_NO_KEY === '1';
const daemon = new TestDaemon({ bin: process.env.VXSCRIBE_BIN || join(repo, 'target/debug/vxscribe'), work, port: Number(process.env.E2E_PORT || 47832), noKey: NO_KEY });
const checks = [];
const check = (name, ok, detail = '') => {
  checks.push({ name, ok: Boolean(ok), detail });
  console.log(`${ok ? 'PASS' : 'FAIL'} ${name}${detail ? ` - ${detail}` : ''}`);
};

/** A local store over a Map, for this Node client (the extension uses IndexedDB). */
class MapStore {
  rows = new Map();
  async put(s, seq, bytes) { this.rows.set(seq, bytes); }
  async range(s, from, to) { return [...this.rows].filter(([q]) => q >= from && q < to).sort((a, b) => a[0] - b[0]).map(([seq, bytes]) => ({ seq, bytes })); }
  async deleteBelow(s, seq) { for (const q of this.rows.keys()) if (q < seq) this.rows.delete(q); }
  async maxSeq() { return Math.max(-1, ...this.rows.keys()); }
  async clear() { this.rows.clear(); }
}

async function main() {
  if (process.env.E2E_DEEPGRAM !== '1' && !NO_KEY) throw new Error('set E2E_DEEPGRAM=1 (streams to Deepgram) or E2E_NO_KEY=1');
  const wav = join(work, 'meeting-stereo.wav');
  if (!existsSync(wav)) execFileSync(join(here, 'make-audio.sh'), [wav, '--stereo'], { stdio: 'inherit' });
  const raw = execFileSync('sox', [wav, '-t', 'raw', '-e', 'signed', '-b', '16', '-L', '-c', '2', '-r', '16000', '-'], { maxBuffer: 64 << 20 });
  const frameBytes = 1600 * 2 * 2;
  const frames = Math.ceil(raw.length / frameBytes);
  await daemon.start();

  const events = [];
  const session = { id: randomUUID(), mode: 'meeting', title: 'Quarterly planning (meet.google.com)', url: 'https://meet.google.com/abc-defg-hij', startedAt: new Date().toISOString() };
  const store = new MapStore();
  const open = () => {
    const up = new Uplink({ session, store, daemon: { url: `http://127.0.0.1:${daemon.port}`, token: daemon.token }, onEvent: (e) => events.push(e) });
    return up;
  };
  let up = await open().init();
  up.start();
  await waitFor(() => up.ready, { what: 'ready' });
  for (let i = 0; i < frames; i++) {
    const chunk = new Uint8Array(frameBytes);
    chunk.set(raw.subarray(i * frameBytes, Math.min(raw.length, (i + 1) * frameBytes)));
    if (i === 120) {
      // The extension reloads: this socket goes away mid-stream, a new client picks the session up.
      up.close();
      up = await open().init();
      up.start();
      await waitFor(() => up.ready, { what: 'ready after reconnect' });
      check('a reconnecting client resumes from what the daemon holds', up.ackedSeq >= 100 && up.ackedSeq <= 120, `daemon held ${up.ackedSeq} of 120 frames sent`);
    }
    await up.push(chunk);
    await sleep(25); // 4x real time
  }
  const saved = await Promise.race([up.stop(), sleep(120000).then(() => { throw new Error('not saved within 2 minutes'); })]);
  const meeting = await (await daemon.api(`/api/meetings/${session.id}`)).json();
  const ch = execFileSync('soxi', ['-c', meeting.audio_path]).toString().trim();
  const [me, them] = channelRms(meeting.audio_path, 2);
  check('the meeting recording is a 2-channel FLAC with my voice left and the tab right', ch === '2' && me > 0.02 && them > 0.02, `${meeting.audio_path} channels=${ch} rms L=${me.toFixed(3)} R=${them.toFixed(3)}`);
  if (NO_KEY) {
    check('without a key the meeting is kept and queued for batch transcription', saved.transcribed === false && meeting.status === 'captured', `${JSON.stringify(saved)} ${meeting.status}`);
    check('no Deepgram connection was made', daemon.deepgramConnections() === 0);
    return;
  }
  check('the meeting was saved with its live transcript', saved.transcribed === true, JSON.stringify(saved));

  const txt = await (await daemon.api(`/api/live/sessions/${session.id}/transcript?format=txt`)).text();
  const md = await (await daemon.api(`/api/live/sessions/${session.id}/transcript?format=md`)).text();
  writeFileSync(join(work, 'meeting.txt'), txt);
  writeFileSync(join(work, 'meeting.md'), md);
  console.log(`\n----- meeting.txt -----\n${txt}-----------------------\n`);
  const lines = txt.split('\n').filter((l) => /^\[\d\d:\d\d\]/.test(l));
  const said = (who) => lines.filter((l) => l.includes(`] ${who}:`)).join(' ').toLowerCase();
  check('the microphone channel reads as Me', /quarterly planning/.test(said('Me')) && /friday/.test(said('Me')) && /tuesday/.test(said('Me')), said('Me').slice(0, 120));
  check('the tab channel reads as a remote speaker', /denver/.test(said('Remote 1')) && /finance department/.test(said('Remote 1')), said('Remote 1').slice(0, 120));
  check('no sentence is attributed to both channels', !/denver|finance/.test(said('Me')) && !/quarterly|tuesday/.test(said('Remote 1')));
  console.log(`INFO Deepgram connections made: ${daemon.deepgramConnections()}`);
}

main()
  .catch((err) => check('meeting stream run', false, err.stack || String(err)))
  .finally(async () => {
    await daemon.stop();
    writeFileSync(join(work, 'meeting-results.json'), JSON.stringify(checks, null, 2));
    const failed = checks.filter((c) => !c.ok).length;
    console.log(`\n${checks.length - failed}/${checks.length} checks passed; artifacts: ${work}`);
    process.exit(failed ? 1 : 0);
  });
