// End-to-end check of the extension's UI as a person uses it, in a Chromium this script launches
// (never the user's own browser), against this checkout's daemon, with real audio and nothing
// mocked:
//
//   node test/e2e/ui-flow.mjs            (needs: cargo build -p vx-app, pipewire, pipewire-pulse,
//                                         wireplumber, pactl, paplay, piper, espeak, sox)
//
// Audio isolation: a PRIVATE PipeWire + pipewire-pulse + wireplumber (policy profile: no hardware)
// in the work folder. A TTS voice plays into its null sink "vxe2emicfeed", remapped to the source
// "vxe2emic"; the test Chromium alone is pointed at it (PULSE_SERVER + PULSE_SOURCE=vxe2emic) and plays into another null sink.
// Nothing is loaded into the user's audio server and no default device is changed there; the
// user's default source/sink and source-output ids are compared before and after.
//
//  1. Install opens the first-run page. It connects to the daemon, finds the Deepgram key the
//     daemon already uses and "Test it" passes (Deepgram GET /v1/projects, free); a bogus typed
//     key is refused and not saved.
//  2. Mic test: level meter + 3 s record and play back; the mic is released afterwards (pactl).
//  3. Any tab, not a meeting: a local podcast page plays the other voice (started by a real click); the popup records it plus
//     the mic (tabCapture allowed for this test Chromium with --allowlisted-extension-id, which
//     stands in for the toolbar click). The light: badge REC + red icon, "Recording · m:ss" in
//     the popup, Chrome's captured-tab list holds the tab.
//  4. Stop: the light goes off, Chrome no longer lists the tab as captured, and no Chromium
//     source-output is left on the audio server.
//  5. Export from the popup and from the recordings list: the file and the clipboard hold exactly
//     the daemon's formatted transcript, with both speakers.
// Screenshots go to docs/extension-ui/ (E2E_SHOTS=0 to skip). Exit 0 = every check passed.

import { createRequire } from 'node:module';
import { execFileSync, spawn } from 'node:child_process';
import { mkdirSync, mkdtempSync, readFileSync, readdirSync, existsSync, writeFileSync, rmSync } from 'node:fs';
import { createServer } from 'node:http';
import { join, dirname, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { tmpdir, homedir } from 'node:os';
import { TestDaemon, waitFor, sleep, channelRms } from './test-daemon.mjs';

const here = dirname(fileURLToPath(import.meta.url));
const extRoot = resolve(here, '../..');
const repo = resolve(extRoot, '..');
const require = createRequire(process.env.PLAYWRIGHT_FROM || join(homedir(), 'dev/user-checks/package.json'));
const EXT_ID = 'ceoaaengebmlofhfbgihcbcpbpjoemak';
const PORT = Number(process.env.E2E_PORT || 47835);
const PAGE_PORT = PORT + 1;
const bin = process.env.VXSCRIBE_BIN || join(repo, 'target/debug/vxscribe');
// Always a fresh folder (a reused Chromium profile would hold an earlier run's state).
const workParent = process.env.E2E_WORKDIR ? resolve(process.env.E2E_WORKDIR) : tmpdir();
mkdirSync(workParent, { recursive: true });
const work = mkdtempSync(join(workParent, 'vxscribe-ui-e2e-'));
const SHOTS = process.env.E2E_SHOTS === '0' ? null : join(repo, 'docs/extension-ui');
// Short path: unix socket paths are limited to 108 bytes.
const run = mkdtempSync(join(tmpdir(), 'vxpw-'));
const PSOCK = join(run, 'pulse/native');
const results = [];
const children = []; // { proc, name } started here, stopped in cleanup()

function check(name, ok, detail = '') {
  results.push({ name, ok: Boolean(ok), detail });
  console.log(`${ok ? 'PASS' : 'FAIL'} ${name}${detail ? ` - ${detail}` : ''}`);
  return ok;
}

// ---- audio: the user's server (read only) and the private one -----------------------------

const userPactl = (...args) => execFileSync('pactl', args, { encoding: 'utf8', env: { ...process.env, LC_ALL: 'C' } }).trim();
const privEnv = { ...process.env, LC_ALL: 'C', PULSE_SERVER: `unix:${PSOCK}` };
const privPactl = (...args) => execFileSync('pactl', args, { encoding: 'utf8', env: privEnv }).trim();

function userAudio() {
  return { source: userPactl('get-default-source'), sink: userPactl('get-default-sink') };
}

/** Source-outputs on the USER's server owned by any of `pids`: must always be none. */
function userOutputsOf(pids) {
  return userPactl('list', 'source-outputs')
    .split(/^Source Output #/m)
    .slice(1)
    .map((b) => ({ id: Number(b.match(/^(\d+)/)[1]), app: b.match(/application\.name = "([^"]*)"/)?.[1], pid: Number(b.match(/application\.process\.id = "(\d+)"/)?.[1]) }))
    .filter((o) => pids.has(o.pid));
}

/** This test's Chromium: the browser process for our profile and all its descendants. */
function chromiumTree(profile) {
  const parent = new Map();
  let root = null;
  for (const d of readdirSync('/proc')) {
    if (!/^\d+$/.test(d)) continue;
    try {
      const stat = readFileSync(`/proc/${d}/stat`, 'utf8');
      parent.set(Number(d), Number(stat.slice(stat.lastIndexOf(')') + 2).split(' ')[1]));
      const cmd = readFileSync(`/proc/${d}/cmdline`, 'utf8');
      if (cmd.includes(`--user-data-dir=${profile}`) && !cmd.includes('--type=')) root = Number(d);
    } catch {}
  }
  const tree = new Set(root ? [root] : []);
  for (let grew = true; grew; ) {
    grew = false;
    for (const [pid, ppid] of parent) if (tree.has(ppid) && !tree.has(pid)) (tree.add(pid), (grew = true));
  }
  return tree;
}

/** Source-outputs on the private server: [{ id, app, binary }]. */
function privSourceOutputs() {
  return privPactl('list', 'source-outputs')
    .split(/^Source Output #/m)
    .slice(1)
    .map((b) => ({
      id: Number(b.match(/^(\d+)/)[1]),
      app: b.match(/application\.name = "([^"]*)"/)?.[1] ?? null,
      binary: b.match(/application\.process\.binary = "([^"]*)"/)?.[1] ?? null,
    }));
}
const chromiumOutputs = () => privSourceOutputs().filter((s) => /chrom/i.test(`${s.app} ${s.binary}`));
const fmt = (l) => l.map((s) => `#${s.id} ${s.app}`).join(', ') || 'none';

function startChild(name, cmd, args, env) {
  const proc = spawn(cmd, args, { env, stdio: ['ignore', 'ignore', 'pipe'], detached: true });
  let err = '';
  proc.stderr.on('data', (d) => (err = (err + d).slice(-2000)));
  children.push({ proc, name, err: () => err });
  return proc;
}

async function startPrivateAudio() {
  mkdirSync(run, { recursive: true, mode: 0o700 });
  const base = {
    PATH: process.env.PATH,
    HOME: join(work, 'pw-home'),
    XDG_RUNTIME_DIR: run,
    XDG_CONFIG_HOME: join(work, 'pw-cfg'),
    XDG_STATE_HOME: join(work, 'pw-state'),
    XDG_DATA_HOME: join(work, 'pw-data'),
  };
  for (const d of [base.HOME, base.XDG_CONFIG_HOME, base.XDG_STATE_HOME, base.XDG_DATA_HOME]) mkdirSync(d, { recursive: true });
  startChild('pipewire', 'pipewire', [], base);
  const errOf = (n) => children.find((c) => c.name === n)?.err() || '';
  await waitFor(() => existsSync(join(run, 'pipewire-0')), { what: 'private pipewire', timeout: 8000 }).catch((e) => {
    throw new Error(`${e.message}: ${errOf('pipewire').slice(-400)}`);
  });
  startChild('pipewire-pulse', 'pipewire-pulse', [], base);
  await waitFor(() => existsSync(PSOCK), { what: 'private pipewire-pulse', timeout: 8000 });
  if (!privPactl('info').includes(`unix:${PSOCK}`)) throw new Error('pactl is not talking to the private server');
  privPactl('load-module', 'module-null-sink', 'sink_name=vxe2emicfeed', 'sink_properties=device.description=vxe2emicfeed');
  // Chromium lists no monitor sources as microphones: remap the feed's monitor to a real source.
  privPactl('load-module', 'module-remap-source', 'master=vxe2emicfeed.monitor', 'source_name=vxe2emic', 'source_properties=device.description=vxe2emic');
  privPactl('load-module', 'module-null-sink', 'sink_name=vxe2espk', 'sink_properties=device.description=vxe2espk');
  startChild('wireplumber', 'wireplumber', ['-p', 'policy'], base);
  await sleep(1500);
  privPactl('set-default-sink', 'vxe2espk'); // the PRIVATE server's defaults; the user's are untouched
  privPactl('set-default-source', 'vxe2emic');
}

function cleanup() {
  for (const c of children.reverse()) {
    try {
      process.kill(-c.proc.pid, 'SIGTERM');
    } catch {}
  }
}
for (const sig of ['SIGINT', 'SIGTERM', 'SIGHUP']) process.on(sig, () => (cleanup(), process.exit(130)));
process.on('exit', cleanup);

// ---- test audio -------------------------------------------------------------------------

function makeAudio() {
  const piper = process.env.PIPER || join(process.env.HOME, '.local/bin/piper');
  const voice = process.env.PIPER_VOICE || join(process.env.HOME, '.local/share/piper-voices/en_US-ryan-high.onnx');
  const mic = join(work, 'mic.wav');
  const tab = join(work, 'tab.wav');
  const raw = join(work, 'mic-raw.wav');
  execFileSync('bash', ['-c', `echo "$1" | "$2" -m "$3" -f "$4" >/dev/null 2>&1`, '_', 'This is my microphone. I am listening to the podcast and taking notes on the project timeline.', piper, voice, raw]);
  execFileSync('sox', [raw, '-r', '48000', '-c', '1', '-b', '16', join(work, 'mic-1.wav'), 'norm', '-3', 'pad', '0', '1.2']);
  execFileSync('sox', [...Array(12).fill(join(work, 'mic-1.wav')), mic]); // ~ 90 s, the whole run
  execFileSync('espeak', ['-v', 'en-us+f3', '-s', '150', '-w', join(work, 'tab-raw.wav'), 'Welcome back to the podcast. The budget review moves to Thursday afternoon.']);
  execFileSync('sox', [join(work, 'tab-raw.wav'), '-r', '48000', '-c', '1', '-b', '16', tab, 'norm', '-3', 'pad', '0.8', '0.8']);
  return { mic, tab };
}

/** Not a meeting: a podcast page (local, no meeting site or words) that plays its audio on a real click. */
function servePage(tabWav) {
  const html = `<!doctype html><title>Podcast: episode 12</title><h1>Podcast: episode 12</h1>
<button id="play">Play episode</button><audio id="a" src="/tab.wav" loop></audio>
<script>document.getElementById('play').onclick=()=>document.getElementById('a').play().then(()=>document.body.dataset.playing='1')</script>`;
  const server = createServer((req, res) => {
    if (req.url === '/tab.wav') return res.writeHead(200, { 'content-type': 'audio/wav' }).end(readFileSync(tabWav));
    res.writeHead(200, { 'content-type': 'text/html' }).end(html);
  });
  return new Promise((r) => server.listen(PAGE_PORT, '127.0.0.1', () => r(server)));
}

// ---- the flow -------------------------------------------------------------------------------

async function main() {
  if (!existsSync(bin)) throw new Error(`${bin} not built: run cargo build -p vx-app`);
  const before = userAudio();
  console.log(`INFO user audio before: source=${before.source} sink=${before.sink}`);
  execFileSync('node', [join(extRoot, 'scripts/build.mjs')], { stdio: 'inherit' });
  const dist = join(extRoot, 'dist');
  if (SHOTS) mkdirSync(SHOTS, { recursive: true });
  const { mic, tab } = makeAudio();
  await startPrivateAudio();
  startChild('paplay', 'paplay', ['--device=vxe2emicfeed', mic], privEnv);
  const pageServer = await servePage(tab);

  const daemon = new TestDaemon({ bin, work, port: PORT });
  await daemon.start();
  const profile = join(work, 'chromium-profile');
  mkdirSync(join(profile, 'NativeMessagingHosts'), { recursive: true });
  // The microphone grant Chrome keeps once the person allows it on the first-run page. The
  // auto-accept flag below answers the prompt but does not save the grant, and the popup sends
  // anyone without a saved grant to permission.html first.
  mkdirSync(join(profile, 'Default'), { recursive: true });
  writeFileSync(
    join(profile, 'Default/Preferences'),
    JSON.stringify({ profile: { content_settings: { exceptions: { media_stream_mic: { [`chrome-extension://${EXT_ID}/,*`]: { setting: 1, last_modified: '13370000000000000' } } } } } }),
  );
  execFileSync(bin, ['install-extension-host', '--dir', join(profile, 'NativeMessagingHosts')], { env: daemon.env, stdio: 'inherit' });

  const { chromium } = require('playwright');
  const downloads = join(work, 'downloads');
  mkdirSync(downloads, { recursive: true });
  const context = await chromium.launchPersistentContext(profile, {
    channel: 'chromium',
    headless: true,
    acceptDownloads: true,
    // Playwright mutes Chromium by default, and a muted tab is captured as silence. The test
    // Chromium plays only into the private server's null sink.
    ignoreDefaultArgs: ['--mute-audio'],
    downloadsPath: downloads,
    viewport: { width: 760, height: 900 },
    env: { ...process.env, ...daemon.dirs, PULSE_SERVER: `unix:${PSOCK}`, PULSE_SOURCE: 'vxe2emic', PULSE_SINK: 'vxe2espk' },
    args: [
      `--disable-extensions-except=${dist}`,
      `--load-extension=${dist}`,
      // Accepts the microphone prompt only; the audio is real. (--use-fake-ui-for-media-stream would
      // also answer tab capture with "Requested device not found".)
      '--auto-accept-camera-and-microphone-capture',
      `--allowlisted-extension-id=${EXT_ID}`, // tab capture without the toolbar click
    ],
  });
  const pageErrors = [];
  const watch = (p) => {
    p.on('pageerror', (e) => pageErrors.push(`${p.url()}: ${e.message}`));
    p.on('console', (m) => m.type() === 'error' && p.url().startsWith('chrome-extension://') && pageErrors.push(`${p.url()}: ${m.text()}`));
  };
  context.on('page', watch);
  context.pages().forEach(watch);

  try {
    const sw = context.serviceWorkers()[0] || (await context.waitForEvent('serviceworker', { timeout: 15000 }));
    const badge = () => sw.evaluate(async () => ({ text: await chrome.action.getBadgeText({}), title: await chrome.action.getTitle({}) }));
    const ourPids = new Set();
    const userLeak = () => {
      for (const p of chromiumTree(profile)) ourPids.add(p);
      for (const c of children) ourPids.add(c.proc.pid);
      return userOutputsOf(ourPids);
    };
    /** The browser clipboard, read from the meeting page (an http origin granted clipboard-read). */
    const readClipboard = async () => {
      await context.grantPermissions(['clipboard-read', 'clipboard-write'], { origin: `http://127.0.0.1:${PAGE_PORT}` });
      await meeting.bringToFront();
      return meeting.evaluate(() => navigator.clipboard.readText()).catch((e) => `clipboard read failed: ${e.message}`);
    };
    let meeting = null;
    const captured = () => sw.evaluate(async () => (await chrome.tabCapture.getCapturedTabs()).filter((c) => c.status === 'active').map((c) => c.tabId));

    // 1. First run --------------------------------------------------------------------------
    const welcomeUrl = `chrome-extension://${EXT_ID}/welcome.html`;
    const welcome = await waitFor(() => context.pages().find((p) => p.url() === welcomeUrl), { what: 'first-run page opened on install', timeout: 10000 }).catch(() => null);
    check('installing the extension opens the first-run page', Boolean(welcome));
    if (!welcome) throw new Error('no first-run page');
    await welcome.waitForSelector('#step-daemon.done', { timeout: 15000 });
    check('first run connects to the daemon (native-messaging pairing)', true, await welcome.textContent('#daemon-status'));
    await welcome.waitForSelector('#key-found:not([hidden])', { timeout: 10000 });
    check('first run detects the Deepgram key the daemon already uses', true, await welcome.textContent('#key-where'));
    check('the key itself is never on the page', !(await welcome.content()).match(/[0-9a-f]{40}/i));
    await welcome.click('#key-test');
    await welcome.waitForSelector('#step-key.done', { timeout: 30000 }).catch(() => {});
    const tested = await welcome.textContent('#key-result');
    check('"Test it" passes with Deepgram\'s free /v1/projects check', /accepted the key/.test(tested), tested);

    const sourceBefore = (await (await daemon.api('/api/settings')).json()).providers.find((p) => p.vendor === 'deepgram').key.source;
    await welcome.click('#key-replace');
    await welcome.fill('#key-input', '0123456789abcdef0123456789abcdef0bad0bad');
    await welcome.click('#key-save');
    await waitFor(async () => /refused/.test(await welcome.textContent('#key-result')), { what: 'bogus key refused', timeout: 30000 }).catch(() => {});
    const refused = await welcome.textContent('#key-result');
    const sourceAfter = (await (await daemon.api('/api/settings')).json()).providers.find((p) => p.vendor === 'deepgram').key.source;
    check('a wrong key is refused by Deepgram and not saved', /refused this key \(HTTP 401\)/.test(refused) && sourceAfter === sourceBefore, `${refused} | key source ${sourceBefore} -> ${sourceAfter}`);
    await welcome.fill('#key-input', '');
    await welcome.evaluate(() => {
      document.getElementById('key-form').hidden = true;
    });
    await welcome.click('#key-test'); // leave the page showing the found key, tested
    await welcome.waitForFunction(() => /accepted/.test(document.getElementById('key-result').textContent), null, { timeout: 30000 });

    // 2. Mic test -----------------------------------------------------------------------------
    check('idle: Chromium holds no microphone stream', chromiumOutputs().length === 0, fmt(chromiumOutputs()));
    await welcome.click('#mic-test');
    await sleep(2000);
    const duringTest = chromiumOutputs();
    check('the mic test opens the microphone (the test source)', duringTest.length >= 1, fmt(duringTest));
    await welcome.waitForFunction(() => ['passed', 'quiet', 'failed'].includes(document.body.dataset.micTest), null, { timeout: 20000 });
    const mt = await welcome.evaluate(() => ({ ...document.body.dataset, result: document.getElementById('mic-result').textContent }));
    check('the mic test hears the voice and records a clip to play back', mt.micTest === 'passed' && Number(mt.micPeak) > 0.01 && Number(mt.micClipBytes) > 5000, JSON.stringify(mt));
    const afterTest = await waitFor(() => chromiumOutputs().length === 0 && [], { timeout: 4000, what: 'mic release' }).catch(() => chromiumOutputs());
    check('after the mic test the microphone is released (no source-output left)', mt.micReleased === 'true' && afterTest.length === 0, fmt(afterTest));
    const tabText = await welcome.textContent('#tab-status');
    check('first run explains tab capture (granted with the extension, per toolbar click)', /Allowed/.test(tabText), tabText.slice(0, 80));
    if (SHOTS) await welcome.screenshot({ path: join(SHOTS, 'first-run.png'), fullPage: true });

    // 3. Record a tab that is not a meeting (tab + mic) -------------------------------------------------------------------------
    meeting = await context.newPage();
    await meeting.goto(`http://127.0.0.1:${PAGE_PORT}/`);
    await meeting.click('#play');
    await meeting.waitForFunction(() => document.body.dataset.playing === '1');
    const popup = await context.newPage();
    await popup.setViewportSize({ width: 372, height: 560 });
    await popup.goto(`chrome-extension://${EXT_ID}/popup.html`);
    await meeting.bringToFront();
    const meetingTabId = await popup.evaluate(async () => (await chrome.tabs.query({ active: true, currentWindow: true }))[0]?.id);
    const meetingTitle = await popup.evaluate(async (id) => (await chrome.tabs.get(id)).title, meetingTabId);
    check('the popup sees the podcast tab as the active tab', meetingTitle === 'Podcast: episode 12', meetingTitle);
    await popup.waitForSelector('#start-meeting');
    check('the popup offers "Record this tab + my mic" and "Dictation (mic only)"', (await popup.textContent('#start-meeting')) === 'Record this tab + my mic' && (await popup.textContent('#start-dictation')) === 'Dictation (mic only)', `${await popup.textContent('#start-meeting')} / ${await popup.textContent('#start-dictation')}`);
    check('idle: the light is off', (await badge()).text === '');
    await popup.evaluate(() => document.getElementById('start-meeting').click());
    await popup.waitForSelector('#rec-light', { timeout: 15000 }).catch(async () => {
      const why = await sw.evaluate(async () => ({ errors: (await chrome.storage.session.get('errors')).errors, active: (await chrome.storage.local.get('activeSession')).activeSession }));
      const perm = await popup.evaluate(async () => (await navigator.permissions.query({ name: 'microphone' })).state);
      throw new Error(`no recording light; popup says: ${await popup.textContent('#app')}; mic permission ${perm}; pages ${context.pages().map((p) => p.url()).join(' ')}; ${JSON.stringify(why)}`);
    });
    const recStart = Date.now();
    const b1 = await badge();
    check('recording: the toolbar badge reads REC (red icon)', b1.text === 'REC' && /RECORDING \(tab \+ microphone\)/.test(b1.title), JSON.stringify(b1));
    check("recording: Chrome's own captured-tab list holds the meeting tab", (await captured()).includes(meetingTabId), JSON.stringify(await captured()));
    const recOutputs = chromiumOutputs();
    check('recording: Chromium holds the microphone (the private test source)', recOutputs.length >= 1, fmt(recOutputs));
    const { activeSession: recording } = await sw.evaluate(() => chrome.storage.local.get('activeSession'));
    check("recording: nothing from this test is on the user's audio server", userLeak().length === 0, JSON.stringify(userLeak()));
    await sleep(9000);
    await popup.bringToFront();
    const light = await popup.textContent('#rec-light');
    check('recording: the popup shows "Recording · m:ss"', /^Recording · 0:(0[89]|1\d)$/.test(light.trim()), light);
    const tabLine = await popup.textContent('#tab-capture').catch(() => '');
    check('the popup says the tab is captured, matching Chrome', /Chrome also marks the tab as captured/.test(tabLine), tabLine);
    if (SHOTS) await popup.screenshot({ path: join(SHOTS, 'popup-recording.png'), fullPage: true });
    await meeting.bringToFront();
    await sleep(Math.max(0, 14000 - (Date.now() - recStart)));

    // 4. Stop -------------------------------------------------------------------------------------
    await popup.evaluate(() => document.getElementById('stop').click());
    const stoppedAt = Date.now();
    await waitFor(async () => (await badge()).text === '', { timeout: 5000, every: 50, what: 'light off' });
    const offAfter = Date.now() - stoppedAt;
    const outsAtLightOff = chromiumOutputs();
    const capAtLightOff = await captured();
    check('Stop: the light goes off', true, `${offAfter} ms after Stop`);
    check('...and at that moment Chrome no longer lists the tab as captured', !capAtLightOff.includes(meetingTabId), JSON.stringify(capAtLightOff));
    const left = outsAtLightOff.length ? await waitFor(() => chromiumOutputs().length === 0 && [], { timeout: 1500, every: 50, what: 'mic release' }).catch(() => chromiumOutputs()) : [];
    check('...and no Chromium source-output is left on the audio server', left.length === 0, `${fmt(outsAtLightOff)} at light-off; ${fmt(left)} after`);
    const last = await waitFor(async () => {
      const { lastSession } = await sw.evaluate(() => chrome.storage.local.get('lastSession'));
      return lastSession?.id === recording.id && lastSession.state === 'saved' && lastSession;
    }, { timeout: 90000, every: 500, what: 'session saved' });
    check('the meeting is saved by the daemon with its live transcript', last.transcribed === true, JSON.stringify({ id: last.id, transcribed: last.transcribed }));
    check('the light stays off after saving', (await badge()).text === '');
    const meetingRow = await (await daemon.api(`/api/meetings/${last.meetingId || last.id}`)).json();
    const [micLevel, tabLevel] = channelRms((meetingRow.meeting || meetingRow).audio_path, 2);
    check('the saved recording has the mic on channel 1 and the meeting tab on channel 2', micLevel > 0.01 && tabLevel > 0.01, `rms mic ${micLevel.toFixed(4)}, tab ${tabLevel.toFixed(4)}`);

    // 5. Export -----------------------------------------------------------------------------------
    await popup.bringToFront();
    await popup.waitForSelector('#export-md', { timeout: 10000 });
    const expected = await (await daemon.api(`/api/live/sessions/${last.id}/transcript?format=md`)).text();
    const [dl] = await Promise.all([popup.waitForEvent('download', { timeout: 15000 }), popup.click('#export-md')]);
    const mdPath = join(work, dl.suggestedFilename());
    await dl.saveAs(mdPath);
    const md = readFileSync(mdPath, 'utf8');
    check('one click on Markdown downloads the daemon\'s formatted transcript, unchanged', md === expected, `${dl.suggestedFilename()} (${md.length} bytes)`);
    const clip = await readClipboard();
    await popup.bringToFront();
    check('...and copies exactly the same text to the clipboard', clip === expected, clip === expected ? '' : clip.slice(0, 120));
    await popup.waitForSelector('#notice');
    check('...and says both happened', /copied it to the clipboard/.test(await popup.textContent('#notice')), await popup.textContent('#notice'));
    const speakers = [...new Set([...md.matchAll(/\*\*\[[\d:]+\] ([^:*]+):\*\*/g)].map((m) => m[1]))];
    check('the transcript has the mic ("Me") and the tab (remote) as speakers', speakers.includes('Me') && speakers.some((s) => /^Remote/.test(s)), speakers.join(', '));
    const lower = md.toLowerCase();
    check('...with the spoken words', /podcast|timeline|microphone/.test(lower) && /thursday|budget/.test(lower), md.split('\n').filter((l) => l.includes('**[')).slice(0, 4).join(' | '));
    writeFileSync(join(work, 'transcript.md'), md);
    if (SHOTS) await popup.screenshot({ path: join(SHOTS, 'export.png'), fullPage: true });

    const panel = await context.newPage();
    await panel.goto(`chrome-extension://${EXT_ID}/panel.html`);
    await panel.waitForSelector('#history .export-txt', { timeout: 10000 });
    const expectedTxt = await (await daemon.api(`/api/live/sessions/${last.id}/transcript?format=txt`)).text();
    const [dl2] = await Promise.all([panel.waitForEvent('download', { timeout: 15000 }), panel.click('#history .export-txt')]);
    const txtPath = join(work, dl2.suggestedFilename());
    await dl2.saveAs(txtPath);
    check('the recordings list exports text in one click, unchanged', readFileSync(txtPath, 'utf8') === expectedTxt, dl2.suggestedFilename());
    const clip2 = await readClipboard();
    check('...and copies it to the clipboard', clip2 === expectedTxt);
    await panel.bringToFront();
    if (SHOTS) await panel.screenshot({ path: join(SHOTS, 'recordings-export.png'), fullPage: true });
    check("after the run: nothing from this test is on the user's audio server", userLeak().length === 0, JSON.stringify(userLeak()));

    const { errors = [] } = await sw.evaluate(() => chrome.storage.session.get('errors'));
    check('no errors from the service worker or the recorder', errors.length === 0, JSON.stringify(errors));
    check('no page errors in extension pages', pageErrors.length === 0, pageErrors.join(' | '));
  } finally {
    await context.close().catch(() => {});
    await daemon.stop('SIGTERM');
    pageServer.close();
    cleanup();
    await sleep(800);
    rmSync(run, { recursive: true, force: true });
  }
  const after = userAudio();
  console.log(`INFO user audio after: source=${after.source} sink=${after.sink}`);
  check("the user's default source and sink are unchanged", after.source === before.source && after.sink === before.sink, `${after.source} / ${after.sink}`);
  check('every process this test started has exited', children.every((c) => c.proc.exitCode !== null || c.proc.signalCode !== null), children.filter((c) => c.proc.exitCode === null && !c.proc.signalCode).map((c) => c.name).join());
}

main()
  .catch((err) => check('ui e2e run', false, err.stack || String(err)))
  .finally(() => {
    cleanup();
    writeFileSync(join(work, 'results.json'), JSON.stringify(results, null, 2));
    const failed = results.filter((c) => !c.ok);
    console.log(`\n${results.length - failed.length}/${results.length} checks passed (work folder ${work})`);
    process.exit(failed.length ? 1 : 0);
  });
