// Run through ns-run.sh (netdrop|netstall|offlinestop|diskfull) or directly for SCENARIO=kill:
//   SCENARIO=kill WORK=$(mktemp -d) PORT=47851 VXSCRIBE_BIN=../../../../target/debug/vxscribe node faults.mjs
// Streams to Deepgram (DEEPGRAM_API_KEY from the environment); the daemon is a separate test instance.
// Fault injection for the VX Scribe live path (the extension's exact /ws/live protocol, lib/uplink.js),
// against an isolated daemon (own port, own XDG dirs). SCENARIO=kill|netdrop|diskfull.
// Pass: the saved meeting's FLAC decodes to exactly the PCM that was sent (every frame, both channels,
// byte for byte), and with a key, each sentence of the transcript appears once.
import { execFileSync, execSync } from 'node:child_process';
import { existsSync, writeFileSync, readFileSync } from 'node:fs';
import { join } from 'node:path';
import { randomUUID } from 'node:crypto';
import { dirname, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const EXT = resolve(dirname(fileURLToPath(import.meta.url)), '../../..');
const { TestDaemon, waitFor, sleep } = await import(`${EXT}/test/e2e/test-daemon.mjs`);
const { Uplink } = await import(`${EXT}/lib/uplink.js`);

const SCENARIO = process.env.SCENARIO;
const work = process.env.WORK;
const AT = Number(process.env.FAULT_AT || 120); // frame at which the fault starts
const HOLD = Number(process.env.FAULT_FRAMES || 60); // frames pushed while the fault lasts
const PACE = Number(process.env.PACE_MS || 50); // ms between 100 ms frames (50 = 2x real time)
const daemon = new TestDaemon({ bin: process.env.VXSCRIBE_BIN || resolve(EXT, '../target/debug/vxscribe'), work, port: Number(process.env.PORT) });
const checks = [];
const check = (name, ok, detail = '') => {
  checks.push({ name, ok: Boolean(ok), detail });
  console.log(`${ok ? 'PASS' : 'FAIL'} ${name}${detail ? ` - ${detail}` : ''}`);
};
const sh = (cmd) => cmd && execSync(cmd, { stdio: 'inherit', shell: '/bin/bash' });

// Browsers fire close after a failed connect (WHATWG "fail the WebSocket connection"); Node 22's WebSocket fires
// only error and stays CONNECTING, so the uplink would never retry here. Emulate the browser.
const browserLikeConnect = (url, protocols) => {
  const ws = new WebSocket(url, protocols);
  ws.addEventListener('error', () => {
    setTimeout(() => { if (ws.readyState === WebSocket.CONNECTING && ws.onclose) ws.onclose({ code: 1006 }); }, 0);
  });
  return ws;
};

class MapStore {
  rows = new Map();
  async put(s, seq, bytes) { this.rows.set(seq, bytes); }
  async range(s, from, to) { return [...this.rows].filter(([q]) => q >= from && q < to).sort((a, b) => a[0] - b[0]).map(([seq, bytes]) => ({ seq, bytes })); }
  async deleteBelow(s, seq) { for (const q of this.rows.keys()) if (q < seq) this.rows.delete(q); }
  async maxSeq() { return Math.max(-1, ...this.rows.keys()); }
  async clear() { this.rows.clear(); }
}

async function main() {
  const wav = join(work, 'meeting-stereo.wav');
  if (!existsSync(wav)) execFileSync(join(EXT, 'test/e2e/make-audio.sh'), [wav, '--stereo'], { stdio: 'inherit' });
  const raw = execFileSync('sox', [wav, '-t', 'raw', '-e', 'signed', '-b', '16', '-L', '-c', '2', '-r', '16000', '-'], { maxBuffer: 64 << 20 });
  const frameBytes = 1600 * 2 * 2;
  const frames = Math.ceil(raw.length / frameBytes);
  const sent = Buffer.alloc(frames * frameBytes);
  raw.copy(sent);
  await daemon.start();
  const events = [];
  const session = { id: randomUUID(), mode: 'meeting', title: `fault ${SCENARIO}`, url: 'https://meet.google.com/abc-defg-hij', startedAt: new Date().toISOString() };
  const store = new MapStore();
  const open = () => new Uplink({ session, store, connect: browserLikeConnect, daemon: { url: `http://127.0.0.1:${daemon.port}`, token: daemon.token },
    onEvent: (e) => { events.push({ t: Date.now(), ...e }); if (e.type === 'error' || (e.type === 'uplink' && /error|reconnecting|local/.test(e.state))) console.log('EVENT', JSON.stringify(e)); } });
  let up = await open().init();
  up.start();
  await waitFor(() => up.ready, { what: 'ready' });
  let faultEnded = false;
  for (let i = 0; i < frames; i++) {
    if (i === AT) {
      console.log(`INFO fault ${SCENARIO} at frame ${i}, daemon holds ${up.ackedSeq}`);
      if (SCENARIO === 'kill') await daemon.stop('SIGKILL');
      else sh(process.env.FAULT_CMD);
    }
    if (i === AT + HOLD) {
      console.log(`INFO fault ends at frame ${i}; client state: ready=${up.ready} closed=${up.closed} acked=${up.ackedSeq} unsent-local=${store.rows.size}`);
      if (SCENARIO === 'kill') await daemon.start();
      else sh(process.env.RESTORE_CMD);
      faultEnded = true;
      if (up.closed) {
        // The extension's own recovery after a refused session: Finish & save / Resume opens a new uplink
        // over the same local store (sw.js resume -> offscreen.js resume).
        check('after the fault the uplink kept reconnecting by itself (no Resume needed)', false, 'the daemon sent a fatal error; the uplink stopped');
        up = await open().init();
        up.start();
      }
    }
    const chunk = sent.subarray(i * frameBytes, (i + 1) * frameBytes);
    await up.push(new Uint8Array(chunk));
    await sleep(PACE);
  }
  if (faultEnded && !checks.some((c) => c.name.startsWith('after the fault'))) check('after the fault the uplink kept reconnecting by itself (no Resume needed)', true);
  const stopAt = Date.now();
  const saved = await Promise.race([up.stop(), sleep(240000).then(() => { throw new Error('not saved within 4 minutes'); })]);
  const meeting = await (await daemon.api(`/api/meetings/${session.id}`)).json();
  const pcm = execFileSync('ffmpeg', ['-hide_banner', '-loglevel', 'error', '-i', meeting.audio_path, '-f', 's16le', '-ac', '2', '-ar', '16000', '-'], { maxBuffer: 256 << 20 });
  let firstDiff = -1;
  for (let i = 0; i < Math.min(pcm.length, sent.length); i++) if (pcm[i] !== sent[i]) { firstDiff = i; break; }
  check('the saved recording is every frame sent, byte for byte, both channels', pcm.length === sent.length && firstDiff === -1,
    `${meeting.audio_path}: ${pcm.length / frameBytes} of ${frames} frames, first differing byte ${firstDiff} (frame ${firstDiff < 0 ? '-' : Math.floor(firstDiff / frameBytes)})`);
  if (SCENARIO === 'offlinestop') {
    const waited = (Date.now() - stopAt) / 1000;
    check('Stop while Deepgram is unreachable still saves the meeting, queued for batch transcription', saved.transcribed === false && ['captured', 'transcribing'].includes(meeting.status),
      `saved ${waited.toFixed(1)} s after Stop; ${JSON.stringify(saved)} status=${meeting.status}`);
    const hold = Number(process.env.OFFLINE_HOLD_S || 0); // how long the network stays down after the save
    if (hold) {
      await sleep(hold * 1000);
      const m = await (await daemon.api(`/api/meetings/${session.id}`)).json();
      console.log(`INFO after ${hold} s offline: status=${m.status} error=${m.error_message}`);
    }
    sh(process.env.RESTORE_CMD);
    const done = await waitFor(async () => { const m = await (await daemon.api(`/api/meetings/${session.id}`)).json(); return m.transcript_json || (m.status !== 'captured' && m.status !== 'transcribing' ? m : null) ? m : null; }, { timeout: 420000, every: 2000, what: 'batch transcript after the network came back' });
    const t = typeof done.transcript_json === 'string' ? JSON.parse(done.transcript_json) : null;
    const low = (t?.segments || []).map((x) => x.text).join(' ').toLowerCase();
    check('once Deepgram is reachable the queued meeting is transcribed by itself', ['quarterly planning', 'denver', 'friday', 'finance department', 'tuesday'].every((k) => low.includes(k)), `status=${done.status} ${low.slice(0, 160)}`);
    return;
  }
  check('the meeting was saved with its live transcript', saved.transcribed === true, JSON.stringify(saved));
  if (saved.transcribed) {
    const txt = await (await daemon.api(`/api/live/sessions/${session.id}/transcript?format=txt`)).text();
    writeFileSync(join(work, `${SCENARIO}.txt`), txt);
    console.log(`----- transcript -----\n${txt}----------------------`);
    const low = txt.toLowerCase();
    const once = (re) => (low.match(re) || []).length;
    const phrases = [/quarterly planning/g, /denver/g, /friday/g, /finance department/g, /tuesday/g];
    check('each sentence is in the transcript exactly once', phrases.every((p) => once(p) === 1), phrases.map((p) => `${p.source}=${once(p)}`).join(' '));
  }
  console.log(`INFO Deepgram connections: ${daemon.deepgramConnections()}`);
}

main()
  .catch((err) => check(`${SCENARIO} run`, false, err.stack || String(err)))
  .finally(async () => {
    await daemon.stop();
    writeFileSync(join(work, `${SCENARIO}-results.json`), JSON.stringify(checks, null, 2));
    const failed = checks.filter((c) => !c.ok).length;
    console.log(`\n${SCENARIO}: ${checks.length - failed}/${checks.length} checks passed; artifacts: ${work}`);
    process.exit(failed ? 1 : 0);
  });
