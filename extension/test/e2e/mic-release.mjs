// Real-machine check that VX Scribe holds the microphone only while recording.
//
//   node test/e2e/mic-release.mjs        (needs: cargo build -p vx-app, PipeWire/PulseAudio, pactl)
//
// Nothing is faked: the real microphone, the real audio server and `pactl list source-outputs`.
// Streams are matched by the owning process id, so the running vxscribe.service, the user's own
// Chrome and any other app (a voice call, dictation) are never counted and never touched.
//  1. Daemon: this checkout's `vxscribe serve` on its own port and folders, auto-detect off. Idle,
//     it holds no capture stream; on Record it opens them; on Stop every one is gone and the
//     audio is saved.
//  2. Extension: Playwright Chromium with the extension, real microphone. Idle: no stream. Dictate
//     a few seconds and Stop: no stream left, the offscreen recorder closed, the audio saved. A
//     start that fails after the mic opened (meeting mode with a bad tab stream id) leaves no
//     stream and no recorder page. Stop pressed while the mic is still opening: the start does
//     not fail, the mic is closed again, the light is off and the session is saved. Closing the
//     recorder page mid-recording releases the mic.
//  3. Every other application's source-output that existed before is still there after.
// Exit 0 = all held. The daemon's logs go to the work folder.

import { createRequire } from 'node:module';
import { execFileSync } from 'node:child_process';
import { mkdirSync, mkdtempSync, readFileSync, readdirSync, existsSync } from 'node:fs';
import { join, dirname, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { tmpdir, homedir } from 'node:os';
import { TestDaemon, waitFor, sleep } from './test-daemon.mjs';

const here = dirname(fileURLToPath(import.meta.url));
const extRoot = resolve(here, '../..');
const repo = resolve(extRoot, '..');
const require = createRequire(process.env.PLAYWRIGHT_FROM || join(homedir(), 'dev/user-checks/package.json'));
const EXT_ID = 'ceoaaengebmlofhfbgihcbcpbpjoemak';
const PORT = Number(process.env.E2E_PORT || 47833);
const bin = process.env.VXSCRIBE_BIN || join(repo, 'target/debug/vxscribe');
const work = process.env.E2E_WORKDIR ? resolve(process.env.E2E_WORKDIR) : mkdtempSync(join(tmpdir(), 'vxscribe-mic-release-'));
const SKIP_EXTENSION = process.env.MIC_CHECK_DAEMON_ONLY === '1';
let failures = 0;

function check(name, ok, detail = '') {
  if (!ok) failures += 1;
  console.log(`${ok ? 'PASS' : 'FAIL'} ${name}${detail ? ` - ${detail}` : ''}`);
  return ok;
}

/** Every source-output on the audio server: { id, app, pid, binary, source }. */
export function sourceOutputs() {
  const text = execFileSync('pactl', ['list', 'source-outputs'], { encoding: 'utf8', env: { ...process.env, LC_ALL: 'C' } });
  return text
    .split(/^Source Output #/m)
    .slice(1)
    .map((block) => {
      const prop = (k) => block.match(new RegExp(`^\\s*${k.replace('.', '\\.')} = "([^"]*)"`, 'm'))?.[1] ?? null;
      return {
        id: Number(block.match(/^(\d+)/)[1]),
        source: Number(block.match(/^\s*Source: (\d+)/m)?.[1]),
        app: prop('application.name'),
        pid: Number(prop('application.process.id')) || null,
        binary: prop('application.process.binary'),
      };
    });
}

const fmt = (list) => list.map((s) => `#${s.id} ${s.app} pid=${s.pid}`).join(', ') || 'none';

/** A process and all its descendants (Chromium's capture runs in a child audio-service process). */
function processTree(root) {
  const parent = new Map();
  for (const d of readdirSync('/proc')) {
    if (!/^\d+$/.test(d)) continue;
    try {
      const stat = readFileSync(`/proc/${d}/stat`, 'utf8');
      parent.set(Number(d), Number(stat.slice(stat.lastIndexOf(')') + 2).split(' ')[1]));
    } catch {}
  }
  const tree = new Set([root]);
  let grew = true;
  while (grew) {
    grew = false;
    for (const [pid, ppid] of parent) if (tree.has(ppid) && !tree.has(pid)) (tree.add(pid), (grew = true));
  }
  return tree;
}

/** Pid of the Chromium browser process started with this profile folder. */
function browserPid(profile) {
  for (const d of readdirSync('/proc')) {
    if (!/^\d+$/.test(d)) continue;
    try {
      // The browser process rewrites its argv into one string, so match on substrings.
      const cmd = readFileSync(`/proc/${d}/cmdline`, 'utf8');
      if (cmd.includes(`--user-data-dir=${profile}`) && !cmd.includes('--type=')) return Number(d);
    } catch {}
  }
  return null;
}

const ownedBy = (pids) => sourceOutputs().filter((s) => s.pid && pids.has(s.pid));

async function daemonPart(daemon, api) {
  const pid = daemon.proc.pid;
  await sleep(6000); // longer than an auto-detect poll: an idle daemon must not open anything
  check('idle daemon holds no capture stream', ownedBy(new Set([pid])).length === 0, fmt(ownedBy(new Set([pid]))));

  const { session_id } = await (await api('/api/record/start', { method: 'POST' })).json();
  await sleep(3000);
  const recording = ownedBy(new Set([pid]));
  check('on Record the daemon opens its mic and monitor streams', recording.length >= 1, fmt(recording));

  const meeting = await (await api('/api/record/stop', { method: 'POST' })).json();
  const left = await waitFor(() => ownedBy(new Set([pid])).length === 0 && [], { timeout: 5000, what: 'daemon streams to close' }).catch(() => ownedBy(new Set([pid])));
  check('on Stop every daemon capture stream is gone', left.length === 0, fmt(left));
  const secs = existsSync(meeting.audio_path || '')
    ? Number(execFileSync('ffprobe', ['-v', 'error', '-show_entries', 'format=duration', '-of', 'csv=p=0', meeting.audio_path]).toString())
    : 0;
  check('...and the recording was saved', meeting.id === session_id && meeting.status === 'captured' && secs >= 2.5, `${meeting.status} ${secs.toFixed(1)} s`);
}

async function extensionPart(daemon) {
  const { chromium } = require('playwright');
  execFileSync('node', [join(extRoot, 'scripts/build.mjs')], { stdio: 'inherit' });
  const dist = join(extRoot, 'dist');
  const profile = join(work, 'chromium-profile');
  mkdirSync(join(profile, 'NativeMessagingHosts'), { recursive: true });
  execFileSync(bin, ['install-extension-host', '--dir', join(profile, 'NativeMessagingHosts')], { env: daemon.env, stdio: 'inherit' });
  const context = await chromium.launchPersistentContext(profile, {
    channel: 'chromium',
    headless: true,
    env: { ...process.env, ...daemon.dirs },
    // The real microphone: only the permission prompt is auto-accepted.
    args: [`--disable-extensions-except=${dist}`, `--load-extension=${dist}`, '--use-fake-ui-for-media-stream'],
  });
  try {
    const tree = () => processTree(browserPid(profile));
    const sw = context.serviceWorkers()[0] || (await context.waitForEvent('serviceworker', { timeout: 15000 }));
    const paired = await sw.evaluate(async () => (await chrome.runtime.sendNativeMessage('com.vxscribe.daemon', { type: 'pair' })).ok);
    check('extension pairs with the test daemon', paired);
    const popup = await context.newPage();
    await popup.goto(`chrome-extension://${EXT_ID}/permission.html`);
    await popup.click('#allow');
    await waitFor(() => popup.evaluate(() => document.body.dataset.granted === 'true'), { what: 'microphone grant' });
    await sleep(1500); // the permission page's own test stream must be closed by now
    check('extension idle (after the mic grant): Chromium holds no capture stream', ownedBy(tree()).length === 0, fmt(ownedBy(tree())));

    const offscreenCount = () => sw.evaluate(async () => (await chrome.runtime.getContexts({ contextTypes: ['OFFSCREEN_DOCUMENT'] })).length);
    const send = (msg) => popup.evaluate((m) => chrome.runtime.sendMessage(m), msg);
    const saved = (id) =>
      waitFor(async () => {
        const { lastSession } = await sw.evaluate(() => chrome.storage.local.get('lastSession'));
        return lastSession?.id === id && lastSession.state === 'saved' && lastSession;
      }, { timeout: 60000, every: 500, what: 'session saved' });

    // Record a few seconds of dictation and stop.
    await popup.goto(`chrome-extension://${EXT_ID}/popup.html`);
    const started = await send({ type: 'start', mode: 'dictation' });
    check('dictation starts', started.ok, started.error);
    await sleep(3000);
    const during = ownedBy(tree());
    check('while recording, Chromium holds the microphone', during.length >= 1, fmt(during));
    const stopped = await send({ type: 'stop' });
    check('Stop is accepted', stopped.ok, stopped.error);
    const last = await saved(started.session.id);
    const afterStop = await waitFor(() => ownedBy(tree()).length === 0 && [], { timeout: 5000, what: 'mic release' }).catch(() => ownedBy(tree()));
    check('after Stop no Chromium capture stream is left', afterStop.length === 0, fmt(afterStop));
    await waitFor(async () => (await offscreenCount()) === 0, { timeout: 5000, what: 'recorder close' }).catch(() => {});
    check('after saving, the offscreen recorder document is closed', (await offscreenCount()) === 0);
    const m = await (await daemon.api(`/api/meetings/${last.meetingId || last.id}`)).json();
    const secs = Number(execFileSync('ffprobe', ['-v', 'error', '-show_entries', 'format=duration', '-of', 'csv=p=0', m.audio_path]).toString());
    check('the dictation audio was saved by the daemon', secs >= 2, `${m.status} ${secs.toFixed(1)} s`);

    // A start that fails after the microphone opened: meeting mode with a tab stream id that
    // does not exist. The mic must be closed again and no recorder page left behind.
    const bad = await send({ type: 'start', mode: 'meeting', streamId: 'not-a-real-stream-id', tab: { id: 1, title: 'x' } });
    check('a meeting start with a bad tab stream fails', !bad.ok, bad.error);
    await sleep(1000);
    check('...and leaves no capture stream', ownedBy(tree()).length === 0, fmt(ownedBy(tree())));
    check('...and no offscreen recorder document', (await offscreenCount()) === 0);

    // Stop pressed while the microphone is still opening: the start must not fail with an error
    // about the closed session, the mic must be closed again, and the session saved.
    await sw.evaluate(() => chrome.storage.session.set({ errors: [] }));
    const race = await popup.evaluate(async () => {
      const startP = chrome.runtime.sendMessage({ type: 'start', mode: 'dictation' });
      let active = null;
      for (let i = 0; i < 2000 && !active; i++) ({ activeSession: active } = await chrome.storage.local.get('activeSession'));
      const stop = await chrome.runtime.sendMessage({ type: 'stop' });
      return { start: await startP, stop, id: active?.id };
    });
    check('Stop while the mic is opening is accepted', race.stop.ok, race.stop.error);
    check('...and the start it interrupted does not fail', race.start.ok, race.start.error);
    const raceSaved = race.id ? await saved(race.id).then(() => true, (e) => e.message) : 'no session id seen';
    check('...and that session is closed and saved (not left running)', raceSaved === true, String(raceSaved));
    const raceLeft = await waitFor(() => ownedBy(tree()).length === 0 && [], { timeout: 5000, what: 'mic release' }).catch(() => ownedBy(tree()));
    check('...and leaves no capture stream', raceLeft.length === 0, fmt(raceLeft));
    await waitFor(async () => (await offscreenCount()) === 0, { timeout: 8000, what: 'recorder close' }).catch(() => {});
    check('...and no offscreen recorder document', (await offscreenCount()) === 0);
    const { errors: raceErrors = [] } = await sw.evaluate(() => chrome.storage.session.get('errors'));
    const nulls = raceErrors.filter((e) => /Cannot read properties of null/.test(JSON.stringify(e)));
    check('...and logs no null-session error', nulls.length === 0, JSON.stringify(nulls));
    const light = await sw.evaluate(() => chrome.action.getBadgeText({}));
    check('...and the recording light is off', light === '', JSON.stringify(light));

    // The recorder page goes away mid-recording (crash, reload): the mic is released, and the
    // buffered audio is still saved by the normal Stop afterwards.
    const again = await send({ type: 'start', mode: 'dictation' });
    check('a second dictation starts', again.ok, again.error);
    await sleep(2500);
    check('...and holds the microphone', ownedBy(tree()).length >= 1, fmt(ownedBy(tree())));
    await sw.evaluate(() => chrome.offscreen.closeDocument());
    const gone = await waitFor(() => ownedBy(tree()).length === 0 && [], { timeout: 5000, what: 'mic release' }).catch(() => ownedBy(tree()));
    check('closing the recorder page mid-recording releases the microphone', gone.length === 0, fmt(gone));
    const finish = await send({ type: 'stop' });
    check('Stop after the recorder page closed is accepted (uploads what was buffered)', finish.ok, finish.error);
    await saved(again.session.id);
    check('...and that session is saved too', true);
    await sleep(1000);
    check('...with no capture stream left', ownedBy(tree()).length === 0, fmt(ownedBy(tree())));
  } finally {
    await context.close();
  }
}

async function main() {
  if (!existsSync(bin)) throw new Error(`${bin} not built: run cargo build -p vx-app`);
  const before = sourceOutputs();
  console.log(`INFO source-outputs before: ${fmt(before)}`);
  const daemon = new TestDaemon({ bin, work, port: PORT, noKey: true });
  await daemon.start();
  const api = (path, init) => daemon.api(path, init);
  try {
    await daemonPart(daemon, api);
    if (!SKIP_EXTENSION) await extensionPart(daemon);
  } finally {
    await daemon.stop('SIGTERM');
  }
  const after = sourceOutputs();
  console.log(`INFO source-outputs after: ${fmt(after)}`);
  const missing = before.filter((s) => !after.some((a) => a.id === s.id));
  check("every other application's source-output is untouched (same ids before and after)", missing.length === 0, missing.length ? `gone: ${fmt(missing)}` : fmt(before));
  console.log(failures ? `\n${failures} check(s) FAILED (work folder ${work})` : `\nall checks passed (work folder ${work})`);
  process.exit(failures ? 1 : 0);
}

main().catch((err) => {
  console.error(err);
  process.exit(1);
});
