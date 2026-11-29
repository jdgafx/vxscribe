// The phone web app end to end: headless Chromium emulating a Samsung Galaxy (A55 screen and touch,
// an A36's user agent) opens this checkout's daemon over HTTPS through a local TLS proxy that
// forwards like `tailscale serve` (X-Forwarded-For, the tailnet host name), so the phone is a
// paired *device*, exactly as on the tailnet. The phone's microphone is the private PipeWire
// server's default source playing TTS speech. Nothing is mocked: Deepgram and the notes model
// (E2E_LLM, default the local `claude` command) run for real.
//
//   test/e2e/private-audio.sh node test/e2e/phone-pwa.mjs
//
// Checks, in order:
//   pair      the desktop's pairing QR link opens the app signed in as a phone; desktop-only
//             panels are hidden; the app is installable (no installability errors, PNG icons,
//             share target), the service worker controls the page
//   think     Think out loud on the phone; the network drops mid-recording and Stop is pressed
//             offline: the recording waits on the phone; the library still opens from the copy
//             on the phone; back online it uploads by itself, is transcribed and written up;
//             the meeting page shows the write-up; Export saves the daemon's transcript
//   restart   Record, then the browser is SIGKILLed mid-recording and the desktop is unreachable;
//             the app is reopened: the recording so far is kept, uploads when the desktop is back
//   share     a voice memo shared from another app (the share target) uploads and is transcribed
//   long      a 10-minute recording (offline the whole time): every second is kept on the phone,
//             then it uploads and is transcribed

import { createRequire } from 'node:module';
import { execFileSync, spawn } from 'node:child_process';
import https from 'node:https';
import http from 'node:http';
import net from 'node:net';
import { mkdirSync, mkdtempSync, readFileSync, writeFileSync, existsSync, readdirSync } from 'node:fs';
import { join, dirname, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { tmpdir, homedir } from 'node:os';
import { TestDaemon, waitFor, sleep } from './test-daemon.mjs';

const here = dirname(fileURLToPath(import.meta.url));
const extRoot = resolve(here, '../..');
const repo = resolve(extRoot, '..');
const require = createRequire(process.env.PLAYWRIGHT_FROM || join(homedir(), 'dev/user-checks/package.json'));
const { chromium, devices } = require('playwright');

const PORT = Number(process.env.E2E_PORT || 47881);
const TLS_PORT = PORT + 1;
const HOST = 'vx-test-desktop.tail-test.ts.net';
const ORIGIN = `https://${HOST}:${TLS_PORT}`;
const PHONE_IP = '100.64.0.42'; // a tailnet (CGNAT) address
const bin = process.env.VXSCRIBE_BIN || join(repo, 'target/debug/vxscribe');
const work = process.env.E2E_WORKDIR ? resolve(process.env.E2E_WORKDIR) : mkdtempSync(join(tmpdir(), 'vxscribe-phone-pwa-'));
const [llmVendor, llmModel] = (process.env.E2E_LLM || 'local_cli:claude').split(/:(.*)/s);
const ALL = ['pair', 'think', 'restart', 'share', 'long'];
const SCENARIOS = (process.env.SCENARIOS || ALL.join(',')).split(',').map((s) => s.trim()).filter(Boolean);
const LONG_MIN = Number(process.env.LONG_MIN || 10);
const results = [];
const players = new Set();
let scenario = '';

function check(name, ok, detail = '') {
  results.push({ scenario, name, ok: Boolean(ok), detail: String(detail) });
  console.log(`${ok ? 'PASS' : 'FAIL'} [${scenario}] ${name}${detail ? ` - ${detail}` : ''}`);
  return ok;
}

if (!process.env.VX_PRIVATE_PULSE || process.env.PULSE_SERVER !== process.env.VX_PRIVATE_PULSE) {
  console.error('run this through test/e2e/private-audio.sh, so no audio reaches the real speakers');
  process.exit(2);
}

const daemon = new TestDaemon({ bin, work, port: PORT, llm: { vendor: llmVendor, model: llmModel } });
const cfgPath = join(daemon.cfgDir, 'config.json');
const cfg = JSON.parse(readFileSync(cfgPath, 'utf8'));
cfg.external_base_url = ORIGIN;
writeFileSync(cfgPath, JSON.stringify(cfg, null, 2));

// ---- fixtures ----
const audioDir = join(work, 'audio');
if (!existsSync(join(audioDir, 'think.wav'))) execFileSync(join(here, 'make-think-audio.sh'), [audioDir], { stdio: 'inherit' });
const piper = process.env.PIPER || join(homedir(), '.local/bin/piper');
const voices = join(homedir(), '.local/share/piper-voices');
function tts(name, text, voice = 'en_US-amy-medium') {
  const out = join(audioDir, `${name}.wav`);
  if (existsSync(out)) return out;
  const raw = join(audioDir, `${name}.raw.wav`);
  execFileSync('bash', ['-c', 'echo "$1" | "$2" -m "$3" -f "$4" >/dev/null 2>&1', '_', text, piper, join(voices, `${voice}.onnx`), raw]);
  execFileSync('sox', [raw, '-r', '48000', '-c', '1', '-b', '16', out, 'norm', '-3', 'pad', '0.5', '1']);
  return out;
}
const RESTART_TEXT = 'Note to self from the bus stop. The quarterly invoice for the roofing client goes out on Thursday, and the hardware store closes at six.';
const SHARE_TEXT = 'Voice memo. Remember to renew the car registration before the fifteenth of December.';
const LONG_TEXT = 'Long session marker. Minute check: the garden irrigation timer needs a new battery.';
const restartWav = tts('restart', RESTART_TEXT);
const shareWav = tts('memo', SHARE_TEXT);
const longWav = tts('long', LONG_TEXT, 'en_US-ryan-high');

// ---- TLS proxy like `tailscale serve`: HTTPS on the tailnet name -> the daemon on loopback ----
const tlsDir = join(work, 'tls');
mkdirSync(tlsDir, { recursive: true });
if (!existsSync(join(tlsDir, 'cert.pem'))) {
  execFileSync('openssl', ['req', '-x509', '-newkey', 'rsa:2048', '-nodes', '-days', '2', '-subj', `/CN=${HOST}`, '-addext', `subjectAltName=DNS:${HOST}`, '-keyout', join(tlsDir, 'key.pem'), '-out', join(tlsDir, 'cert.pem')], { stdio: 'ignore' });
}
const spki = execFileSync('bash', ['-c', `openssl x509 -in "$1" -pubkey -noout | openssl pkey -pubin -outform der | openssl dgst -sha256 -binary | base64`, '_', join(tlsDir, 'cert.pem')]).toString().trim();
let desktopReachable = true;
const forwardHeaders = (h) => ({ ...h, 'x-forwarded-for': PHONE_IP, 'x-forwarded-proto': 'https', 'tailscale-user-login': 'phone@test' });
const proxy = https.createServer({ key: readFileSync(join(tlsDir, 'key.pem')), cert: readFileSync(join(tlsDir, 'cert.pem')) }, (req, res) => {
  if (!desktopReachable) return req.socket.destroy();
  const up = http.request({ host: '127.0.0.1', port: PORT, method: req.method, path: req.url, headers: forwardHeaders(req.headers) }, (r) => {
    res.writeHead(r.statusCode, r.headers);
    r.pipe(res);
  });
  up.on('error', () => res.destroy());
  req.pipe(up);
});
proxy.on('upgrade', (req, socket, head) => {
  if (!desktopReachable) return socket.destroy();
  const up = net.connect(PORT, '127.0.0.1', () => {
    const lines = [`${req.method} ${req.url} HTTP/1.1`, ...Object.entries(forwardHeaders(req.headers)).map(([k, v]) => `${k}: ${v}`), '', ''];
    up.write(lines.join('\r\n'));
    up.write(head);
    socket.pipe(up).pipe(socket);
  });
  up.on('error', () => socket.destroy());
  socket.on('error', () => up.destroy());
});
await new Promise((r) => proxy.listen(TLS_PORT, '127.0.0.1', r));

// ---- the phone ----
const A36_UA = 'Mozilla/5.0 (Linux; Android 15; SM-A366B) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/133.0.0.0 Mobile Safari/537.36';
const phoneEnv = { ...process.env, ...daemon.dirs };
async function launchPhone(profile) {
  const { defaultBrowserType, ...galaxy } = devices['Galaxy A55'];
  const ctx = await chromium.launchPersistentContext(profile, {
    channel: 'chromium',
    headless: true,
    ...galaxy,
    userAgent: A36_UA,
    acceptDownloads: true,
    env: phoneEnv,
    args: [
      `--host-resolver-rules=MAP ${HOST} 127.0.0.1`,
      // Trust this test's certificate the way a phone trusts the tailnet's real *.ts.net one
      // (service workers refuse an untrusted certificate even with --ignore-certificate-errors).
      `--ignore-certificate-errors-spki-list=${spki}`,
      '--auto-accept-camera-and-microphone-capture',
    ],
  });
  await ctx.grantPermissions(['microphone'], { origin: ORIGIN });
  return ctx;
}
const pageOf = async (ctx) => ctx.pages()[0] || ctx.newPage();

function playMic(file, seconds) {
  const p = spawn('paplay', ['--device=vxmic', file], { env: { PATH: process.env.PATH, HOME: process.env.HOME, PULSE_SERVER: process.env.VX_PRIVATE_PULSE }, stdio: 'ignore' });
  players.add(p);
  p.on('exit', () => players.delete(p));
  if (seconds) setTimeout(() => p.kill('SIGKILL'), seconds * 1000);
  return new Promise((r) => p.on('exit', r));
}
async function loopMic(file, seconds) {
  const end = Date.now() + seconds * 1000;
  while (Date.now() < end) {
    await playMic(file, Math.max(1, (end - Date.now()) / 1000));
    await sleep(Math.min(8000, Math.max(0, end - Date.now())));
  }
}

function browserPids(profile) {
  const out = [];
  for (const d of readdirSync('/proc')) {
    if (!/^\d+$/.test(d)) continue;
    try {
      if (readFileSync(`/proc/${d}/cmdline`, 'utf8').includes(`--user-data-dir=${profile}`)) out.push(Number(d));
    } catch {}
  }
  return out;
}

const phoneRecs = (page) => page.evaluate(() => VxStore.listRecs());
const recOf = async (page, id) => (await phoneRecs(page)).find((r) => r.id === id);
const api = async (path) => (await daemon.api(path)).json();
const settled = (id, timeout = 600000) =>
  waitFor(async () => {
    const m = await api(`/api/meetings/${id}`);
    return ['completed', 'failed', 'no_speech'].includes(m.status) ? m : null;
  }, { timeout, every: 2000, what: `meeting ${id} finished` });

async function startHere(page, which) {
  await page.tap(which === 'think' ? '#btn-here-think' : '#btn-here-record');
  await page.waitForSelector('#here-live:not([hidden])', { timeout: 15000 });
  return waitFor(async () => (await phoneRecs(page)).find((r) => r.state === 'recording'), { what: 'recording row on the phone' });
}
async function stopHere(page) {
  await page.tap('#btn-here-stop');
  await page.waitForSelector('#btn-here-stop[hidden]', { state: 'attached', timeout: 15000 });
}

let profile;
let ctx;
let page;
let thinkMeetingId;
const run = {
  async pair() {
    profile = mkdtempSync(join(work, 'phone-profile-'));
    ctx = await launchPhone(profile);
    page = await pageOf(ctx);
    // The desktop owner makes the pairing QR (Recorder › Generate Pairing QR).
    const bundle = await (await fetch(`http://127.0.0.1:${PORT}/api/pairing/qr`, { method: 'POST', headers: { Authorization: `Bearer ${daemon.token}` } })).json();
    check('the pairing QR is an https link to the web app', bundle.web_url?.startsWith(`${ORIGIN}/#token=`), (bundle.web_url || '').replace(/token=.*/, 'token=…'));
    await page.goto(bundle.web_url);
    await page.waitForFunction(() => document.getElementById('status-badge').textContent !== 'Connecting…');
    check('the token is kept and stripped from the address bar', !page.url().includes('token='), page.url());
    const health = await page.evaluate(() => vxApi('/api/health'));
    check('the phone is a paired device (through the tailscale-style proxy)', health.caller === 'device', health.caller);
    const visible = await page.evaluate(() => Object.fromEntries(['here-panel', 'recorder-panel', 'pairing-panel', 'accounts-panel', 'owner-nav', 'meetings-panel'].map((id) => [id, !document.getElementById(id).hidden])));
    check('the phone shows Record Here and the library; desktop-only panels are hidden', visible['here-panel'] && visible['meetings-panel'] && !visible['recorder-panel'] && !visible['pairing-panel'] && !visible['accounts-panel'] && !visible['owner-nav'], JSON.stringify(visible));
    const width = await page.evaluate(() => [document.documentElement.scrollWidth, innerWidth]);
    check('phone layout: no sideways scrolling', width[0] <= width[1], `${width[0]} <= ${width[1]}`);
    await page.waitForFunction(() => navigator.serviceWorker?.controller, null, { timeout: 15000 }).catch(() => page.reload());
    await page.waitForFunction(() => navigator.serviceWorker?.controller, null, { timeout: 15000 });
    check('the service worker controls the app (works offline)', true);
    const cdp = await ctx.newCDPSession(page);
    const inst = await cdp.send('Page.getInstallabilityErrors');
    check('installable: Chrome reports no installability errors', inst.installabilityErrors.length === 0, JSON.stringify(inst.installabilityErrors));
    const manifest = await cdp.send('Page.getAppManifest');
    const m = JSON.parse(manifest.data || '{}');
    check('manifest: standalone, 192 and 512 PNG icons, a maskable icon, an audio share target', m.display === 'standalone' && m.icons.some((i) => i.sizes === '192x192') && m.icons.some((i) => i.sizes === '512x512') && m.icons.some((i) => i.purpose === 'maskable') && m.share_target?.params?.files?.[0]?.accept?.includes('audio/*'), JSON.stringify(manifest.errors));
    await page.screenshot({ path: join(work, 'phone-home.png'), fullPage: true });
  },

  async think() {
    const rec = await startHere(page, 'think');
    check('Think out loud starts on the phone (one tap)', rec.kind === 'think', rec.title);
    const playing = playMic(join(audioDir, 'think.wav'), 64);
    await sleep(25000);
    await ctx.setOffline(true);
    desktopReachable = false;
    check('the network drops 25 s into the session', true);
    await playing;
    await stopHere(page);
    const saved = await recOf(page, rec.id);
    check('Stop offline: the recording waits on the phone, not lost', saved.state === 'queued' && saved.chunks >= 55 && saved.bytes > 100000, `${saved.state}, ${saved.chunks} chunks, ${saved.bytes} bytes`);
    const queuedText = await page.textContent('#here-list');
    check('the phone lists it as waiting to upload', /Waiting to upload/.test(queuedText), queuedText.slice(0, 120));
    await page.reload();
    await page.waitForSelector('#here-panel:not([hidden])');
    check('the app opens offline (from the service worker)', true);
    const lib = await page.textContent('#library-status');
    check('offline, the library opens from the copy on the phone', /Offline: showing the copy saved on this device/.test(lib), lib);
    await ctx.setOffline(false);
    desktopReachable = true;
    await page.evaluate(() => VxRecorder.sync());
    const up = await waitFor(async () => {
      const r = await recOf(page, rec.id);
      return r.state === 'done' ? r : null;
    }, { timeout: 60000, what: 'upload after reconnecting' });
    thinkMeetingId = up.meetingId;
    check('back online it uploads by itself and the audio leaves the phone', !!up.meetingId && (await page.evaluate((id) => VxStore.audioOf(id).then((b) => b.size), rec.id)) === 0, up.meetingId);
    const mt = await settled(up.meetingId);
    check('transcribed and written up on the desktop', mt.status === 'completed' && mt.summary_md?.includes('**Type:** Think out loud'), `${mt.status} ${mt.error_message || ''}`);
    check('filed as Think out loud from the phone', mt.source.startsWith('think:phone:') && mt.audio_format === 'webm', `${mt.source} ${mt.audio_format}`);
    check('the recording length survived the offline stop', mt.duration_ms / 1000 > 55 && mt.duration_ms / 1000 < 80, `${mt.duration_ms / 1000} s`);
    check('the write-up has the decision said before the network dropped (web app, not native)', /web app/i.test((mt.summary_md.split('\n## Decisions\n')[1] || '').split('\n## ')[0]), (mt.summary_md.split('\n## Decisions\n')[1] || '').split('\n## ')[0].trim());
    writeFileSync(join(work, 'phone-think-writeup.md'), mt.summary_md);
    await page.goto(`${ORIGIN}/#meeting=${mt.id}`);
    await page.waitForFunction((t) => document.getElementById('meeting-title').textContent === t, mt.title, { timeout: 15000 });
    const shown = await page.textContent('#meeting-summary');
    check('the phone shows the write-up and the transcript', /Decisions/.test(shown) && (await page.locator('#meeting-transcript li').count()) > 3);
    const dl = page.waitForEvent('download');
    await page.tap('#meeting-export-md');
    const file = await dl;
    const path = join(work, 'phone-export.md');
    await file.saveAs(path);
    const want = await (await daemon.api(`/api/meetings/${mt.id}/transcript?format=md`)).text();
    check("Export on the phone saves the daemon's transcript byte for byte", readFileSync(path, 'utf8') === want, file.suggestedFilename());
    await page.screenshot({ path: join(work, 'phone-meeting.png'), fullPage: true });
    await page.goto(`${ORIGIN}/`);
  },

  async restart() {
    await page.waitForSelector('#here-panel:not([hidden])');
    const rec = await startHere(page, 'record');
    await playMic(restartWav);
    await sleep(1500);
    desktopReachable = false; // the laptop goes to sleep too
    const pids = browserPids(profile);
    for (const pid of pids) try { process.kill(pid, 'SIGKILL'); } catch {}
    check('the phone browser is killed mid-recording', pids.length > 0, `${pids.length} processes`);
    await ctx.close().catch(() => {});
    ctx = await launchPhone(profile);
    page = await pageOf(ctx);
    await page.goto(`${ORIGIN}/`);
    await page.waitForSelector('#here-panel:not([hidden])');
    const kept = await waitFor(async () => {
      const r = await recOf(page, rec.id);
      return r && r.state !== 'recording' ? r : null;
    }, { what: 'recovery after the restart' });
    check('after the restart the recording so far is kept and queued', kept.state === 'queued' && kept.chunks >= 8, `${kept.state}, ${kept.chunks} chunks; ${kept.note}`);
    desktopReachable = true;
    await page.evaluate(() => VxRecorder.sync());
    const up = await waitFor(async () => {
      const r = await recOf(page, rec.id);
      return r.state === 'done' ? r : null;
    }, { timeout: 60000, what: 'upload once the desktop is back' });
    const mt = await settled(up.meetingId);
    const txt = await (await daemon.api(`/api/meetings/${mt.id}/transcript?format=txt`)).text();
    check('the recording cut off by the restart is transcribed', /roofing/i.test(txt) && /Thursday/i.test(txt), txt.split('\n').slice(-3).join(' | '));
  },

  async share() {
    // What Android does when a voice memo is shared to the installed app: a multipart POST to the
    // manifest's share_target action, answered by the service worker.
    await page.goto(`${ORIGIN}/`);
    await page.waitForFunction(() => navigator.serviceWorker?.controller);
    const bytes = readFileSync(shareWav).toString('base64');
    await page.evaluate((b64) => {
      const form = document.createElement('form');
      form.method = 'POST';
      form.action = '/share-target';
      form.enctype = 'multipart/form-data';
      const input = document.createElement('input');
      input.type = 'file';
      input.name = 'audio';
      const dt = new DataTransfer();
      dt.items.add(new File([Uint8Array.from(atob(b64), (c) => c.charCodeAt(0))], 'Voice 012 car registration.wav', { type: 'audio/wav' }));
      input.files = dt.files;
      form.append(input);
      document.body.append(form);
      form.submit();
    }, bytes);
    await page.waitForURL((u) => u.pathname === '/' && !u.search.includes('shared='), { timeout: 15000 }).catch(() => {});
    await page.waitForSelector('#here-panel:not([hidden])');
    const status = await page.textContent('#here-status');
    check('the share target takes the file and the app says so', /1 shared file added/.test(status), status);
    const shared = await waitFor(async () => (await phoneRecs(page)).find((r) => r.shared && r.state === 'done'), { timeout: 60000, what: 'shared memo uploaded' });
    const mt = await settled(shared.meetingId);
    const txt = await (await daemon.api(`/api/meetings/${mt.id}/transcript?format=txt`)).text();
    check('the shared memo is transcribed', /registration/i.test(txt) && /December/i.test(txt), `${mt.title}: ${txt.split('\n').slice(-2).join(' ')}`);
  },

  async long() {
    await page.goto(`${ORIGIN}/`);
    await page.waitForSelector('#here-panel:not([hidden])');
    await ctx.setOffline(true);
    desktopReachable = false;
    const rec = await startHere(page, 'record');
    await loopMic(longWav, LONG_MIN * 60);
    await stopHere(page);
    const saved = await recOf(page, rec.id);
    const expect = LONG_MIN * 60;
    // MediaRecorder's 1 s timeslice is a minimum, so there are a few chunks fewer than seconds;
    // the decoded length of the uploaded file below is what proves nothing was lost.
    check(`a ${LONG_MIN}-minute recording, offline the whole time, is kept on the phone as it goes`, saved.state === 'queued' && saved.chunks >= expect * 0.95, `${saved.chunks} chunks for ${expect} s, ${(saved.bytes / 1e6).toFixed(1)} MB`);
    await ctx.setOffline(false);
    desktopReachable = true;
    await page.evaluate(() => VxRecorder.sync());
    const up = await waitFor(async () => {
      const r = await recOf(page, rec.id);
      return r.state === 'done' ? r : null;
    }, { timeout: 120000, what: 'long upload' });
    const mt = await settled(up.meetingId, 900000);
    const txt = await (await daemon.api(`/api/meetings/${mt.id}/transcript?format=txt`)).text();
    const hits = (txt.match(/irrigation/gi) || []).length;
    const time = (execFileSync('bash', ['-c', 'ffmpeg -hide_banner -i "$1" -f null - 2>&1 | grep -o "time=[0-9:.]*" | tail -1', '_', mt.audio_path]).toString().match(/time=(\d+):(\d+):([\d.]+)/) || []).slice(1).map(Number);
    const sec = time.length ? time[0] * 3600 + time[1] * 60 + time[2] : 0;
    check('the uploaded file decodes to the full length (no second lost)', sec >= expect - 2, `${sec.toFixed(1)} s decoded for ${expect} s recorded`);
    check('the long recording is transcribed end to end', mt.duration_ms / 1000 >= expect - 10 && hits >= LONG_MIN * 3, `${(mt.duration_ms / 1000).toFixed(0)} s, "irrigation" heard ${hits} times`);
  },
};

async function main() {
  if (!existsSync(bin)) throw new Error(`${bin} not built: run cargo build -p vx-app`);
  await daemon.start();
  await fetch(`http://127.0.0.1:${PORT}/api/settings`, {
    method: 'POST',
    headers: { Authorization: `Bearer ${daemon.token}`, 'content-type': 'application/json' },
    body: JSON.stringify({ host_name: 'Chris' }),
  });
  console.log(`phone at ${ORIGIN} (proxy -> 127.0.0.1:${PORT}); notes model ${llmVendor} ${llmModel}`);
  for (const name of SCENARIOS) {
    scenario = name;
    console.log(`\n===== ${name} =====`);
    try {
      await run[name]();
    } catch (err) {
      check('scenario ran to the end', false, err.stack || String(err));
      if (name === 'pair') break;
    }
  }
}

main()
  .catch((err) => check('run', false, err.stack || String(err)))
  .finally(async () => {
    for (const p of players) p.kill('SIGKILL');
    await ctx?.close().catch(() => {});
    await daemon.stop();
    proxy.close();
    writeFileSync(join(work, 'phone-pwa-results.json'), JSON.stringify(results, null, 2));
    const failed = results.filter((c) => !c.ok);
    console.log(`\n${results.length - failed.length}/${results.length} checks passed; artifacts: ${work}`);
    for (const f of failed) console.log(`  FAILED [${f.scenario}] ${f.name}: ${f.detail.slice(0, 400)}`);
    process.exit(failed.length ? 1 : 0);
  });
