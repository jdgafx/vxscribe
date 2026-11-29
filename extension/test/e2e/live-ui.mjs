// Live transcript in the dashboard and in the phone app, end to end, with nothing mocked:
// this checkout's daemon on its own port and folders (Settings › Your name = "Chris"), Deepgram's
// live stream, the desktop dashboard in one headless Chromium, the phone app in a second one
// emulating a Galaxy (touch, mobile UA) through a TLS proxy that forwards like `tailscale serve`
// (so the phone is a paired device), and the Chrome extension in a third.
//
//   test/e2e/private-audio.sh node test/e2e/live-ui.mjs
//   SCENARIOS=extension,native test/e2e/private-audio.sh node test/e2e/live-ui.mjs
//
// Always through private-audio.sh: the microphone is that private PipeWire server's default source
// (a null sink fed with paplay, playing a TTS voice) and the speakers are its null sink, so no real
// device is opened, Chris's default devices are never touched and nobody is recorded.
//
// Scenarios:
//   extension  the extension records a meeting tab (two remote TTS voices) and the microphone (a
//              third voice). The dashboard and the phone, open before Record, show the words as
//              they are spoken (interim greyed, then final) labelled Chris / Remote n; a second
//              dashboard opened mid-meeting catches up and then streams; the dashboard's socket is
//              dropped mid-meeting and every line is still there once; after Stop the live text
//              is the daemon's final transcript, and the saved meeting's page shows names.
//   native     the dashboard's own Start Recording (the daemon's recorder: microphone + speaker
//              monitor), with speech from the first moment: words live on both screens; the
//              recording is saved as before (one meeting, its own FLAC).
//   think      the dashboard's Think out loud (native, microphone only): live, every line "Chris".
//   phone      the phone records with its own microphone: its words stream to the desktop live
//              and show on the phone and the dashboard; Stop uploads the recording as before.
//
// Evidence: timestamped screenshots of each screen mid-sentence (interim words showing) and at the
// end, in docs/live-ui/ (E2E_SHOTS overrides), plus screen recordings and latency.json in the work dir.
// Latency: from the moment the voice starts (the player's start plus the measured leading
// silence of the file) to the first word drawn on each screen (Date.now() in the page).

import { createRequire } from 'node:module';
import { execFileSync, spawn } from 'node:child_process';
import { createServer } from 'node:http';
import https from 'node:https';
import http from 'node:http';
import net from 'node:net';
import { mkdirSync, mkdtempSync, readFileSync, writeFileSync, existsSync, readdirSync, readlinkSync, statSync } from 'node:fs';
import { join, dirname, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { tmpdir, homedir } from 'node:os';
import { TestDaemon, waitFor, sleep } from './test-daemon.mjs';

const here = dirname(fileURLToPath(import.meta.url));
const extRoot = resolve(here, '../..');
const repo = resolve(extRoot, '..');
const require = createRequire(process.env.PLAYWRIGHT_FROM || join(homedir(), 'dev/user-checks/package.json'));
const { chromium, devices } = require('playwright');

const EXT_ID = 'ceoaaengebmlofhfbgihcbcpbpjoemak';
const PORT = Number(process.env.E2E_PORT || 47921);
const TLS_PORT = PORT + 1;
const HOST = 'vx-test-desktop.tail-test.ts.net';
const ORIGIN = `https://${HOST}:${TLS_PORT}`;
const PHONE_IP = '100.64.0.42';
const bin = process.env.VXSCRIBE_BIN || join(repo, 'target/debug/vxscribe');
const work = process.env.E2E_WORKDIR ? resolve(process.env.E2E_WORKDIR) : mkdtempSync(join(tmpdir(), 'vxscribe-live-ui-'));
const SHOTS = resolve(process.env.E2E_SHOTS || join(repo, 'docs/live-ui'));
const ALL = ['extension', 'extmodes', 'native', 'think', 'phone'];
const SCENARIOS = (process.env.SCENARIOS || ALL.join(',')).split(',').map((s) => s.trim()).filter(Boolean);
const LATENCY_BUDGET_MS = 1500;
const results = [];
const latency = [];
const players = new Set();
let scenario = '';

function check(name, ok, detail = '') {
  results.push({ scenario, name, ok: Boolean(ok), detail: String(detail) });
  console.log(`${ok ? 'PASS' : 'FAIL'} [${scenario}] ${name}${detail ? ` - ${detail}` : ''}`);
  return ok;
}

if (!process.env.VX_PRIVATE_PULSE || process.env.PULSE_SERVER !== process.env.VX_PRIVATE_PULSE) {
  console.error('run this through test/e2e/private-audio.sh, so no audio reaches the real devices');
  process.exit(2);
}
mkdirSync(SHOTS, { recursive: true });

// ---- daemon ----
const daemon = new TestDaemon({ bin, work, port: PORT });
const cfgPath = join(daemon.cfgDir, 'config.json');
const cfg = JSON.parse(readFileSync(cfgPath, 'utf8'));
Object.assign(cfg, { external_base_url: ORIGIN, host_name: 'Chris' });
writeFileSync(cfgPath, JSON.stringify(cfg, null, 2));
const api = async (path, init) => (await daemon.api(path, init)).json();

// ---- fixtures (synthetic voices only) ----
const audioDir = join(work, 'audio');
if (!existsSync(join(audioDir, 'tab.wav'))) execFileSync(join(here, 'make-meeting-audio.sh'), [audioDir], { stdio: 'inherit' });
const piper = process.env.PIPER || join(homedir(), '.local/bin/piper');
const voices = join(homedir(), '.local/share/piper-voices');
function tts(name, text, voice) {
  const out = join(audioDir, `${name}.wav`);
  if (existsSync(out)) return out;
  const raw = join(audioDir, `${name}.raw.wav`);
  execFileSync('bash', ['-c', 'echo "$1" | "$2" -m "$3" -f "$4" >/dev/null 2>&1', '_', text, piper, join(voices, `${voice}.onnx`), raw]);
  execFileSync('sox', [raw, '-r', '48000', '-c', '1', '-b', '16', out, 'norm', '-3', 'pad', '0.6', '1']);
  return out;
}
const PHONE_TEXT = 'Quick note from the train platform. The plumber comes on Wednesday at nine, and the library books are due back on the twelfth. Also, buy coffee filters. Then call the bank about the new debit card, because the old one expires in January. And remember that the dentist moved the cleaning to Thursday afternoon at four.';
const THINK_TEXT = 'Thinking out loud for a moment. The garden shed needs a new lock, and the tomato seedlings go outside after the last frost in April.';
const phoneWav = tts('phone-long', PHONE_TEXT, 'en_US-amy-medium');
const thinkWav = tts('think-short', THINK_TEXT, 'en_US-ryan-high');

/** Seconds of leading silence: the first 10 ms window above -30 dBFS (the mic fixture has a -38 dB noise floor). */
function onsetSec(file) {
  const pcm = execFileSync('sox', [file, '-t', 's16', '-r', '16000', '-c', '1', '-'], { maxBuffer: 256 << 20 });
  const win = 160;
  for (let i = 0; i + win * 2 <= pcm.length; i += win * 2) {
    let sum = 0;
    for (let j = 0; j < win; j++) sum += (pcm.readInt16LE(i + j * 2) / 32768) ** 2;
    if (Math.sqrt(sum / win) > 0.0316) return i / 2 / 16000;
  }
  return 0;
}
// Speech from the first moment of a recording: the meeting fixture without its 1.5 s lead.
const micNow = join(audioDir, 'mic-now.wav');
const tabNow = join(audioDir, 'tab-now.wav');
if (!existsSync(micNow)) {
  const cut = Math.max(0, onsetSec(join(audioDir, 'mic.wav')) - 0.05).toFixed(3);
  execFileSync('sox', [join(audioDir, 'mic.wav'), micNow, 'trim', cut]);
  execFileSync('sox', [join(audioDir, 'tab.wav'), tabNow, 'trim', cut]);
}
const ONSET = Object.fromEntries([['mic', join(audioDir, 'mic.wav')], ['micNow', micNow], ['phone', phoneWav], ['think', thinkWav]].map(([k, f]) => [k, onsetSec(f)]));

function play(device, file) {
  const p = spawn('paplay', [`--device=${device}`, file], { env: { PATH: process.env.PATH, HOME: process.env.HOME, PULSE_SERVER: process.env.VX_PRIVATE_PULSE }, stdio: 'ignore' });
  const startedAt = Date.now();
  players.add(p);
  const done = new Promise((r) => p.on('exit', r));
  p.on('exit', () => players.delete(p));
  return { startedAt, done, kill: () => p.kill('SIGKILL') };
}

// ---- meeting page for the extension's tab ----
const meetPage = `<!doctype html><title>Quarterly planning - Meet</title><h1>Meeting</h1><audio id="a" src="tab.wav" preload="auto"></audio>`;
const web = createServer((req, res) => {
  if (req.url.startsWith('/tab.wav')) {
    res.writeHead(200, { 'content-type': 'audio/wav' });
    return res.end(readFileSync(join(audioDir, 'tab.wav')));
  }
  res.writeHead(200, { 'content-type': 'text/html' });
  res.end(meetPage);
});
await new Promise((r) => web.listen(0, '127.0.0.1', r));
const MEET_URL = `http://127.0.0.1:${web.address().port}/meet`;

// ---- TLS proxy like `tailscale serve` (HTTPS on the tailnet name, X-Forwarded-For) ----
const tlsDir = join(work, 'tls');
mkdirSync(tlsDir, { recursive: true });
if (!existsSync(join(tlsDir, 'cert.pem'))) {
  execFileSync('openssl', ['req', '-x509', '-newkey', 'rsa:2048', '-nodes', '-days', '2', '-subj', `/CN=${HOST}`, '-addext', `subjectAltName=DNS:${HOST}`, '-keyout', join(tlsDir, 'key.pem'), '-out', join(tlsDir, 'cert.pem')], { stdio: 'ignore' });
}
const spki = execFileSync('bash', ['-c', 'openssl x509 -in "$1" -pubkey -noout | openssl pkey -pubin -outform der | openssl dgst -sha256 -binary | base64', '_', join(tlsDir, 'cert.pem')]).toString().trim();
const forwardHeaders = (h) => ({ ...h, 'x-forwarded-for': PHONE_IP, 'x-forwarded-proto': 'https', 'tailscale-user-login': 'phone@test' });
// The phone's network can be cut (every open connection through the proxy dropped, new ones refused).
let phoneOnline = true;
const tunnels = new Set();
function cutPhoneNetwork() {
  phoneOnline = false;
  for (const s of tunnels) s.destroy();
  tunnels.clear();
}
const proxy = https.createServer({ key: readFileSync(join(tlsDir, 'key.pem')), cert: readFileSync(join(tlsDir, 'cert.pem')) }, (req, res) => {
  if (!phoneOnline) return req.socket.destroy();
  const up = http.request({ host: '127.0.0.1', port: PORT, method: req.method, path: req.url, headers: forwardHeaders(req.headers) }, (r) => {
    res.writeHead(r.statusCode, r.headers);
    r.pipe(res);
  });
  up.on('error', () => res.destroy());
  req.pipe(up);
});
proxy.on('upgrade', (req, socket, head) => {
  if (!phoneOnline) return socket.destroy();
  tunnels.add(socket);
  socket.on('close', () => tunnels.delete(socket));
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

// ---- screens ----
const videos = join(work, 'videos');
const env = { ...process.env, ...daemon.dirs };
let dashBrowser, dashCtx, dash, phoneCtx, phone, ext;

/** Logs, in the page, when each live line first shows (Date.now()), for latency and dedupe checks. */
async function instrument(page) {
  await page.evaluate(() => {
    if (window.__live) return;
    window.__live = { first: {}, firstInterim: {}, interimSeen: {} };
    const look = () => {
      for (const card of document.querySelectorAll('#live-sessions .live-session')) {
        const id = card.dataset.session;
        const lines = card.querySelectorAll('.live-line');
        if (lines.length && !window.__live.first[id]) window.__live.first[id] = Date.now();
        if (card.querySelector('.live-line.interim')) {
          window.__live.firstInterim[id] ??= Date.now();
          window.__live.interimSeen[id] = (window.__live.interimSeen[id] || 0) + 1;
        }
      }
    };
    new MutationObserver(look).observe(document.body, { childList: true, subtree: true, characterData: true });
    // Diagnostics for the phone's own stream: when the first frame carrying the voice left the page.
    const send = WebSocket.prototype.send;
    WebSocket.prototype.send = function (data) {
      if (data instanceof ArrayBuffer && data.byteLength > 4 && !window.__live.voiceSent) {
        const v = new DataView(data);
        let sum = 0;
        const n = (data.byteLength - 4) / 2;
        for (let i = 0; i < n; i++) sum += (v.getInt16(4 + i * 2, true) / 32768) ** 2;
        if (Math.sqrt(sum / n) > 0.02) window.__live.voiceSent = { at: Date.now(), seq: v.getUint32(0, true) };
      }
      return send.call(this, data);
    };
  });
}

async function openDashboard(ctx) {
  const page = await ctx.newPage();
  const errors = [];
  page.on('pageerror', (e) => errors.push(e.message));
  await page.goto(`http://127.0.0.1:${PORT}/#token=${daemon.token}`);
  await page.waitForFunction(() => document.getElementById('status-badge').textContent !== 'Connecting…');
  await instrument(page);
  page.errors = errors;
  return page;
}

async function openPhone() {
  const { defaultBrowserType, ...galaxy } = devices['Galaxy A55'];
  const profile = mkdtempSync(join(work, 'phone-profile-'));
  phoneCtx = await chromium.launchPersistentContext(profile, {
    channel: 'chromium',
    headless: true,
    ...galaxy,
    userAgent: 'Mozilla/5.0 (Linux; Android 15; SM-A366B) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/133.0.0.0 Mobile Safari/537.36',
    env,
    recordVideo: { dir: join(videos, 'phone'), size: { width: 412, height: 915 } },
    args: [`--host-resolver-rules=MAP ${HOST} 127.0.0.1`, `--ignore-certificate-errors-spki-list=${spki}`, '--auto-accept-camera-and-microphone-capture'],
  });
  await phoneCtx.grantPermissions(['microphone'], { origin: ORIGIN });
  const page = phoneCtx.pages()[0] || (await phoneCtx.newPage());
  const errors = [];
  page.on('pageerror', (e) => errors.push(e.message));
  const bundle = await api('/api/pairing/qr', { method: 'POST' });
  await page.goto(bundle.web_url);
  await page.waitForFunction(() => document.getElementById('status-badge').textContent !== 'Connecting…');
  const health = await page.evaluate(() => vxApi('/api/health'));
  check('the phone app is a paired device over the tailscale-style HTTPS proxy', health.caller === 'device', health.caller);
  await instrument(page);
  page.errors = errors;
  return page;
}

function profileDir(name) {
  const dir = mkdtempSync(join(work, `profile-${name}-`));
  mkdirSync(join(dir, 'NativeMessagingHosts'), { recursive: true });
  execFileSync(bin, ['install-extension-host', '--dir', join(dir, 'NativeMessagingHosts')], { env: daemon.env, stdio: 'ignore' });
  return dir;
}

async function launchExtension() {
  const dist = join(extRoot, 'dist');
  const profile = profileDir('ext');
  const ctx = await chromium.launchPersistentContext(profile, {
    channel: 'chromium',
    headless: true,
    ignoreDefaultArgs: ['--mute-audio'],
    env,
    args: [`--disable-extensions-except=${dist}`, `--load-extension=${dist}`, `--allowlisted-extension-id=${EXT_ID}`, '--auto-accept-camera-and-microphone-capture', '--autoplay-policy=no-user-gesture-required'],
  });
  const sw = ctx.serviceWorkers().find((w) => w.url().includes(EXT_ID)) || (await ctx.waitForEvent('serviceworker', { timeout: 15000 }));
  const grant = await ctx.newPage();
  await grant.goto(`chrome-extension://${EXT_ID}/permission.html`);
  await grant.click('#allow');
  await waitFor(() => grant.evaluate(() => document.body.dataset.granted === 'true'), { what: 'microphone grant' });
  await grant.close();
  return { ctx, sw };
}
async function extPage() {
  const p = ext.ctx.pages().find((x) => x.url().startsWith(`chrome-extension://${EXT_ID}/popup.html`)) || (await ext.ctx.newPage());
  if (!p.url().startsWith(`chrome-extension://${EXT_ID}/`)) await p.goto(`chrome-extension://${EXT_ID}/popup.html`);
  return p;
}

// ---- reading the screens ----
const liveCards = (page) => page.evaluate(() => [...document.querySelectorAll('#live-sessions .live-session')].map((c) => ({
  id: c.dataset.session,
  state: c.dataset.state,
  head: c.querySelector('.live-head')?.textContent || '',
  lines: [...c.querySelectorAll('.live-line')].map((l) => ({ interim: l.dataset.interim === '1', who: l.querySelector('.who')?.textContent.replace(/:\s*$/, ''), text: l.textContent })),
})));
const cardOf = async (page, id) => (await liveCards(page)).find((c) => c.id === id);
const stampName = (s) => `${new Date().toISOString().replace(/[:.]/g, '-')}`;

/** Screenshot `page` once an interim (still being spoken) line of session `id` is on it. */
async function shotMidSentence(page, id, name, timeoutMs = 60000) {
  const end = Date.now() + timeoutMs;
  while (Date.now() < end) {
    const card = await cardOf(page, id);
    if (card?.lines.some((l) => l.interim) && card.lines.length >= 2) {
      const file = join(SHOTS, `${name}-interim-${stampName()}.png`);
      await page.locator(`[data-session="${id}"]`).scrollIntoViewIfNeeded().catch(() => {});
      await page.screenshot({ path: file, fullPage: false });
      const shown = card.lines.find((l) => l.interim);
      return { file, interim: shown?.text };
    }
    await sleep(120);
  }
  return null;
}
async function shotFinal(page, id, name) {
  await page.locator(`[data-session="${id}"]`).scrollIntoViewIfNeeded().catch(() => {});
  const file = join(SHOTS, `${name}-final-${stampName()}.png`);
  await page.screenshot({ path: file, fullPage: false });
  return file;
}

/** Wait for a live session from `client` to show up on `page`; returns its id. */
async function sessionOn(page, client, timeout = 20000) {
  return waitFor(async () => (await liveCards(page)).find((c) => c.state === 'live' && c.head.includes(client))?.id, { timeout, what: `a live "${client}" session on screen` });
}

function measure(page, id, t0, ui, what) {
  return waitFor(() => page.evaluate((sid) => window.__live.first[sid] && { first: window.__live.first[sid], interim: window.__live.firstInterim[sid] }, id), { timeout: 30000, what: 'first word on screen' })
    .then(({ first, interim }) => {
      const ms = first - t0;
      const row = { scenario, ui, what, first_word_ms: ms, first_interim_ms: interim ? interim - t0 : null };
      latency.push(row);
      check(`${ui}: first word on screen ${ms} ms after the voice starts (budget ${LATENCY_BUDGET_MS} ms)`, ms > 0 && ms <= LATENCY_BUDGET_MS, JSON.stringify(row));
      return row;
    });
}

const daemonFinals = async (id) => (await api(`/api/live/sessions/${id}`).catch(() => null))?.finals;
const finalText = (card) => card.lines.filter((l) => !l.interim).map((l) => l.text.replace(/^\d\d:\d\d(?::\d\d)?/, '').trim());
const words = (s) => s.toLowerCase().replace(/[^a-z0-9' ]+/g, ' ').split(/\s+/).filter(Boolean);
const wordsOf = (card) => words(card.lines.filter((l) => !l.interim).map((l) => l.text.replace(/^\d\d:\d\d(?::\d\d)?\s*[^:]+:\s*/, '')).join(' '));

function checkLabels(card, expected, ui) {
  const who = [...new Set(card.lines.map((l) => l.who))];
  check(`${ui}: speakers are named (${who.join(', ')}); never "Channel" or "Me"`, who.length > 0 && who.every((w) => expected.test(w) && !/channel|^me$/i.test(w)), who.join(', '));
  return who;
}

function checkNoRepeats(card, ui) {
  const texts = finalText(card).map((t) => t.replace(/^[^:]+:\s*/, ''));
  const sentences = texts.join(' ').split(/(?<=[.?!])\s+/).map((s) => s.trim().toLowerCase()).filter((s) => s.split(' ').length >= 4);
  const dup = sentences.filter((s, i) => sentences.indexOf(s) !== i);
  check(`${ui}: no sentence shown twice`, dup.length === 0, dup.join(' | ') || `${sentences.length} sentences`);
}

// ---- scenarios ----
const run = {
  async extension() {
    ext = await launchExtension();
    const meet = await ext.ctx.newPage();
    await meet.goto(MEET_URL);
    const target = await ext.sw.evaluate(async (url) => {
      const [tab] = await chrome.tabs.query({ url: 'http://127.0.0.1/*' });
      const streamId = await chrome.tabCapture.getMediaStreamId({ targetTabId: tab.id });
      return { streamId, tab: { id: tab.id, title: tab.title, url: tab.url } };
    }, MEET_URL);
    const pop = await extPage();
    const reply = await pop.evaluate((t) => chrome.runtime.sendMessage({ type: 'start', mode: 'meeting', ...t }), target);
    if (!reply?.ok) throw new Error(`extension start failed: ${reply?.error}`);
    const sid = reply.session.id;
    await meet.evaluate(() => document.getElementById('a').play());
    const mic = play('vxmic', join(audioDir, 'mic.wav'));
    const t0 = mic.startedAt + ONSET.mic * 1000;
    console.log(`INFO [extension] voice starts at ${new Date(t0).toISOString()}`);
    const onDash = await sessionOn(dash, 'Chrome extension');
    const onPhone = await sessionOn(phone, 'Chrome extension');
    check('the dashboard and the phone show the extension recording as live', onDash === sid && onPhone === sid, sid);
    const [ld, lp] = await Promise.all([measure(dash, sid, t0, 'dashboard', 'extension tab+mic'), measure(phone, sid, t0, 'phone', 'extension tab+mic')]);
    const [sd, sp] = await Promise.all([shotMidSentence(dash, sid, 'extension-dashboard'), shotMidSentence(phone, sid, 'extension-phone')]);
    check('dashboard screenshot mid-sentence (interim words showing)', !!sd, sd ? `${sd.file} interim: "${sd.interim}"` : 'no interim seen');
    check('phone screenshot mid-sentence (interim words showing)', !!sp, sp ? `${sp.file} interim: "${sp.interim}"` : 'no interim seen');

    await sleep(14000);
    // A second dashboard opened mid-meeting: what was said so far at once, then new words.
    const before = await cardOf(dash, sid);
    const late = await openDashboard(dashCtx);
    const caught = await waitFor(async () => (await cardOf(late, sid))?.lines.length ? cardOf(late, sid) : null, { timeout: 5000, what: 'catch-up on the late dashboard' });
    const caughtFinals = caught.lines.filter((l) => !l.interim).length;
    check('a dashboard opened mid-recording shows what was said so far at once', caughtFinals >= Math.max(1, before.lines.filter((l) => !l.interim).length - 1), `${caughtFinals} final paragraphs at once (first dashboard had ${before.lines.filter((l) => !l.interim).length})`);
    const caughtWords = wordsOf(caught).length;
    await waitFor(async () => wordsOf(await cardOf(late, sid)).length > caughtWords + 5, { timeout: 30000, what: 'new words on the late dashboard' });
    check('...and then keeps streaming new words', true);
    await shotMidSentence(late, sid, 'extension-dashboard-opened-late', 20000);

    // Drop the first dashboard's socket mid-meeting: it reconnects and nothing is doubled.
    await dash.evaluate(() => VxLive.drop());
    await dash.waitForFunction(() => /Reconnecting/.test(document.getElementById('live-status').textContent), null, { timeout: 5000 }).catch(() => {});
    await dash.waitForFunction(() => document.getElementById('live-status').textContent === '', null, { timeout: 15000 });
    check('the dashboard reconnects after its connection drops', true);

    await mic.done;
    await sleep(1500);
    const stop = await pop.evaluate(() => chrome.runtime.sendMessage({ type: 'stop' }));
    check('Stop in the extension', stop?.ok !== false, JSON.stringify(stop).slice(0, 120));
    for (const [page, ui] of [[dash, 'dashboard'], [phone, 'phone'], [late, 'late dashboard']]) {
      await page.waitForSelector(`[data-session="${sid}"][data-state="ended"]`, { timeout: 90000 });
      const card = await cardOf(page, sid);
      check(`${ui}: after Stop the live text is final (no interim words left)`, card.lines.length > 3 && card.lines.every((l) => !l.interim), `${card.lines.length} paragraphs`);
      checkLabels(card, /^(Chris|Remote \d+|Remote)$/, ui);
      checkNoRepeats(card, ui);
      const finals = await daemonFinals(sid);
      if (finals) {
        const want = words([...finals].sort((a, b) => a.start - b.start).map((p) => p.text).join(' '));
        const got = wordsOf(card);
        check(`${ui}: the screen's final words are exactly the daemon's live transcript`, want.join(' ') === got.join(' '), `${got.length} words on screen, ${want.length} in the daemon`);
      }
    }
    const dCard = await cardOf(dash, sid);
    check('the microphone voice is "Chris" and the tab voices "Remote n"', dCard.lines.some((l) => l.who === 'Chris') && dCard.lines.some((l) => /^Remote/.test(l.who)), [...new Set(dCard.lines.map((l) => l.who))].join(', '));
    check('dashboard final screenshot', true, await shotFinal(dash, sid, 'extension-dashboard'));
    check('phone final screenshot', true, await shotFinal(phone, sid, 'extension-phone'));
    await late.close();
    await ext.ctx.close();

    // The saved meeting's page (desktop and phone): names, never "Channel 0".
    const m = await waitFor(async () => {
      const x = await api(`/api/meetings/${sid}`);
      return x.transcript_json && ['summarizing', 'completed', 'publishing', 'failed'].includes(x.status) ? x : null;
    }, { timeout: 180000, every: 1500, what: 'the meeting transcribed' });
    for (const [page, ui] of [[dash, 'dashboard'], [phone, 'phone']]) {
      await page.evaluate((id) => (location.hash = `#meeting=${id}`), m.id);
      await page.waitForFunction(() => document.querySelectorAll('#meeting-transcript li strong').length > 0, null, { timeout: 15000 });
      const who = await page.evaluate(() => [...new Set([...document.querySelectorAll('#meeting-transcript li strong')].map((s) => s.textContent.replace(/:\s*$/, '')))]);
      check(`${ui} meeting page names the speakers (${who.join(', ')})`, who.includes('Chris') && who.every((w) => !/channel/i.test(w)), who.join(', '));
      await page.screenshot({ path: join(SHOTS, `extension-${ui}-meeting-page-${stampName()}.png`), fullPage: false });
      await page.evaluate(() => (location.hash = ''));
    }
    return { ld, lp };
  },

  async extmodes() {
    ext = await launchExtension();
    const pop = await extPage();
    for (const [mode, label, file] of [['dictation', /^Speaker \d+$/, phoneWav], ['think', /^Chris$/, thinkWav]]) {
      const reply = await pop.evaluate((m) => chrome.runtime.sendMessage({ type: 'start', mode: m, tab: { title: m === 'think' ? 'Think out loud' : 'Dictation', url: null } }), mode);
      if (!reply?.ok) throw new Error(`extension ${mode} start failed: ${reply?.error}`);
      const sid = reply.session.id;
      const mic = play('vxmic', file);
      const t0 = mic.startedAt + (file === phoneWav ? ONSET.phone : ONSET.think) * 1000;
      const onDash = await sessionOn(dash, 'Chrome extension');
      const onPhone = await sessionOn(phone, 'Chrome extension');
      check(`extension ${mode}: live on the dashboard and the phone`, onDash === sid && onPhone === sid, sid);
      await Promise.all([measure(dash, sid, t0, 'dashboard', `extension ${mode}`), measure(phone, sid, t0, 'phone', `extension ${mode}`)]);
      await shotMidSentence(dash, sid, `ext-${mode}-dashboard`, 20000);
      await Promise.race([mic.done, sleep(mode === 'dictation' ? 14000 : 30000)]);
      mic.kill();
      await sleep(1000);
      await pop.evaluate(() => chrome.runtime.sendMessage({ type: 'stop' }));
      for (const [page, ui] of [[dash, 'dashboard'], [phone, 'phone']]) {
        await page.waitForSelector(`[data-session="${sid}"][data-state="ended"]`, { timeout: 60000 });
        const card = await cardOf(page, sid);
        check(`${ui}: extension ${mode} words are final after Stop`, card.lines.length > 0 && card.lines.every((l) => !l.interim), card.lines.map((l) => l.text).join(' | ').slice(0, 140));
        checkLabels(card, label, `${ui} (extension ${mode})`);
      }
      await shotFinal(phone, sid, `ext-${mode}-phone`);
    }
    await ext.ctx.close();
  },

  async native() {
    const count = (await api('/api/meetings')).length;
    await dash.click('#btn-record');
    // Speech from the first moment: Deepgram connects while the first words are spoken.
    const mic = play('vxmic', micNow);
    const tab = play('vxtest', tabNow);
    const t0 = mic.startedAt + ONSET.micNow * 1000;
    const sid = await sessionOn(dash, 'This computer');
    const onPhone = await sessionOn(phone, 'This computer');
    check('the dashboard and the phone show the desktop recording as live', onPhone === sid, sid);
    await Promise.all([measure(dash, sid, t0, 'dashboard', 'native recorder, speech at Record'), measure(phone, sid, t0, 'phone', 'native recorder, speech at Record')]);
    const [sd, sp] = await Promise.all([shotMidSentence(dash, sid, 'native-dashboard'), shotMidSentence(phone, sid, 'native-phone')]);
    check('dashboard screenshot mid-sentence', !!sd, sd?.file);
    check('phone screenshot mid-sentence', !!sp, sp?.file);
    await Promise.race([mic.done, sleep(40000)]);
    mic.kill();
    tab.kill();
    await sleep(1000);
    await dash.click('#btn-stop');
    for (const [page, ui] of [[dash, 'dashboard'], [phone, 'phone']]) {
      await page.waitForSelector(`[data-session="${sid}"][data-state="ended"]`, { timeout: 60000 });
      const card = await cardOf(page, sid);
      check(`${ui}: final after Stop`, card.lines.length >= 3 && card.lines.every((l) => !l.interim), `${card.lines.length} paragraphs`);
      checkLabels(card, /^(Chris|Remote \d+|Remote)$/, ui);
      checkNoRepeats(card, ui);
    }
    const dCard = await cardOf(dash, sid);
    check('microphone "Chris", speakers "Remote n"', dCard.lines.some((l) => l.who === 'Chris') && dCard.lines.some((l) => /^Remote/.test(l.who)), [...new Set(dCard.lines.map((l) => l.who))].join(', '));
    await shotFinal(dash, sid, 'native-dashboard');
    await shotFinal(phone, sid, 'native-phone');
    const list = await api('/api/meetings');
    const desktop = list.filter((m) => m.source === 'desktop');
    check('the recording is saved as before: one new meeting, the live words made none of their own', list.length === count + 1 && desktop.length >= 1, `${count} -> ${list.length}`);
    const m = await waitFor(async () => {
      const x = await api(`/api/meetings/${desktop[0].id}`);
      return x.audio_path ? x : null;
    }, { timeout: 30000, what: 'the desktop recording saved' });
    const ch = execFileSync('soxi', ['-c', m.audio_path]).toString().trim();
    check('its FLAC is the recorder\'s own (2 channels)', ch === '2', m.audio_path);
  },

  async think() {
    await dash.click('#btn-think');
    const mic = play('vxmic', thinkWav);
    const t0 = mic.startedAt + ONSET.think * 1000;
    const sid = await sessionOn(dash, 'This computer');
    await measure(dash, sid, t0, 'dashboard', 'native Think out loud');
    await sessionOn(phone, 'This computer');
    await shotMidSentence(dash, sid, 'think-dashboard', 20000);
    await mic.done;
    await sleep(800);
    await dash.click('#btn-stop');
    await dash.waitForSelector(`[data-session="${sid}"][data-state="ended"]`, { timeout: 60000 });
    const card = await cardOf(dash, sid);
    check('every Think out loud line is "Chris"', card.lines.length > 0 && card.lines.every((l) => l.who === 'Chris'), [...new Set(card.lines.map((l) => l.who))].join(', '));
    check('Think out loud words are live and final', /tomato|seedlings|shed/i.test(card.lines.map((l) => l.text).join(' ')), card.lines.map((l) => l.text).join(' | ').slice(0, 160));
    await shotFinal(dash, sid, 'think-dashboard');
  },

  async phone() {
    const count = (await api('/api/meetings')).length;
    await phone.tap('#btn-here-record');
    await phone.waitForSelector('#here-live:not([hidden])', { timeout: 15000 });
    await phone.waitForFunction(() => /Live words on/.test(document.getElementById('here-live').textContent), null, { timeout: 15000 });
    check('the phone says live words are on while it records', true, await phone.textContent('#here-live'));
    const mic = play('vxmic', phoneWav);
    const t0 = mic.startedAt + ONSET.phone * 1000;
    const name = await phone.evaluate(async () => (await vxApi('/api/health')).device_name || '');
    const sid = await waitFor(async () => (await liveCards(phone)).find((c) => c.state === 'live')?.id, { timeout: 20000, what: 'the phone\'s own live session' });
    const onDash = await waitFor(async () => (await liveCards(dash)).find((c) => c.id === sid && c.state === 'live')?.id, { timeout: 20000, what: 'the phone\'s session on the dashboard' });
    check('the phone and the dashboard show the phone\'s recording as live', onDash === sid, `${sid} ${name}`);
    await Promise.all([measure(phone, sid, t0, 'phone', 'phone microphone (own words)'), measure(dash, sid, t0, 'dashboard', 'phone microphone')]);
    const voice = await phone.evaluate(() => window.__live.voiceSent);
    console.log(`INFO [phone] the first frame with the voice left the phone ${voice ? voice.at - t0 : '?'} ms after the voice started (frame ${voice?.seq})`);
    const [sp, sd] = await Promise.all([shotMidSentence(phone, sid, 'phone-own-phone', 20000), shotMidSentence(dash, sid, 'phone-own-dashboard', 20000)]);
    check('phone screenshot mid-sentence (its own words)', !!sp, sp?.file);
    check('dashboard screenshot mid-sentence (the phone\'s words)', !!sd, sd?.file);
    // The phone loses the network for 4 s mid-sentence, then it is back.
    await sleep(Math.max(0, mic.startedAt + 6000 - Date.now()));
    cutPhoneNetwork();
    const cutAt = Date.now();
    await phone.waitForFunction(() => /paused/i.test(document.getElementById('here-live').textContent), null, { timeout: 5000 }).catch(() => {});
    check('the phone says live words are paused while the network is down (the recording goes on)', /paused/i.test(await phone.textContent('#here-live')), await phone.textContent('#here-live'));
    await sleep(4000);
    phoneOnline = true;
    await phone.waitForFunction(() => /Live words on/.test(document.getElementById('here-live').textContent), null, { timeout: 20000 });
    check('back online, the phone streams live words again', true, `after ${Date.now() - cutAt} ms`);
    await mic.done;
    await sleep(1200);
    await phone.tap('#btn-here-stop');
    for (const [page, ui] of [[phone, 'phone'], [dash, 'dashboard']]) {
      await page.waitForSelector(`[data-session="${sid}"][data-state="ended"]`, { timeout: 60000 });
      const card = await cardOf(page, sid);
      check(`${ui}: the phone's words are final after Stop`, /plumber|library|coffee/i.test(card.lines.map((l) => l.text).join(' ')) && card.lines.every((l) => !l.interim), card.lines.map((l) => l.text).join(' | ').slice(0, 160));
      checkLabels(card, /^Speaker \d+$/, ui);
      checkNoRepeats(card, ui);
      check(`${ui}: words spoken during and after the network cut are there`, /bank|debit|january/i.test(card.lines.map((l) => l.text).join(' ')) && /dentist|thursday/i.test(card.lines.map((l) => l.text).join(' ')), card.lines.map((l) => l.text).join(' | ').slice(-160));
      const others = (await liveCards(page)).filter((c) => c.id !== sid && /Phone/.test(c.head));
      check(`${ui}: the cut did not split the phone's words into a second session`, others.length === 0, others.map((c) => c.id).join(', '));
    }
    const finals = await daemonFinals(sid);
    if (finals) {
      const want = words([...finals].sort((a, b) => a.start - b.start).map((p) => p.text).join(' '));
      check('the screens\' final words are exactly the daemon\'s after the reconnect', want.join(' ') === wordsOf(await cardOf(dash, sid)).join(' ') && want.join(' ') === wordsOf(await cardOf(phone, sid)).join(' '), `${want.length} words`);
    }
    await shotFinal(phone, sid, 'phone-own-phone');
    await shotFinal(dash, sid, 'phone-own-dashboard');
    const rec = await waitFor(async () => (await phone.evaluate(() => VxStore.listRecs())).find((r) => r.state === 'done'), { timeout: 60000, what: 'the phone recording uploaded' });
    const list = await api('/api/meetings');
    check('the phone recording is uploaded as before: one new meeting', list.length === count + 1 && list.some((m) => m.id === rec.meetingId), `${count} -> ${list.length}`);
  },
};

async function main() {
  await daemon.start();
  dashBrowser = await chromium.launch({ channel: 'chromium', headless: true, env });
  dashCtx = await dashBrowser.newContext({ viewport: { width: 1280, height: 900 }, recordVideo: { dir: join(videos, 'dashboard'), size: { width: 1280, height: 900 } } });
  dash = await openDashboard(dashCtx);
  phone = await openPhone();
  for (const name of SCENARIOS) {
    scenario = name;
    console.log(`\n=== ${name} ===`);
    try {
      await run[name]();
    } catch (err) {
      check('scenario ran', false, err.stack || String(err));
    }
    for (const p of players) p.kill('SIGKILL');
    await sleep(1500);
  }
  scenario = 'all';
  // Finished sessions give their staged audio back: no deleted audio.pcm is still held open.
  const fdDir = `/proc/${daemon.proc.pid}/fd`;
  const held = readdirSync(fdDir).flatMap((fd) => {
    try {
      const target = readlinkSync(join(fdDir, fd));
      return /audio\.pcm \(deleted\)$/.test(target) ? [statSync(join(fdDir, fd)).size] : [];
    } catch { return []; }
  });
  const kept = held.reduce((a, b) => a + b, 0);
  check('no deleted live audio is kept on disk by an open handle', kept === 0, `${held.length} deleted audio.pcm handle(s), ${kept} bytes`);
  check('no errors on the dashboard page', dash.errors.length === 0, dash.errors.join(' | '));
  check('no errors on the phone page', phone.errors.length === 0, phone.errors.join(' | '));
}

main()
  .catch((err) => check('run', false, err.stack || String(err)))
  .finally(async () => {
    for (const p of players) p.kill('SIGKILL');
    await dashCtx?.close().catch(() => {});
    await dashBrowser?.close().catch(() => {});
    await phoneCtx?.close().catch(() => {});
    await ext?.ctx.close().catch(() => {});
    await daemon.stop();
    proxy.close();
    web.close();
    writeFileSync(join(work, 'latency.json'), JSON.stringify(latency, null, 2));
    console.log('\nLatency (voice start -> first word drawn):');
    for (const r of latency) console.log(`  ${r.scenario.padEnd(9)} ${r.ui.padEnd(10)} ${String(r.first_word_ms).padStart(5)} ms first word, ${r.first_interim_ms ?? '-'} ms first interim  (${r.what})`);
    const failed = results.filter((c) => !c.ok);
    console.log(`\n${results.length - failed.length}/${results.length} checks passed; screenshots: ${SHOTS}; videos and logs: ${work}`);
    process.exit(failed.length ? 1 : 0);
  });
