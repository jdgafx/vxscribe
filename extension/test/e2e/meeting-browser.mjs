// Real browser meetings, end to end: Playwright Chromium with the extension, a meeting page whose
// <audio> plays two remote TTS voices (the tab, captured with chrome.tabCapture), the private
// audio server's microphone playing a third TTS voice (me), this checkout's daemon on its own port and folders,
// and Deepgram (live stream, then the prerecorded nova-3 pass over the saved FLAC).
//
//   test/e2e/private-audio.sh node test/e2e/meeting-browser.mjs            # every scenario
//   SCENARIOS=normal,tabclose test/e2e/private-audio.sh node test/e2e/meeting-browser.mjs
//
// Always run through private-audio.sh: Chromium's audio output goes to a private PipeWire server
// with one null sink, never to this computer's speakers, and nothing on the real audio server is
// touched. The microphone is that private server's default source (a null sink's monitor fed
// with paplay), so no real device is opened and nobody is recorded.
// Tab capture without a toolbar click: --allowlisted-extension-id (Chromium's switch for this).
//
// Scenarios (each a new meeting; nothing is mocked):
//   normal    record the whole meeting, Stop: every line once, me / two remote voices kept apart
//   tabclose  close the meeting tab mid-meeting: saved and transcribed by itself, recorder closed
//   crash     SIGKILL the browser mid-meeting, never reopen: the daemon saves what it has
//   relaunch  SIGKILL the browser, reopen the same profile: buffered audio uploaded, then saved
//   extcrash  the extension's process is SIGKILLed mid-meeting: the daemon saves the audio so far
//   daemon    SIGKILL the daemon mid-meeting, restart it, keep recording, Stop: nothing lost

import { createRequire } from 'node:module';
import { execFileSync, spawn } from 'node:child_process';
import { createServer } from 'node:http';
import { mkdirSync, mkdtempSync, readFileSync, writeFileSync, existsSync, readdirSync } from 'node:fs';
import { join, dirname, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { tmpdir, homedir } from 'node:os';
import { TestDaemon, waitFor, sleep, channelRms } from './test-daemon.mjs';

const here = dirname(fileURLToPath(import.meta.url));
const extRoot = resolve(here, '../..');
const repo = resolve(extRoot, '..');
const require = createRequire(process.env.PLAYWRIGHT_FROM || join(homedir(), 'dev/user-checks/package.json'));
const { chromium } = require('playwright');

const EXT_ID = 'ceoaaengebmlofhfbgihcbcpbpjoemak';
const PORT = Number(process.env.E2E_PORT || 47861);
const ABANDON_SECS = 20;
const bin = process.env.VXSCRIBE_BIN || join(repo, 'target/debug/vxscribe');
const work = process.env.E2E_WORKDIR ? resolve(process.env.E2E_WORKDIR) : mkdtempSync(join(tmpdir(), 'vxscribe-meeting-browser-'));
const ALL = ['normal', 'tabclose', 'crash', 'relaunch', 'extcrash', 'daemon'];
const SCENARIOS = (process.env.SCENARIOS || ALL.join(',')).split(',').map((s) => s.trim()).filter(Boolean);
const results = [];
const players = new Set();
let scenario = '';

function check(name, ok, detail = '') {
  results.push({ scenario, name, ok: Boolean(ok), detail });
  console.log(`${ok ? 'PASS' : 'FAIL'} [${scenario}] ${name}${detail ? ` - ${detail}` : ''}`);
  return ok;
}

if (!process.env.VX_PRIVATE_PULSE || process.env.PULSE_SERVER !== process.env.VX_PRIVATE_PULSE) {
  console.error('run this through test/e2e/private-audio.sh, so no audio reaches the real speakers');
  process.exit(2);
}

const daemon = new TestDaemon({ bin, work, port: PORT });
daemon.env.VXSCRIBE_LIVE_ABANDON_SECS = String(ABANDON_SECS);
const chromeEnv = { ...process.env, ...daemon.dirs };

// ---- fixture and meeting page ----
const audioDir = join(work, 'audio');
if (!existsSync(join(audioDir, 'tab.wav'))) execFileSync(join(here, 'make-meeting-audio.sh'), [audioDir], { stdio: 'inherit' });
const script = readFileSync(join(audioDir, 'script.tsv'), 'utf8')
  .trim()
  .split('\n')
  .map((l) => {
    const [at, who, text] = l.split('\t');
    return { at: Number(at), who, text };
  });
const AUDIO_SEC = Number(execFileSync('soxi', ['-D', join(audioDir, 'mic.wav')]).toString().trim());
// Words that only one line has, to find each line in a transcript.
const KEY = ['quarterly', 'forty two thousand|42,000|\\$42', 'second week of march', 'friday afternoon', 'finance department', 'flights', 'hotel prices', 'three quotes', 'next tuesday', 'talk to you'];
const lineOf = (i) => new RegExp(KEY[i], 'i');

const page = `<!doctype html><title>Quarterly planning - Meet</title><h1>Meeting</h1><audio id="a" src="tab.wav" preload="auto"></audio>`;
const web = createServer((req, res) => {
  if (req.url.startsWith('/tab.wav')) {
    res.writeHead(200, { 'content-type': 'audio/wav' });
    return res.end(readFileSync(join(audioDir, 'tab.wav')));
  }
  res.writeHead(200, { 'content-type': 'text/html' });
  res.end(page);
});
await new Promise((r) => web.listen(0, '127.0.0.1', r));
const MEET_URL = `http://127.0.0.1:${web.address().port}/meet`;

// ---- browser helpers ----
function profileDir(name) {
  // A new profile every time: one left by an earlier run would still point at that run's daemon.
  const dir = mkdtempSync(join(work, `profile-${name}-`));
  mkdirSync(join(dir, 'NativeMessagingHosts'), { recursive: true });
  execFileSync(bin, ['install-extension-host', '--dir', join(dir, 'NativeMessagingHosts')], { env: daemon.env, stdio: 'ignore' });
  return dir;
}

async function launch(profile) {
  const dist = join(extRoot, 'dist');
  const ctx = await chromium.launchPersistentContext(profile, {
    channel: 'chromium',
    headless: true,
    // Playwright mutes headless audio by default; the tab must really play (into the private
    // server's null sink) for its audio to be captured.
    ignoreDefaultArgs: ['--mute-audio'],
    env: chromeEnv,
    args: [
      `--disable-extensions-except=${dist}`,
      `--load-extension=${dist}`,
      `--allowlisted-extension-id=${EXT_ID}`,
      // No fake capture device and no --use-fake-ui-for-media-stream: both make tab capture fail
      // ("Requested device not found"). This flag accepts the mic prompt and leaves tab capture
      // alone. The mic is the private server's default source, which plays mic.wav.
      '--auto-accept-camera-and-microphone-capture',
      '--autoplay-policy=no-user-gesture-required',
    ],
  });
  const sw = ctx.serviceWorkers().find((w) => w.url().includes(EXT_ID)) || (await ctx.waitForEvent('serviceworker', { timeout: 15000 }));
  return { ctx, sw, profile };
}

async function extPage(b) {
  const p = b.ctx.pages().find((x) => x.url().startsWith(`chrome-extension://${EXT_ID}/popup.html`)) || (await b.ctx.newPage());
  if (!p.url().startsWith(`chrome-extension://${EXT_ID}/`)) await p.goto(`chrome-extension://${EXT_ID}/popup.html`);
  return p;
}

const send = (b, msg) => extPage(b).then((p) => p.evaluate((m) => chrome.runtime.sendMessage(m), msg));
const storage = (b) => extPage(b).then((p) => p.evaluate(() => chrome.storage.local.get(['activeSession', 'lastSession'])));
const offscreenOpen = (b) => b.sw.evaluate(async () => (await chrome.runtime.getContexts({ contextTypes: ['OFFSCREEN_DOCUMENT'] })).length > 0);

async function grantMic(b) {
  const p = await b.ctx.newPage();
  await p.goto(`chrome-extension://${EXT_ID}/permission.html`);
  await p.click('#allow');
  await waitFor(() => p.evaluate(() => document.body.dataset.granted === 'true'), { what: 'microphone grant' });
  await p.close();
}

/** Open the meeting tab, start recording it (tab + mic) and start the remote voices. */
async function startMeeting(b) {
  const meet = await b.ctx.newPage();
  await meet.goto(MEET_URL);
  // The stream id is taken in the service worker (the toolbar popup takes it in the popup; with
  // --allowlisted-extension-id no click is needed) and handed to the recorder by 'start'.
  const target = await b.sw.evaluate(async (url) => {
    const [tab] = await chrome.tabs.query({ url: 'http://127.0.0.1/*' });
    if (!tab || !tab.url.startsWith(url)) return { error: `meeting tab not found (${tab?.url})` };
    const streamId = await chrome.tabCapture.getMediaStreamId({ targetTabId: tab.id });
    return { streamId, tab: { id: tab.id, title: tab.title, url: tab.url } };
  }, MEET_URL);
  if (target.error) throw new Error(target.error);
  const p = await extPage(b);
  const reply = await p.evaluate((t) => chrome.runtime.sendMessage({ type: 'start', mode: 'meeting', ...t }), target);
  if (!reply?.ok) throw new Error(`start failed: ${reply?.error}`);
  await meet.evaluate(() => document.getElementById('a').play());
  // My voice, into the private server's microphone (never the real one).
  const mic = spawn('paplay', ['--device=vxmic', join(audioDir, 'mic.wav')], { env: { PATH: process.env.PATH, HOME: process.env.HOME, PULSE_SERVER: process.env.VX_PRIVATE_PULSE }, stdio: 'ignore' });
  players.add(mic);
  mic.on('exit', () => players.delete(mic));
  await sleep(1500);
  const leaked = realServerStreams(b.profile);
  if (leaked.length) {
    killBrowser(b);
    throw new Error(`the test browser opened streams on the REAL audio server (${leaked.join(', ')}); killed it`);
  }
  check('the browser records only from the private audio server (no stream on the real one)', true);
  return { id: reply.session.id, meet, startedAt: Date.now() };
}

/** parent pid of every process */
function parents() {
  const parent = new Map();
  for (const d of readdirSync('/proc')) {
    if (!/^\d+$/.test(d)) continue;
    try {
      const stat = readFileSync(`/proc/${d}/stat`, 'utf8');
      parent.set(Number(d), Number(stat.slice(stat.lastIndexOf(')') + 2).split(' ')[1]));
    } catch {}
  }
  return parent;
}

/** The Chromium using `profile` (matched by its unique profile path) and all its child
 *  processes (renderers, the audio service). */
function browserPids(profile) {
  const parent = parents();
  const tree = new Set();
  for (const pid of parent.keys()) {
    try {
      if (readFileSync(`/proc/${pid}/cmdline`, 'utf8').includes(`--user-data-dir=${profile}`)) tree.add(pid);
    } catch {}
  }
  let grew = true;
  while (grew) {
    grew = false;
    for (const [pid, ppid] of parent) if (tree.has(ppid) && !tree.has(pid)) (tree.add(pid), (grew = true));
  }
  return [...tree];
}

/** Streams the test browser holds on the real (session) audio server: must stay empty. */
function realServerStreams(profile) {
  const env = { ...process.env, LC_ALL: 'C' };
  delete env.PULSE_SERVER;
  const text = execFileSync('pactl', ['list', 'sink-inputs', 'source-outputs'], { encoding: 'utf8', env });
  const pids = new Set(browserPids(profile).map(String));
  return [...text.matchAll(/application\.process\.id = "(\d+)"/g)].map((m) => m[1]).filter((pid) => pids.has(pid));
}

/** SIGKILL the renderer that runs the extension (its service worker and recorder page). */
function killExtensionProcess(b) {
  const killed = [];
  for (const pid of browserPids(b.profile)) {
    let cmd = '';
    try {
      cmd = readFileSync(`/proc/${pid}/cmdline`, 'utf8');
    } catch {
      continue;
    }
    if (cmd.includes('--type=renderer') && cmd.includes('--extension-process')) {
      try {
        process.kill(pid, 'SIGKILL');
        killed.push(pid);
      } catch {}
    }
  }
  return killed;
}

function killBrowser(b) {
  const pids = browserPids(b.profile);
  for (const pid of pids) {
    try {
      process.kill(pid, 'SIGKILL');
    } catch {}
  }
  return pids.length;
}

// ---- daemon helpers ----
async function api(path, init) {
  return (await daemon.api(path, init)).json();
}

async function session(id) {
  const res = await fetch(`http://127.0.0.1:${PORT}/api/live/sessions/${id}`, { headers: { Authorization: `Bearer ${daemon.token}` } });
  return res.ok ? res.json() : null;
}

async function finalized(id, timeout) {
  return waitFor(async () => {
    const s = await session(id);
    return s?.meta?.status === 'finalized' ? s : null;
  }, { timeout, every: 500, what: `session ${id} saved` });
}

/** The meeting once its prerecorded transcription is done (or kept the live one). */
async function transcribed(id) {
  return waitFor(async () => {
    const m = await api(`/api/meetings/${id}`);
    return ['summarizing', 'completed', 'publishing'].includes(m.status) && m.transcript_json ? m : null;
  }, { timeout: 180000, every: 1000, what: `meeting ${id} transcribed` });
}

async function download(id, format) {
  const res = await daemon.api(`/api/meetings/${id}/transcript?format=${format}`);
  return res.text();
}

function paragraphs(txt) {
  return txt
    .split('\n')
    .map((l) => l.match(/^\[(\d+(?::\d\d)+)\] ([^:]+): (.*)$/))
    .filter(Boolean)
    .map((m) => ({ at: m[1], who: m[2], text: m[3] }));
}

/** Check one saved meeting: channels, duration, transcript lines expected in it, speaker labels. */
async function verifyMeeting(id, { lines, minSec, maxSec, name }) {
  const m = await transcribed(id);
  const refinedLog = daemon.logs.map((f) => readFileSync(f, 'utf8')).join('\n');
  const fellBack = refinedLog.split('\n').some((l) => l.includes(id) && l.includes('prerecorded transcription failed'));
  check('the prerecorded nova-3 pass replaced the live transcript (no fallback)', !fellBack);
  const sec = (m.duration_ms || 0) / 1000;
  check(`recording kept: ${minSec}-${maxSec} s`, sec >= minSec && sec <= maxSec, `${sec.toFixed(1)} s`);
  const ch = execFileSync('soxi', ['-c', m.audio_path]).toString().trim();
  const [me, them] = channelRms(m.audio_path, 2);
  check('2-channel FLAC: mic left, meeting tab right, both with signal', ch === '2' && me > 0.005 && them > 0.005, `${m.audio_path} L=${me.toFixed(3)} R=${them.toFixed(3)}`);
  const md = await download(id, 'md');
  const txt = await download(id, 'txt');
  writeFileSync(join(work, `${name}.md`), md);
  writeFileSync(join(work, `${name}.txt`), txt);
  console.log(`\n----- ${name}.txt -----\n${txt}-----\n`);
  check('header has title, date, duration and participants', /^Quarterly planning - Meet\n=+\nDate: .+\nDuration: .+\nParticipants: Chris/m.test(txt), txt.split('\n').slice(0, 6).join(' | '));
  check('markdown export has the same header and named, timestamped paragraphs', /^# Quarterly planning - Meet\n\n- \*\*Date:\*\* .+\n- \*\*Duration:\*\* .+\n- \*\*Participants:\*\* Chris/.test(md) && /\n\*\*\[\d\d:\d\d\] Chris:\*\* /.test(md));
  const paras = paragraphs(txt);
  const whoSaid = (i) => [...new Set(paras.filter((p) => lineOf(i).test(p.text)).map((p) => p.who))];
  const timesSaid = (i) => paras.reduce((n, p) => n + (p.text.match(new RegExp(KEY[i], 'gi')) || []).length, 0);
  const labelOf = {};
  for (const i of lines) {
    const who = whoSaid(i);
    labelOf[i] = who;
    check(`line ${i + 1} (${script[i].who}) is in the transcript once`, who.length === 1 && timesSaid(i) === 1, `${who.join('/') || 'missing'}, ${timesSaid(i)}x: ${script[i].text.slice(0, 50)}`);
  }
  const by = (who) => lines.filter((i) => script[i].who === who).map((i) => labelOf[i][0]).filter(Boolean);
  const mine = by('me');
  const dana = by('dana');
  const lee = by('lee');
  if (mine.length) check('every line from the microphone is "Chris"', mine.every((l) => l === 'Chris'), mine.join(', '));
  if (dana.length || lee.length) check('no tab line is attributed to Chris', [...dana, ...lee].every((l) => l !== 'Chris'), [...dana, ...lee].join(', '));
  if (dana.length > 1) check('Dana keeps one label through the meeting', new Set(dana).size === 1, dana.join(', '));
  if (lee.length > 1) check('Lee keeps one label through the meeting', new Set(lee).size === 1, lee.join(', '));
  if (dana.length && lee.length) {
    // Deepgram's diarizer is a model: with these voices (amy and ryan) it tells them apart; with
    // two similar synthetic voices it can merge them. E2E_LOOSE_DIARIZATION=1 only reports it.
    const apart = !dana.some((l) => lee.includes(l));
    const detail = `Dana=${[...new Set(dana)]} Lee=${[...new Set(lee)]}`;
    if (process.env.E2E_LOOSE_DIARIZATION !== '1') check('Dana and Lee are told apart', apart, detail);
    else console.log(`INFO [${scenario}] Dana and Lee told apart by diarization: ${apart ? 'yes' : 'no'} - ${detail}`);
  }
  return { meeting: m, txt, md };
}

async function expectExtensionSaved(b, id, what) {
  const s = await waitFor(async () => {
    const st = await storage(b);
    return !st.activeSession && st.lastSession?.id === id ? st : null;
  }, { timeout: 60000, every: 500, what });
  check('the extension shows the recording as saved and holds no active recording', s.lastSession.state === 'saved', JSON.stringify(s.lastSession).slice(0, 160));
  check('the recorder page (and with it the microphone and tab streams) is closed', !(await offscreenOpen(b)));
}

async function freshBrowser(name) {
  const b = await launch(profileDir(name));
  await grantMic(b);
  return b;
}

// ---- scenarios ----
const run = {
  async normal() {
    const b = await freshBrowser('normal');
    try {
      const rec = await startMeeting(b);
      await sleep((AUDIO_SEC + 1.5) * 1000);
      const reply = await send(b, { type: 'stop' });
      check('Stop is accepted', reply?.ok, JSON.stringify(reply));
      await finalized(rec.id, 90000);
      await expectExtensionSaved(b, rec.id, 'extension saved after Stop');
      const out = await verifyMeeting(rec.id, { lines: [0, 1, 2, 3, 4, 5, 6, 7, 8, 9], minSec: AUDIO_SEC - 2, maxSec: AUDIO_SEC + 8, name: 'normal' });
      const viaLive = await (await daemon.api(`/api/live/sessions/${rec.id}/transcript?format=txt`)).text();
      check("the extension's download serves the same final transcript", viaLive === out.txt);
    } finally {
      await b.ctx.close().catch(() => {});
    }
  },

  async tabclose() {
    const b = await freshBrowser('tabclose');
    try {
      const rec = await startMeeting(b);
      await sleep(20000);
      await rec.meet.close();
      const t0 = Date.now();
      await finalized(rec.id, 60000);
      check('closing the meeting tab saves the meeting by itself', true, `saved ${((Date.now() - t0) / 1000).toFixed(1)} s after the tab closed`);
      await expectExtensionSaved(b, rec.id, 'extension saved after the tab closed');
      await verifyMeeting(rec.id, { lines: [0, 1], minSec: 17, maxSec: 24, name: 'tabclose' });
    } finally {
      await b.ctx.close().catch(() => {});
    }
  },

  async crash() {
    const b = await freshBrowser('crash');
    const rec = await startMeeting(b);
    await sleep(20000);
    const n = killBrowser(b);
    check('browser killed with SIGKILL mid-meeting', n > 0, `${n} processes`);
    const t0 = Date.now();
    await finalized(rec.id, (ABANDON_SECS + 40) * 1000);
    check(`the daemon saves the abandoned meeting by itself (after ${ABANDON_SECS} s without audio)`, true, `${((Date.now() - t0) / 1000).toFixed(1)} s after the kill`);
    await verifyMeeting(rec.id, { lines: [0, 1], minSec: 17, maxSec: 23, name: 'crash' });
    await b.ctx.close().catch(() => {});
  },

  async relaunch() {
    const first = await freshBrowser('relaunch');
    const rec = await startMeeting(first);
    await sleep(20000);
    const held = (await session(rec.id)).frames;
    killBrowser(first);
    await first.ctx.close().catch(() => {});
    await sleep(3000);
    const b = await launch(first.profile);
    try {
      const st = await waitFor(async () => {
        const s = await storage(b);
        return s.activeSession?.state === 'interrupted' || s.lastSession?.id === rec.id ? s : null;
      }, { timeout: 20000, what: 'recovery after relaunch' });
      check('after the relaunch the extension picks the recording up (interrupted)', true, st.activeSession?.state || st.lastSession?.state);
      await finalized(rec.id, (ABANDON_SECS + 40) * 1000);
      await expectExtensionSaved(b, rec.id, 'extension saved after relaunch');
      const s = await session(rec.id);
      check('the daemon has at least the audio it held at the crash', s.frames >= held, `${held} frames at the kill, ${s.frames} saved`);
      await verifyMeeting(rec.id, { lines: [0, 1], minSec: 17, maxSec: 23, name: 'relaunch' });
    } finally {
      await b.ctx.close().catch(() => {});
    }
  },

  async extcrash() {
    // The extension crashes: its renderer process (service worker, recorder page) is killed. Chrome
    // does not restart a crashed extension by itself, so the daemon must save the meeting.
    const b = await freshBrowser('extcrash');
    try {
      const rec = await startMeeting(b);
      await sleep(20000);
      const killed = killExtensionProcess(b);
      check('the extension process is killed with SIGKILL mid-meeting', killed.length > 0, `pids ${killed.join(', ')}`);
      const t0 = Date.now();
      await finalized(rec.id, (ABANDON_SECS + 40) * 1000);
      check(`the daemon saves the meeting by itself (after ${ABANDON_SECS} s without audio)`, true, `${((Date.now() - t0) / 1000).toFixed(1)} s after the crash`);
      const left = realServerStreams(b.profile);
      check('the crashed recorder holds no stream on the real audio server', left.length === 0);
      await verifyMeeting(rec.id, { lines: [0, 1], minSec: 17, maxSec: 23, name: 'extcrash' });
    } finally {
      await b.ctx.close().catch(() => {});
    }
  },

  async daemon() {
    const b = await freshBrowser('daemon');
    try {
      const rec = await startMeeting(b);
      await sleep(15000);
      await daemon.stop('SIGKILL');
      check('daemon killed with SIGKILL mid-meeting', true);
      await sleep(4000);
      await daemon.start();
      await sleep((AUDIO_SEC - 19 + 1.5) * 1000);
      const reply = await send(b, { type: 'stop' });
      check('Stop is accepted after the daemon came back', reply?.ok, JSON.stringify(reply));
      await finalized(rec.id, 120000);
      await expectExtensionSaved(b, rec.id, 'extension saved after daemon restart');
      await verifyMeeting(rec.id, { lines: [0, 1, 2, 3, 4, 5, 6, 7, 8, 9], minSec: AUDIO_SEC - 2, maxSec: AUDIO_SEC + 10, name: 'daemon' });
    } finally {
      await b.ctx.close().catch(() => {});
    }
  },
};

async function main() {
  if (!existsSync(bin)) throw new Error(`${bin} not built: run cargo build -p vx-app`);
  execFileSync('node', [join(extRoot, 'scripts/build.mjs')], { stdio: 'ignore' });
  await daemon.start();
  const res = await fetch(`http://127.0.0.1:${PORT}/api/settings`, {
    method: 'POST',
    headers: { Authorization: `Bearer ${daemon.token}`, 'content-type': 'application/json' },
    body: JSON.stringify({ host_name: 'Chris' }),
  });
  if (!res.ok) throw new Error(`setting the host name failed: HTTP ${res.status}`);
  for (const name of SCENARIOS) {
    scenario = name;
    if (!run[name]) throw new Error(`unknown scenario ${name}`);
    console.log(`\n===== ${name} =====`);
    try {
      await run[name]();
    } catch (err) {
      check('scenario ran to the end', false, err.stack || String(err));
    }
  }
}

main()
  .catch((err) => check('run', false, err.stack || String(err)))
  .finally(async () => {
    for (const p of players) p.kill('SIGKILL');
    await daemon.stop();
    web.close();
    writeFileSync(join(work, 'meeting-browser-results.json'), JSON.stringify(results, null, 2));
    const failed = results.filter((c) => !c.ok);
    console.log(`\n${results.length - failed.length}/${results.length} checks passed; artifacts: ${work}`);
    for (const f of failed) console.log(`  FAILED [${f.scenario}] ${f.name}: ${f.detail.slice(0, 300)}`);
    process.exit(failed.length ? 1 : 0);
  });
