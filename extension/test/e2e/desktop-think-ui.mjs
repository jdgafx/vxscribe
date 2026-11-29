// Think out loud from the desktop web UI with the daemon's own (native) recorder: microphone only.
// This checkout's daemon on its own port and folders records from the private PipeWire server
// (its default microphone plays the TTS monologue; its speakers play a podcast clip at the same
// time). The saved file must be one channel and the podcast must not be in the transcript.
//
//   test/e2e/private-audio.sh node test/e2e/desktop-think-ui.mjs

import { createRequire } from 'node:module';
import { execFileSync, spawn } from 'node:child_process';
import { mkdtempSync, existsSync, readFileSync, writeFileSync } from 'node:fs';
import { join, dirname, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { tmpdir, homedir } from 'node:os';
import { TestDaemon, waitFor, sleep } from './test-daemon.mjs';

const here = dirname(fileURLToPath(import.meta.url));
const repo = resolve(here, '../../..');
const require = createRequire(process.env.PLAYWRIGHT_FROM || join(homedir(), 'dev/user-checks/package.json'));
const { chromium } = require('playwright');
const PORT = Number(process.env.E2E_PORT || 47901);
const bin = process.env.VXSCRIBE_BIN || join(repo, 'target/debug/vxscribe');
const work = process.env.E2E_WORKDIR ? resolve(process.env.E2E_WORKDIR) : mkdtempSync(join(tmpdir(), 'vxscribe-desktop-think-'));
const [llmVendor, llmModel] = (process.env.E2E_LLM || 'local_cli:claude').split(/:(.*)/s);
const SECONDS = 40;
const results = [];
const players = new Set();
const check = (name, ok, detail = '') => {
  results.push({ name, ok: Boolean(ok), detail: String(detail) });
  console.log(`${ok ? 'PASS' : 'FAIL'} ${name}${detail ? ` - ${detail}` : ''}`);
};
if (!process.env.VX_PRIVATE_PULSE || process.env.PULSE_SERVER !== process.env.VX_PRIVATE_PULSE) {
  console.error('run this through test/e2e/private-audio.sh, so no audio reaches the real devices');
  process.exit(2);
}

const audioDir = join(work, 'audio');
if (!existsSync(join(audioDir, 'think.wav'))) execFileSync(join(here, 'make-think-audio.sh'), [audioDir], { stdio: 'inherit' });
const podcast = join(audioDir, 'podcast.wav');
if (!existsSync(podcast)) {
  const raw = join(audioDir, 'podcast.raw.wav');
  execFileSync('bash', ['-c', 'echo "$1" | "$2" -m "$3" -f "$4" >/dev/null 2>&1', '_', 'This is a podcast episode about sourdough bread, hydration levels and the overnight proof.', join(homedir(), '.local/bin/piper'), join(homedir(), '.local/share/piper-voices/en_US-amy-medium.onnx'), raw]);
  execFileSync('sox', [raw, '-r', '48000', '-c', '1', '-b', '16', podcast, 'norm', '-3', 'pad', '0.3', '1']);
}
function play(device, file, seconds) {
  const p = spawn('paplay', [`--device=${device}`, file], { env: { PATH: process.env.PATH, HOME: process.env.HOME, PULSE_SERVER: process.env.VX_PRIVATE_PULSE }, stdio: 'ignore' });
  players.add(p);
  p.on('exit', () => players.delete(p));
  setTimeout(() => p.kill('SIGKILL'), seconds * 1000);
  return new Promise((r) => p.on('exit', r));
}

const daemon = new TestDaemon({ bin, work, port: PORT, llm: { vendor: llmVendor, model: llmModel } });
let browser;
async function main() {
  await daemon.start();
  browser = await chromium.launch({ channel: 'chromium', headless: true });
  const page = await browser.newPage();
  const errors = [];
  page.on('pageerror', (e) => errors.push(e.message));
  page.on('console', (m) => m.type() === 'error' && !/Failed to load resource/.test(m.text()) && errors.push(m.text()));
  await page.goto(`http://127.0.0.1:${PORT}/#token=${daemon.token}`);
  await page.waitForFunction(() => document.getElementById('status-badge').textContent !== 'Connecting…');
  const view = await page.evaluate(() => ({ recorder: !document.getElementById('recorder-panel').hidden, here: !document.getElementById('here-panel').hidden, settings: !document.getElementById('owner-nav').hidden }));
  check('the desktop owner sees the native recorder and Settings, not the phone recorder', view.recorder && view.settings && !view.here, JSON.stringify(view));
  await page.click('#btn-think');
  await page.waitForFunction(() => /Thinking out loud/.test(document.getElementById('recorder-status').textContent), null, { timeout: 15000 });
  check('Think out loud starts with one click', true, await page.textContent('#recorder-status'));
  await page.waitForFunction(() => /Thinking out loud · \d+:\d\d/.test(document.getElementById('desk-live').textContent) && !document.getElementById('desk-live').hidden, null, { timeout: 15000 });
  check('the red recording light with its timer is on', true, await page.textContent('#desk-live'));
  await page.waitForFunction(() => document.getElementById('btn-stop').disabled === false && document.getElementById('btn-think').disabled, null, { timeout: 15000 });
  await Promise.all([play('vxmic', join(audioDir, 'think.wav'), SECONDS), (async () => { while (players.size) await play('vxtest', podcast, 12); })()]);
  await page.click('#btn-stop');
  await page.waitForFunction(() => /Saved:/.test(document.getElementById('recorder-status').textContent), null, { timeout: 30000 });
  await page.waitForFunction(() => document.getElementById('desk-live').hidden, null, { timeout: 10000 });
  check('the recording light goes off at Stop', true);
  const list = await (await daemon.api('/api/meetings')).json();
  const mine = list.find((m) => m.source === 'desktop:think');
  check('saved as a desktop Think out loud session', !!mine, mine?.id);
  const m = await waitFor(async () => {
    const x = await (await daemon.api(`/api/meetings/${mine.id}`)).json();
    return ['completed', 'failed', 'no_speech'].includes(x.status) ? x : null;
  }, { timeout: 600000, every: 2000, what: 'transcribed and written up' });
  check('transcribed and written up', m.status === 'completed' && /\*\*Type:\*\* Think out loud/.test(m.summary_md || ''), `${m.status} ${m.error_message || ''}`);
  const channels = execFileSync('ffprobe', ['-v', 'error', '-show_entries', 'stream=channels', '-of', 'csv=p=0', m.audio_path]).toString().trim();
  check('the recording is the microphone only (one channel)', channels === '1', `${channels} channel(s): ${m.audio_path}`);
  const txt = await (await daemon.api(`/api/meetings/${m.id}/transcript?format=txt`)).text();
  writeFileSync(join(work, 'desktop-think.txt'), txt);
  check('the monologue is transcribed', /backup/i.test(txt), txt.split('\n').slice(6, 8).join(' | '));
  check('the podcast playing on the speakers is not in it', !/sourdough|hydration|proof/i.test(txt));
  await page.goto(`http://127.0.0.1:${PORT}/#meeting=${m.id}`);
  await page.waitForFunction((t) => document.getElementById('meeting-title').textContent === t, m.title, { timeout: 15000 });
  check('the meeting page shows the write-up with checkboxes', /☐/.test(await page.textContent('#meeting-summary')));
  check('no errors on the page', errors.length === 0, errors.join(' | '));
}

main()
  .catch((err) => check('run', false, err.stack || String(err)))
  .finally(async () => {
    for (const p of players) p.kill('SIGKILL');
    await browser?.close().catch(() => {});
    await daemon.stop();
    const failed = results.filter((c) => !c.ok);
    console.log(`\n${results.length - failed.length}/${results.length} checks passed; artifacts: ${work}`);
    process.exit(failed.length ? 1 : 0);
  });
