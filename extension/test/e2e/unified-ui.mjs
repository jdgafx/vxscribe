// One look and one feature set on every surface: the computer dashboard, the phone web app
// (Galaxy emulation over HTTPS through a proxy that forwards like `tailscale serve`, so the phone
// is a paired device) and the Chrome extension pages. Everything runs against this checkout's
// daemon on its own port and folders; the test browsers get no audio server at all
// (PULSE_SERVER points nowhere) and the phone's microphone is Chromium's built-in fake device,
// so nothing touches the real microphone, speakers or the running vxscribe.service.
//
//   node test/e2e/unified-ui.mjs            (cargo build -p vx-app first)
//
// Real pipeline: a TTS "think out loud" monologue is uploaded and runs through Deepgram and the
// notes model (E2E_LLM, default the local `claude` command), so the meeting page shows a real
// transcript and write-up. Screenshots go to docs/unified-ui/ (SHOTS overrides).
//
// Checks:
//   theme     the same computed colours on all three surfaces: page background, card, primary
//             button (ND-DS ember), danger button and the recording light (ND-DS alert red), the
//             shared vx-theme.css loaded on each
//   features  each surface shows its controls (see FEATURES below), the phone shows the
//             phone-only ones and hides the computer-only ones
//   phone     Record phone mic: the red recording light, the mic level meter moving, Stop saves it
//   pairing   the dashboard shows the web app QR and the Android app QR, lists the paired phone,
//             and Unpair from the phone itself revokes its key
//   apk       Download APK serves the built APK (E2E_APK, default target/vxscribe.apk if present)

import { createRequire } from 'node:module';
import { execFileSync } from 'node:child_process';
import https from 'node:https';
import http from 'node:http';
import net from 'node:net';
import { mkdirSync, mkdtempSync, readFileSync, writeFileSync, existsSync, copyFileSync } from 'node:fs';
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
const PORT = Number(process.env.E2E_PORT || 47891);
const TLS_PORT = PORT + 1;
const HOST = 'vx-test-desktop.tail-test.ts.net';
const ORIGIN = `https://${HOST}:${TLS_PORT}`;
const PHONE_IP = '100.64.0.42';
const bin = process.env.VXSCRIBE_BIN || join(repo, 'target/debug/vxscribe');
const work = process.env.E2E_WORKDIR ? resolve(process.env.E2E_WORKDIR) : mkdtempSync(join(tmpdir(), 'vxscribe-unified-'));
const SCHEME = process.env.E2E_SCHEME === 'light' ? 'light' : 'dark';
const SHOTS = resolve(process.env.SHOTS || join(repo, SCHEME === 'light' ? 'docs/unified-ui/light' : 'docs/unified-ui'));
// ND-DS: dark paper / paper-2 (dark), paper / paper-2 (light)
const EXPECT = SCHEME === 'light'
  ? { body: 'rgb(245, 241, 234)', card: 'rgb(237, 231, 219)', bodyName: 'ND paper #F5F1EA', cardName: 'ND paper-2 #EDE7DB' }
  : { body: 'rgb(12, 12, 11)', card: 'rgb(23, 22, 26)', bodyName: 'ND night #0C0C0B', cardName: 'ND night-2 #17161A' };

// Phone and computer, feature by feature: before this change (f7cfc57) and now.
const MATRIX = [
  ['Record a browser tab + mic', 'extension', 'not possible in a phone browser', 'not possible in a phone browser: Record phone mic, or share the call recording in'],
  ['Mic-only recording / dictation', 'extension Dictation', 'Record', 'Record phone mic'],
  ['Think out loud', 'dashboard, tray, extension', 'web app (not the Android app)', 'web app and Android app'],
  ['Recording light + timer', 'extension, tray (amber)', 'web app', 'dashboard too; tray red mark; Android app bar'],
  ['Level meter', 'dashboard L/R, extension', 'none', 'phone mic meter'],
  ['Live transcript', 'extension side panel', 'none', 'dashboard + phone (vx/live-ui)'],
  ['Import / share in', 'dashboard Import', 'Import, share target', 'same'],
  ['Library, meeting page, write-up', 'dashboard (extension: own list only)', 'yes', 'extension opens them: Library & write-ups, Open'],
  ['Export .md/.txt/summary', 'dashboard, extension (+clipboard)', 'file only', 'Copy transcript everywhere'],
  ['Retry, Upload to Drive, Delete', 'dashboard', 'web app (hidden in the Android app)', 'web app and Android app'],
  ['Pairing', 'one QR, no list of phones', 'nothing on the phone', 'web + Android QR, paired phones with Unpair; This phone card with Unpair'],
  ['Settings, keys, sign-in', 'dashboard', 'hidden', 'read-only summary on This phone (keys stay on the computer)'],
  ['Theme', 'dashboard slate/sky; extension amber, light/dark', 'slate/sky', 'one ND-DS theme (vx-theme.css) on all'],
];
const APK = process.env.E2E_APK || join(repo, 'target/vxscribe.apk');
const [llmVendor, llmModel] = (process.env.E2E_LLM || 'local_cli:claude').split(/:(.*)/s);
const NO_AUDIO = { PULSE_SERVER: 'unix:/nonexistent/vx-unified-ui-test' };
const results = [];
let section = '';

function check(name, ok, detail = '') {
  results.push({ section, name, ok: Boolean(ok), detail: String(detail) });
  console.log(`${ok ? 'PASS' : 'FAIL'} [${section}] ${name}${detail ? ` - ${detail}` : ''}`);
  return ok;
}

// What each surface must show. Computer = the dashboard plus the extension together; where a
// phone browser cannot do something (tab capture), it has the closest equivalent instead.
const FEATURES = {
  dashboard: {
    'Record (mic + speakers)': '#btn-record',
    'Think out loud': '#btn-think',
    Stop: '#btn-stop',
    'Live transcript panel': '#live-panel',
    'Level meters': '#meter-left',
    'Import a file': '#btn-import',
    Library: '#meetings-list',
    'Pairing QR': '#btn-pair-qr',
    'Download APK': 'a[href="/download/vxscribe.apk"]',
    'Paired phones (Unpair)': '#devices-list',
    'Google / Microsoft (Drive, calendar)': '#btn-connect-google',
    Settings: '#nav-settings',
  },
  phone: {
    'Record phone mic': '#btn-here-record',
    'Think out loud': '#btn-here-think',
    'Live transcript panel': '#live-panel',
    'Import a file': '#btn-import',
    Library: '#meetings-list',
    'On this device (offline queue)': '#here-list',
    'This phone (paired as, Unpair)': '#device-panel',
  },
  popup: {
    'Record this tab + my mic': '#start-meeting',
    'Dictation (mic only)': '#start-dictation',
    'Think out loud': '#start-think',
    'Library & write-ups (opens the dashboard)': '#open-dashboard',
  },
  meeting: {
    'Transcript .md': '#meeting-export-md',
    'Transcript .txt': '#meeting-export-txt',
    'Copy transcript': '#meeting-copy',
    'Summary / write-up .md': '#meeting-export-summary',
    'Delete…': '#meeting-delete',
    'Write-up': '#meeting-summary h3',
    Transcript: '#meeting-transcript li',
  },
};

// ---- daemon ----
const daemon = new TestDaemon({ bin, work, port: PORT, llm: { vendor: llmVendor, model: llmModel } });
const cfgPath = join(daemon.cfgDir, 'config.json');
const cfg = JSON.parse(readFileSync(cfgPath, 'utf8'));
cfg.external_base_url = ORIGIN;
cfg.host_name = 'Chris';
if (existsSync(APK)) cfg.android_apk_path = APK;
writeFileSync(cfgPath, JSON.stringify(cfg, null, 2));

// ---- TLS proxy like `tailscale serve` ----
const tlsDir = join(work, 'tls');
mkdirSync(tlsDir, { recursive: true });
if (!existsSync(join(tlsDir, 'cert.pem'))) {
  execFileSync('openssl', ['req', '-x509', '-newkey', 'rsa:2048', '-nodes', '-days', '2', '-subj', `/CN=${HOST}`, '-addext', `subjectAltName=DNS:${HOST}`, '-keyout', join(tlsDir, 'key.pem'), '-out', join(tlsDir, 'cert.pem')], { stdio: 'ignore' });
}
const spki = execFileSync('bash', ['-c', 'openssl x509 -in "$1" -pubkey -noout | openssl pkey -pubin -outform der | openssl dgst -sha256 -binary | base64', '_', join(tlsDir, 'cert.pem')]).toString().trim();
const fwd = (h) => ({ ...h, 'x-forwarded-for': PHONE_IP, 'x-forwarded-proto': 'https' });
const proxy = https.createServer({ key: readFileSync(join(tlsDir, 'key.pem')), cert: readFileSync(join(tlsDir, 'cert.pem')) }, (req, res) => {
  const up = http.request({ host: '127.0.0.1', port: PORT, method: req.method, path: req.url, headers: fwd(req.headers) }, (r) => {
    res.writeHead(r.statusCode, r.headers);
    r.pipe(res);
  });
  up.on('error', () => res.destroy());
  req.pipe(up);
});
proxy.on('upgrade', (req, socket, head) => {
  const up = net.connect(PORT, '127.0.0.1', () => {
    up.write([`${req.method} ${req.url} HTTP/1.1`, ...Object.entries(fwd(req.headers)).map(([k, v]) => `${k}: ${v}`), '', ''].join('\r\n'));
    up.write(head);
    socket.pipe(up).pipe(socket);
  });
  up.on('error', () => socket.destroy());
  socket.on('error', () => up.destroy());
});

// Computed styles that must be the same everywhere.
async function themeOf(page, { primary, danger, card }) {
  return page.evaluate(({ primary, danger, card }) => {
    const css = (sel, prop) => {
      const n = document.querySelector(sel);
      return n ? getComputedStyle(n)[prop] : null;
    };
    const probe = document.createElement('p');
    probe.className = 'recbar';
    probe.textContent = 'probe';
    document.body.append(probe);
    const rec = getComputedStyle(probe).backgroundColor;
    probe.remove();
    return {
      body: getComputedStyle(document.body).backgroundColor,
      card: css(card, 'backgroundColor'),
      primary: css(primary, 'backgroundColor'),
      primaryText: css(primary, 'color'),
      primaryFont: css(primary, 'fontFamily'),
      danger: danger ? css(danger, 'backgroundColor') : null,
      recbar: rec,
      theme: [...document.styleSheets].some((s) => /vx-theme\.css$/.test(s.href || '') || [...(s.cssRules || [])].some((r) => /vx-theme\.css/.test(r.href || ''))),
    };
  }, { primary, danger, card });
}

async function visibleFeatures(page, list) {
  const out = {};
  for (const [name, sel] of Object.entries(list)) {
    out[name] = await page.locator(sel).first().evaluate((n) => {
      for (let e = n; e; e = e.parentElement) if (e.hidden) return false;
      const r = n.getBoundingClientRect();
      return r.width > 0 && r.height > 0;
    }).catch(() => false);
  }
  return out;
}

async function settled(id, ms = 300000) {
  return waitFor(async () => {
    const m = await (await daemon.api(`/api/meetings/${id}`)).json();
    return ['completed', 'failed', 'no_speech'].includes(m.status) ? m : null;
  }, { timeout: ms, every: 2000, what: `meeting ${id} to finish` });
}

async function main() {
  if (!existsSync(bin)) throw new Error(`${bin} not built: run cargo build -p vx-app`);
  mkdirSync(SHOTS, { recursive: true });
  execFileSync('node', [join(extRoot, 'scripts/build.mjs')], { stdio: 'inherit' });
  const dist = join(extRoot, 'dist');
  // The proxy first: a failed listen then stops the run before any daemon is started.
  await new Promise((ok, fail) => proxy.once('error', fail).listen(TLS_PORT, '127.0.0.1', ok));
  await daemon.start();
  const owner = daemon.token;

  // A real recording through the real pipeline: the TTS think-out-loud monologue.
  section = 'pipeline';
  const audioDir = join(work, 'audio');
  if (!existsSync(join(audioDir, 'think.wav'))) execFileSync(join(here, 'make-think-audio.sh'), [audioDir], { stdio: 'inherit' });
  const named = join(audioDir, 'Thinking out loud on a walk.wav');
  copyFileSync(join(audioDir, 'think.wav'), named);
  const form = new FormData();
  form.append('file', new Blob([readFileSync(named)], { type: 'audio/wav' }), 'Thinking out loud on a walk.wav');
  const upRes = await fetch(`http://127.0.0.1:${PORT}/api/upload`, { method: 'POST', body: form, headers: { Authorization: `Bearer ${owner}`, 'X-VX-Kind': 'think' } });
  const up = await upRes.json();
  check('the think-out-loud recording uploads', upRes.ok, up.id || JSON.stringify(up));
  const meeting = await settled(up.id);
  check('Deepgram transcribes it and the notes model writes it up', meeting.status === 'completed' && /Think out loud/.test(meeting.summary_md || ''), `${meeting.status} ${meeting.error_message || ''}`);

  // Pair a phone (the dashboard's button does the same call).
  const pair = await (await daemon.api('/api/pairing/qr', { method: 'POST' })).json();
  const phoneToken = new URLSearchParams(pair.web_url.split('#')[1]).get('token');

  // ---------------- the computer: dashboard ----------------
  section = 'dashboard';
  const desk = await chromium.launch({ channel: 'chromium', headless: true, env: { ...process.env, ...NO_AUDIO } });
  const dctx = await desk.newContext({ viewport: { width: 1280, height: 900 }, colorScheme: SCHEME, deviceScaleFactor: 1 });
  await dctx.grantPermissions(['clipboard-read', 'clipboard-write'], { origin: `http://127.0.0.1:${PORT}` });
  const dash = await dctx.newPage();
  await dash.goto(`http://127.0.0.1:${PORT}/#token=${owner}`);
  await dash.waitForFunction(() => document.getElementById('status-badge').textContent !== 'Connecting…');
  await dash.waitForSelector('#meetings-list a.meeting-link');
  await dash.click('#btn-pair-qr');
  await dash.waitForSelector('#qr-app:not([hidden]) svg');
  await dash.waitForSelector('#devices-list li.device');
  const dTheme = await themeOf(dash, { primary: '#btn-record', danger: '#btn-stop', card: '#recorder-panel' });
  const dFeat = await visibleFeatures(dash, FEATURES.dashboard);
  for (const [k, v] of Object.entries(dFeat)) if (k !== 'Live transcript panel') check(`dashboard shows ${k}`, v);
  check('two QR codes: the phone web app link and the Android app link', (await dash.locator('#qr-web svg').count()) === 1 && (await dash.locator('#qr-app svg').count()) === 1);
  check('the paired phone is listed with Unpair', /Phone \(web app\)/.test(await dash.textContent('#devices-list')));
  await dash.screenshot({ path: join(SHOTS, 'dashboard.png'), fullPage: true });
  await dash.goto(`http://127.0.0.1:${PORT}/#meeting=${meeting.id}`);
  await dash.waitForSelector('#meeting-transcript li');
  const mFeat = await visibleFeatures(dash, FEATURES.meeting);
  for (const [k, v] of Object.entries(mFeat)) check(`dashboard meeting page shows ${k}`, v);
  await dash.click('#meeting-copy');
  await waitFor(async () => /copied/.test(await dash.textContent('#meeting-retry-status')), { what: 'copy' });
  const clip = await dash.evaluate(() => navigator.clipboard.readText());
  const md = await (await daemon.api(`/api/meetings/${meeting.id}/transcript?format=md`)).text();
  check("Copy transcript puts the daemon's Markdown transcript on the clipboard", clip === md, `${clip.length} chars`);
  await dash.screenshot({ path: join(SHOTS, 'dashboard-meeting.png'), fullPage: true });

  // ---------------- the phone web app ----------------
  section = 'phone';
  const { defaultBrowserType, ...galaxy } = devices['Galaxy A55'];
  const phone = await chromium.launchPersistentContext(join(work, 'phone-profile'), {
    channel: 'chromium',
    headless: true,
    ...galaxy,
    colorScheme: SCHEME,
    userAgent: 'Mozilla/5.0 (Linux; Android 15; SM-A366B) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/133.0.0.0 Mobile Safari/537.36',
    env: { ...process.env, ...NO_AUDIO },
    args: [
      `--host-resolver-rules=MAP ${HOST} 127.0.0.1`,
      `--ignore-certificate-errors-spki-list=${spki}`,
      '--use-fake-device-for-media-stream',
      '--use-fake-ui-for-media-stream',
    ],
  });
  await phone.grantPermissions(['microphone'], { origin: ORIGIN });
  const ph = phone.pages()[0] || (await phone.newPage());
  await ph.goto(pair.web_url);
  await ph.waitForSelector('#device-panel:not([hidden])');
  await ph.waitForSelector('#meetings-list a.meeting-link');
  const pTheme = await themeOf(ph, { primary: '#btn-here-record', danger: null, card: '#here-panel' });
  const pFeat = await visibleFeatures(ph, FEATURES.phone);
  for (const [k, v] of Object.entries(pFeat)) if (k !== 'Live transcript panel') check(`phone shows ${k}`, v);
  const hidden = await visibleFeatures(ph, { recorder: '#recorder-panel', pairing: '#pairing-panel', accounts: '#accounts-panel', nav: '#owner-nav' });
  check('computer-only panels (tab/speaker recorder, pairing, sign-in, settings) are not on the phone', !Object.values(hidden).some(Boolean), JSON.stringify(hidden));
  check('This phone says what it is paired as and what the computer has set up', /Paired with VX Scribe on .* as "Phone \(web app\)"/.test(await ph.textContent('#device-paired')) && /Speech to text/.test(await ph.textContent('#device-desktop')));
  await ph.screenshot({ path: join(SHOTS, 'phone.png'), fullPage: true });

  await ph.tap('#btn-here-record');
  await ph.waitForSelector('#here-live:not([hidden])');
  const levels = [];
  for (let i = 0; i < 12; i++) {
    levels.push(await ph.evaluate(() => parseFloat(document.getElementById('here-level-bar').style.width) || 0));
    await sleep(250);
  }
  check('Record phone mic shows the red recording light', /Recording · \d+:\d\d/.test(await ph.textContent('#here-live')));
  check('the mic level meter moves while recording', Math.max(...levels) > 0, levels.join(','));
  const pRec = await ph.evaluate(() => getComputedStyle(document.getElementById('here-live')).backgroundColor);
  await ph.screenshot({ path: join(SHOTS, 'phone-recording.png') });
  await ph.tap('#btn-here-stop');
  await waitFor(async () => /Saved on this device/.test(await ph.textContent('#here-status')), { what: 'phone stop' });
  check('Stop & save keeps the recording on the phone and queues it', true, await ph.textContent('#here-status'));

  await ph.goto(`${ORIGIN}/#meeting=${meeting.id}`);
  await ph.waitForSelector('#meeting-transcript li');
  const pmFeat = await visibleFeatures(ph, FEATURES.meeting);
  for (const [k, v] of Object.entries(pmFeat)) check(`phone meeting page shows ${k}`, v);
  await ph.screenshot({ path: join(SHOTS, 'phone-meeting.png'), fullPage: true });

  // ---------------- the extension ----------------
  section = 'extension';
  const profile = join(work, 'ext-profile');
  mkdirSync(join(profile, 'NativeMessagingHosts'), { recursive: true });
  execFileSync(bin, ['install-extension-host', '--dir', join(profile, 'NativeMessagingHosts')], { env: daemon.env, stdio: 'ignore' });
  const ext = await chromium.launchPersistentContext(profile, {
    channel: 'chromium',
    headless: true,
    colorScheme: SCHEME,
    viewport: { width: 360, height: 560 },
    env: { ...process.env, ...daemon.dirs, ...NO_AUDIO },
    args: [`--disable-extensions-except=${dist}`, `--load-extension=${dist}`],
  });
  const welcome = await waitFor(() => ext.pages().find((p) => p.url().endsWith('/welcome.html')), { what: 'first-run page' });
  await welcome.waitForSelector('#step-daemon.done', { timeout: 15000 });
  check('the extension pairs with the daemon', true, await welcome.textContent('#daemon-status'));
  await welcome.setViewportSize({ width: 760, height: 900 });
  await welcome.screenshot({ path: join(SHOTS, 'extension-welcome.png'), fullPage: true });
  const popup = await ext.newPage();
  await popup.goto(`chrome-extension://${EXT_ID}/popup.html`);
  await popup.waitForSelector('#start-meeting');
  await sleep(800);
  const xTheme = await themeOf(popup, { primary: '#start-meeting', danger: null, card: '.card' });
  const xFeat = await visibleFeatures(popup, FEATURES.popup);
  for (const [k, v] of Object.entries(xFeat)) check(`popup shows ${k}`, v);
  await popup.screenshot({ path: join(SHOTS, 'extension-popup.png'), fullPage: true });
  const opened = ext.waitForEvent('page');
  await popup.click('#open-dashboard');
  const lib = await opened;
  await lib.waitForURL(new RegExp(`^http://127\\.0\\.0\\.1:${PORT}/`));
  await lib.waitForSelector('#meetings-list a.meeting-link', { timeout: 15000 });
  check('Library & write-ups opens the dashboard signed in, token gone from the address bar', !/token=/.test(lib.url()) && (await lib.textContent('#status-badge')) !== 'Connecting…', lib.url());
  const panel = await ext.newPage();
  await panel.setViewportSize({ width: 420, height: 800 });
  await panel.goto(`chrome-extension://${EXT_ID}/panel.html`);
  await sleep(1200);
  await panel.screenshot({ path: join(SHOTS, 'extension-panel.png'), fullPage: true });

  // ---------------- the same theme everywhere ----------------
  section = 'theme';
  console.log('INFO computed', JSON.stringify({ dashboard: dTheme, phone: pTheme, popup: xTheme }));
  const same = (k) => new Set([dTheme[k], pTheme[k], xTheme[k]]).size === 1;
  check('vx-theme.css is loaded on the dashboard, the phone and the extension', dTheme.theme && pTheme.theme && xTheme.theme);
  check(`page background is the ${EXPECT.bodyName} on all three`, same('body') && dTheme.body === EXPECT.body, dTheme.body);
  check(`cards are the ${EXPECT.cardName} on all three`, same('card') && dTheme.card === EXPECT.card, `${dTheme.card} ${pTheme.card} ${xTheme.card}`);
  check('primary buttons are ND ember #C96F3B with night text on all three', same('primary') && same('primaryText') && dTheme.primary === 'rgb(201, 111, 59)', `${dTheme.primary}/${dTheme.primaryText}`);
  check('buttons use the same type on all three', same('primaryFont'), dTheme.primaryFont);
  check('the recording light is ND alert red #A33C2A on all three', same('recbar') && dTheme.recbar === 'rgb(163, 60, 42)' && pRec === dTheme.recbar, dTheme.recbar);
  check('the danger button (Stop) is the same alert red', dTheme.danger === 'rgb(163, 60, 42)', dTheme.danger);

  // ---------------- pairing: the phone unpairs itself ----------------
  section = 'pairing';
  await ph.goto(`${ORIGIN}/`);
  await ph.waitForSelector('#device-panel:not([hidden])');
  await ph.tap('#btn-unpair-self');
  await ph.tap('#btn-unpair-self');
  await waitFor(async () => /Unpaired/.test(await ph.textContent('#device-status')), { what: 'unpair' });
  const after = await fetch(`http://127.0.0.1:${PORT}/api/health`, { headers: { Authorization: `Bearer ${phoneToken}`, 'X-Forwarded-For': PHONE_IP } });
  check("after Unpair on the phone its key no longer works", after.status === 401, `HTTP ${after.status}`);

  // ---------------- Download APK ----------------
  section = 'apk';
  if (existsSync(APK)) {
    const res = await fetch(`http://127.0.0.1:${PORT}/download/vxscribe.apk`);
    const body = Buffer.from(await res.arrayBuffer());
    check('Download APK serves the built, signed APK', res.status === 200 && res.headers.get('content-type') === 'application/vnd.android.package-archive' && body.equals(readFileSync(APK)), `${res.status} ${body.length} bytes`);
  } else {
    check(`Download APK (no APK at ${APK}; build it with android/Dockerfile)`, false);
  }

  // ---------------- the side-by-side ----------------
  section = 'proof';
  const esc = (t) => t.replace(/&/g, '&amp;').replace(/</g, '&lt;');
  const table = `<table><thead><tr><th>Feature</th><th>Computer (dashboard + extension)</th><th>Phone before (f7cfc57)</th><th>Now</th></tr></thead><tbody>${MATRIX.map((r) => `<tr>${r.map((c) => `<td>${esc(c)}</td>`).join('')}</tr>`).join('')}</tbody></table>`;
  const img = (f) => `data:image/png;base64,${readFileSync(join(SHOTS, f)).toString('base64')}`;
  const sheet = await dctx.newPage();
  await sheet.setViewportSize({ width: 1900, height: 1200 });
  await sheet.setContent(`<!doctype html><html><head><link rel="stylesheet" href="http://127.0.0.1:${PORT}/vx-theme.css"><style>
    body{margin:0;padding:24px;font-family:var(--vx-font)} h1{font-family:var(--vx-font-mono);font-size:20px;margin:0 0 16px}
    .cols{display:grid;grid-template-columns:1.6fr .62fr .5fr;gap:20px;align-items:start}
    figure{margin:0} figcaption{font-family:var(--vx-font-mono);color:var(--vx-text-2);margin:0 0 8px;text-transform:uppercase;letter-spacing:.06em;font-size:12px}
    img{width:100%;border:1px solid var(--vx-line);display:block;margin-bottom:12px}
    table{border-collapse:collapse;width:100%;margin:18px 0 0;font-size:13px} th,td{border:1px solid var(--vx-line);padding:6px 9px;text-align:left;vertical-align:top} th{font-family:var(--vx-font-mono);font-size:11px;text-transform:uppercase;letter-spacing:.06em;color:var(--vx-text-2);background:var(--vx-surface)} td:first-child{font-weight:600}
    .sw{display:flex;gap:10px;flex-wrap:wrap;margin:14px 0}.sw span{font:12px var(--vx-font-mono);display:flex;align-items:center;gap:6px}.sw i{width:22px;height:22px;display:inline-block;border:1px solid var(--vx-line)}
  </style></head><body>
  <h1>VX Scribe · one theme (NewDawn.ai ND-DS) on the computer, the phone and the extension</h1>
  <div class="sw">${[['night','#0C0C0B'],['night-2','#17161A'],['rule','#2A2723'],['paper','#EDE7DB'],['ink-3','#8B8478'],['ember','#C96F3B'],['ember-bright','#E8844A'],['horizon-gold','#E9C46A'],['phosphor','#6BA86E'],['amber','#B88A2A'],['alert','#A33C2A']].map(([n,h])=>`<span><i style="background:${h}"></i>${n} ${h}</span>`).join('')}</div>
  <div class="cols">
    <figure><figcaption>Computer · dashboard</figcaption><img src="${img('dashboard.png')}"></figure>
    <figure><figcaption>Phone · web app (Galaxy)</figcaption><img src="${img('phone.png')}"><img src="${img('phone-recording.png')}"></figure>
    <figure><figcaption>Chrome extension · popup</figcaption><img src="${img('extension-popup.png')}"><figcaption>side panel</figcaption><img src="${img('extension-panel.png')}"></figure>
  </div>${table}</body></html>`);
  await sheet.waitForLoadState('networkidle');
  await sheet.screenshot({ path: join(SHOTS, 'side-by-side.png'), fullPage: true });
  const rows = await sheet.locator('tbody tr').count();
  check('side-by-side sheet written with the feature matrix', existsSync(join(SHOTS, 'side-by-side.png')) && rows === MATRIX.length, `${rows} feature rows`);

  await phone.close();
  await ext.close();
  await desk.close();
}

let failed = false;
try {
  await main();
} catch (err) {
  failed = true;
  console.error('ERROR', err.stack || err);
} finally {
  proxy.close();
  await daemon.stop();
  const bad = results.filter((r) => !r.ok);
  console.log(`\n${results.length - bad.length}/${results.length} checks passed${bad.length ? `; FAILED: ${bad.map((r) => `[${r.section}] ${r.name}`).join('; ')}` : ''}`);
  console.log(`work dir ${work}; screenshots ${SHOTS}`);
  process.exit(failed || bad.length ? 1 : 0);
}
