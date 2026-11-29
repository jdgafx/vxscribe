// "Think out loud" and "any tab", end to end in a real browser: Playwright Chromium with the
// extension, the private audio server's microphone playing a rambling 2-minute TTS monologue
// (make-think-audio.sh), this checkout's daemon on its own port and folders, Deepgram (live,
// then the prerecorded nova-3 pass) and the notes model (E2E_LLM, default the local `claude`
// command, which is what the real daemon is set to).
//
//   test/e2e/private-audio.sh node test/e2e/think-browser.mjs
//   SCENARIOS=think test/e2e/private-audio.sh node test/e2e/think-browser.mjs
//
// Scenarios:
//   think    popup "Think out loud" button, the whole monologue, popup Stop: mono FLAC, the
//            prerecorded pass, a write-up with the decision, to-dos, coding tasks (with their
//            projects) and the open question; the meeting folder has the four files.
//   crash    Think out loud, the browser SIGKILLed after 50 s and never reopened: the daemon
//            saves the session by itself and writes up what was said.
//   anytab   "Record this tab" on a plain local page (not a meeting site) playing TTS speech:
//            the tab's audio is recorded and transcribed.
// Nothing is mocked. Always run through private-audio.sh (no real audio device is touched).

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
const PORT = Number(process.env.E2E_PORT || 47871);
const ABANDON_SECS = 15;
const bin = process.env.VXSCRIBE_BIN || join(repo, 'target/debug/vxscribe');
const work = process.env.E2E_WORKDIR ? resolve(process.env.E2E_WORKDIR) : mkdtempSync(join(tmpdir(), 'vxscribe-think-browser-'));
const [llmVendor, llmModel] = (process.env.E2E_LLM || 'local_cli:claude').split(/:(.*)/s);
const ALL = ['think', 'crash', 'anytab'];
const SCENARIOS = (process.env.SCENARIOS || ALL.join(',')).split(',').map((s) => s.trim()).filter(Boolean);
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
daemon.env.VXSCRIBE_LIVE_ABANDON_SECS = String(ABANDON_SECS);
const chromeEnv = { ...process.env, ...daemon.dirs };
const meetingsRoot = join(daemon.dirs.XDG_DATA_HOME, 'universal-vxscribe', 'meetings');

// ---- fixtures ----
const audioDir = join(work, 'audio');
if (!existsSync(join(audioDir, 'think.wav'))) execFileSync(join(here, 'make-think-audio.sh'), [audioDir], { stdio: 'inherit' });
const THINK_SEC = Number(execFileSync('soxi', ['-D', join(audioDir, 'think.wav')]).toString().trim());
// The tab for "anytab": a plain local page, nothing like a meeting site, playing a TTS clip.
const TAB_TEXT = 'This is a recording of a podcast episode about sourdough bread. Today we talk about hydration levels and the overnight proof.';
if (!existsSync(join(audioDir, 'podcast.wav'))) {
  const raw = join(audioDir, 'podcast.raw.wav');
  execFileSync('bash', ['-c', `echo "$1" | "$2" -m "$3" -f "$4" >/dev/null 2>&1`, '_', TAB_TEXT, process.env.PIPER || join(homedir(), '.local/bin/piper'), process.env.PIPER_VOICE || join(homedir(), '.local/share/piper-voices/en_US-amy-medium.onnx'), raw]);
  execFileSync('sox', [raw, '-r', '48000', '-c', '1', '-b', '16', join(audioDir, 'podcast.wav'), 'norm', '-3', 'pad', '0.5', '1.5']);
}
const TAB_SEC = Number(execFileSync('soxi', ['-D', join(audioDir, 'podcast.wav')]).toString().trim());
const page = `<!doctype html><title>Sourdough podcast - local player</title><h1>Episode 12</h1><audio id="a" src="podcast.wav" preload="auto"></audio>`;
const web = createServer((req, res) => {
  if (req.url.startsWith('/podcast.wav')) {
    res.writeHead(200, { 'content-type': 'audio/wav' });
    return res.end(readFileSync(join(audioDir, 'podcast.wav')));
  }
  res.writeHead(200, { 'content-type': 'text/html' });
  res.end(page);
});
await new Promise((r) => web.listen(0, '127.0.0.1', r));
const PAGE_URL = `http://127.0.0.1:${web.address().port}/player`;

// ---- browser ----
function profileDir(name) {
  const dir = mkdtempSync(join(work, `profile-${name}-`));
  mkdirSync(join(dir, 'NativeMessagingHosts'), { recursive: true });
  execFileSync(bin, ['install-extension-host', '--dir', join(dir, 'NativeMessagingHosts')], { env: daemon.env, stdio: 'ignore' });
  // The microphone grant Chrome keeps once a person allows it (as ui-flow.mjs does): the
  // auto-accept flag answers the prompt but saves nothing, and the popup checks the saved grant.
  mkdirSync(join(dir, 'Default'), { recursive: true });
  writeFileSync(
    join(dir, 'Default/Preferences'),
    JSON.stringify({ profile: { content_settings: { exceptions: { media_stream_mic: { [`chrome-extension://${EXT_ID}/,*`]: { setting: 1, last_modified: '13370000000000000' } } } } } }),
  );
  return dir;
}

async function launch(profile) {
  const dist = join(extRoot, 'dist');
  const ctx = await chromium.launchPersistentContext(profile, {
    channel: 'chromium',
    headless: true,
    ignoreDefaultArgs: ['--mute-audio'],
    env: chromeEnv,
    args: [
      `--disable-extensions-except=${dist}`,
      `--load-extension=${dist}`,
      `--allowlisted-extension-id=${EXT_ID}`,
      '--auto-accept-camera-and-microphone-capture',
      '--autoplay-policy=no-user-gesture-required',
    ],
  });
  const sw = ctx.serviceWorkers().find((w) => w.url().includes(EXT_ID)) || (await ctx.waitForEvent('serviceworker', { timeout: 15000 }));
  return { ctx, sw, profile };
}

async function popup(b) {
  const p = b.ctx.pages().find((x) => x.url().startsWith(`chrome-extension://${EXT_ID}/popup.html`)) || (await b.ctx.newPage());
  if (!p.url().startsWith(`chrome-extension://${EXT_ID}/popup.html`)) await p.goto(`chrome-extension://${EXT_ID}/popup.html`);
  return p;
}
const storage = (b) => popup(b).then((p) => p.evaluate(() => chrome.storage.local.get(['activeSession', 'lastSession'])));

/** Click "Think out loud" in the popup and wait for the session (the popup's error if not). */
async function startThink(b) {
  const p = await popup(b);
  await p.waitForSelector('#start-think');
  // The popup re-renders every 700 ms; a DOM click (as ui-flow.mjs does) cannot land on a stale node.
  await p.evaluate(() => document.getElementById('start-think').click());
  try {
    return await waitFor(async () => {
      const s = await storage(b);
      return s.activeSession?.mode === 'think' ? s : null;
    }, { what: 'think session started' });
  } catch (err) {
    const perm = await p.evaluate(async () => (await navigator.permissions.query({ name: 'microphone' })).state).catch((e) => e.message);
    const why = await b.sw.evaluate(async () => (await chrome.storage.session.get('errors')).errors).catch(() => null);
    throw new Error(`${err.message}; popup says: ${await p.textContent('#app').catch(() => '?')}; mic ${perm}; pages ${b.ctx.pages().map((x) => x.url()).join(' ')}; ${JSON.stringify(why)}`);
  }
}

async function freshBrowser(name) {
  const b = await launch(profileDir(name));
  const p = await b.ctx.newPage();
  await p.goto(`chrome-extension://${EXT_ID}/permission.html`);
  await p.click('#allow');
  await waitFor(() => p.evaluate(() => document.body.dataset.granted === 'true'), { what: 'microphone grant' });
  await p.close();
  return b;
}

function browserPids(profile) {
  const parent = new Map();
  for (const d of readdirSync('/proc')) {
    if (!/^\d+$/.test(d)) continue;
    try {
      const stat = readFileSync(`/proc/${d}/stat`, 'utf8');
      parent.set(Number(d), Number(stat.slice(stat.lastIndexOf(')') + 2).split(' ')[1]));
    } catch {}
  }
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

function realServerStreams(profile) {
  const env = { ...process.env, LC_ALL: 'C' };
  delete env.PULSE_SERVER;
  const text = execFileSync('pactl', ['list', 'sink-inputs', 'source-outputs'], { encoding: 'utf8', env });
  const pids = new Set(browserPids(profile).map(String));
  return [...text.matchAll(/application\.process\.id = "(\d+)"/g)].map((m) => m[1]).filter((pid) => pids.has(pid));
}

function playMic(file, seconds) {
  const args = ['--device=vxmic', file];
  const p = spawn('paplay', args, { env: { PATH: process.env.PATH, HOME: process.env.HOME, PULSE_SERVER: process.env.VX_PRIVATE_PULSE }, stdio: 'ignore' });
  players.add(p);
  p.on('exit', () => players.delete(p));
  if (seconds) setTimeout(() => p.kill('SIGKILL'), seconds * 1000);
  return p;
}

// ---- daemon ----
const api = async (path, init) => (await daemon.api(path, init)).json();
async function session(id) {
  const res = await fetch(`http://127.0.0.1:${PORT}/api/live/sessions/${id}`, { headers: { Authorization: `Bearer ${daemon.token}` } });
  return res.ok ? res.json() : null;
}
const finalized = (id, timeout) =>
  waitFor(async () => ((await session(id))?.meta?.status === 'finalized' ? true : null), { timeout, every: 500, what: `session ${id} saved` });
const settled = (id, timeout = 600000) =>
  waitFor(async () => {
    const m = await api(`/api/meetings/${id}`);
    return ['completed', 'failed', 'no_speech'].includes(m.status) ? m : null;
  }, { timeout, every: 2000, what: `meeting ${id} finished` });

/** Common checks for a saved think-out-loud session; returns the write-up. */
async function verifyThink(id, { minSec, maxSec, name }) {
  const m = await settled(id);
  check('the session finished (transcript and write-up filed)', m.status === 'completed', `${m.status}: ${m.error_message || ''}`);
  check('it is filed as Think out loud from the browser', m.source === 'chrome-extension:think', m.source);
  const logs = daemon.logs.map((f) => readFileSync(f, 'utf8')).join('\n');
  check('the prerecorded nova-3 pass replaced the live transcript (no fallback)', !logs.split('\n').some((l) => l.includes(id) && l.includes('prerecorded transcription failed')));
  const sec = (m.duration_ms || 0) / 1000;
  check(`recording kept: ${minSec}-${maxSec} s`, sec >= minSec && sec <= maxSec, `${sec.toFixed(1)} s`);
  const ch = execFileSync('soxi', ['-c', m.audio_path]).toString().trim();
  const [rms] = channelRms(m.audio_path, 1);
  check('mono FLAC (microphone only) with signal', ch === '1' && rms > 0.003, `${ch} ch, rms ${rms.toFixed(4)}`);
  const dir = join(meetingsRoot, m.folder_name || '-');
  const files = ['01_Summary_and_Notes.md', '02_Transcript.md', '03_Transcript.json', '04_Recording.flac'];
  check('the meeting folder has the write-up, transcript, JSON and recording', files.every((f) => existsSync(join(dir, f))), dir);
  const writeup = existsSync(join(dir, files[0])) ? readFileSync(join(dir, files[0]), 'utf8') : '';
  const transcript = existsSync(join(dir, files[1])) ? readFileSync(join(dir, files[1]), 'utf8') : '';
  writeFileSync(join(work, `${name}-writeup.md`), writeup);
  writeFileSync(join(work, `${name}-transcript.md`), transcript);
  console.log(`\n----- ${name}: 01_Summary_and_Notes.md -----\n${writeup}\n----- ${name}: 02_Transcript.md -----\n${transcript}-----\n`);
  check('the transcript header says Think out loud (browser microphone) and names one speaker, Chris', /Think out loud \(browser microphone\)/.test(transcript) && /\*\*Participants:\*\* Chris\n/.test(transcript), transcript.split('\n').slice(0, 7).join(' | '));
  check('the write-up has its type and every section', ['**Type:** Think out loud', '## Summary', '## Key ideas', '## Decisions', '## To-dos', '## Open questions', '## Coding tasks'].every((h) => writeup.includes(h)));
  check('the library shows the write-up title, not "Think out loud"', m.title && !/^Think out loud/.test(m.title), m.title);
  return { m, writeup, transcript };
}

/** The body of one `## heading` section of the write-up. */
const section = (md, heading) => (md.split(`\n## ${heading}\n`)[1] || '').split('\n## ')[0];

const run = {
  async think() {
    const b = await freshBrowser('think');
    try {
      const st = await startThink(b);
      const p = await popup(b);
      check('the popup button starts a Think out loud session', true, st.activeSession.title);
      await waitFor(() => p.locator('#rec-light').isVisible(), { what: 'recording light' });
      check('the recording light is on and the popup says Think out loud', await p.locator('#title').innerText().then((t) => t.startsWith('Think out loud')));
      playMic(join(audioDir, 'think.wav'));
      await sleep(1500);
      check('the browser records only from the private audio server', realServerStreams(b.profile).length === 0);
      await sleep((THINK_SEC + 1) * 1000);
      await p.evaluate(() => document.getElementById('stop').click());
      const id = st.activeSession.id;
      await finalized(id, 120000);
      const { writeup } = await verifyThink(id, { minSec: THINK_SEC - 3, maxSec: THINK_SEC + 10, name: 'think' });
      const decisions = section(writeup, 'Decisions');
      check('decision captured: the installable web app, not native', /web app/i.test(decisions) && !/^- .*native.*(decided|going with)/im.test(decisions), decisions.trim());
      check('the decision is written once (repeats merged)', (decisions.match(/web app/gi) || []).length <= 2 && decisions.trim().split('\n').filter((l) => /web app/i.test(l)).length === 1, decisions.trim());
      const todos = section(writeup, 'To-dos');
      check('to-do: call the dentist on Monday, as a checkbox, once', /^- \[ \] .*dentist.*monday/im.test(todos) && (todos.match(/dentist/gi) || []).length === 1, todos.trim());
      check('to-do: buy a second external drive', /^- \[ \] .*(second|another).*drive/im.test(todos), todos.trim());
      const coding = section(writeup, 'Coding tasks');
      check('coding task: share target, in vxscribe', /^- \[ \] \*\*vx ?scribe[^*]*:\*\* .*share target/im.test(coding), coding.trim());
      check('coding task: login redirect bug, in goldengoose', /^- \[ \] \*\*golden ?goose[^*]*:\*\* .*(login|sign.?in).*(redirect|loop)/im.test(coding), coding.trim());
      check('open question: does recording continue with the screen off', /screen/i.test(section(writeup, 'Open questions')), section(writeup, 'Open questions').trim());
      check('key ideas cover the photo backups', /backup/i.test(section(writeup, 'Key ideas')));
      check('nothing invented: no project or tool that was not said', !/\b(github|jira|trello|slack|notion|ios|iphone)\b/i.test(writeup.split('\n---\n')[0]));
      check('the recorder page is closed after Stop', !(await b.sw.evaluate(async () => (await chrome.runtime.getContexts({ contextTypes: ['OFFSCREEN_DOCUMENT'] })).length > 0)));
    } finally {
      await b.ctx.close().catch(() => {});
    }
  },

  async crash() {
    const b = await freshBrowser('crash');
    const st = await startThink(b);
    playMic(join(audioDir, 'think.wav'), 52);
    await sleep(50000);
    const pids = browserPids(b.profile);
    for (const pid of pids) {
      try {
        process.kill(pid, 'SIGKILL');
      } catch {}
    }
    check('browser SIGKILLed 50 s into the session', pids.length > 0, `${pids.length} processes`);
    const t0 = Date.now();
    await finalized(st.activeSession.id, (ABANDON_SECS + 40) * 1000);
    check(`the daemon saves the abandoned think session by itself (after ${ABANDON_SECS} s without audio)`, true, `${((Date.now() - t0) / 1000).toFixed(1)} s after the kill`);
    const { writeup } = await verifyThink(st.activeSession.id, { minSec: 45, maxSec: 52, name: 'crash' });
    check('the write-up covers what was said before the crash (photo backups, the phone app)', /backup/i.test(writeup) && /phone/i.test(writeup));
    await b.ctx.close().catch(() => {});
  },

  async anytab() {
    const b = await freshBrowser('anytab');
    try {
      const tab = await b.ctx.newPage();
      await tab.goto(PAGE_URL);
      const target = await b.sw.evaluate(async (url) => {
        const [t] = await chrome.tabs.query({ url: 'http://127.0.0.1/*' });
        if (!t || !t.url.startsWith(url)) return { error: `tab not found (${t?.url})` };
        const streamId = await chrome.tabCapture.getMediaStreamId({ targetTabId: t.id });
        return { streamId, tab: { id: t.id, title: t.title, url: t.url } };
      }, PAGE_URL);
      if (target.error) throw new Error(target.error);
      const p = await popup(b);
      const reply = await p.evaluate((t) => chrome.runtime.sendMessage({ type: 'start', mode: 'meeting', ...t }), target);
      check('tab recording starts on a plain local page (not a meeting site)', reply?.ok, reply?.error || target.tab.title);
      await tab.evaluate(() => document.getElementById('a').play());
      await sleep((TAB_SEC + 2) * 1000);
      await p.evaluate(() => chrome.runtime.sendMessage({ type: 'stop' }));
      const id = reply.session.id;
      await finalized(id, 90000);
      const m = await waitFor(async () => {
        const x = await api(`/api/meetings/${id}`);
        return x.transcript_json && ['summarizing', 'completed', 'publishing', 'failed'].includes(x.status) ? x : null;
      }, { timeout: 180000, every: 1000, what: 'tab recording transcribed' });
      const [, tabRms] = channelRms(m.audio_path, 2);
      check("the tab's audio is in the recording (right channel)", tabRms > 0.005, `R=${tabRms.toFixed(4)}`);
      const txt = await (await daemon.api(`/api/meetings/${id}/transcript?format=txt`)).text();
      writeFileSync(join(work, 'anytab.txt'), txt);
      check("the tab's speech is transcribed", /sourdough/i.test(txt) && /hydration/i.test(txt), txt.split('\n').slice(-4).join(' | '));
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
  console.log(`notes model: ${llmVendor} ${llmModel}; monologue ${THINK_SEC.toFixed(1)} s`);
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
    writeFileSync(join(work, 'think-browser-results.json'), JSON.stringify(results, null, 2));
    const failed = results.filter((c) => !c.ok);
    console.log(`\n${results.length - failed.length}/${results.length} checks passed; artifacts: ${work}`);
    for (const f of failed) console.log(`  FAILED [${f.scenario}] ${f.name}: ${f.detail.slice(0, 300)}`);
    process.exit(failed.length ? 1 : 0);
  });
