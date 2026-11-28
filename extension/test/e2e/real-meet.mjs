// A REAL Google Meet, recorded with VX Scribe, end to end (opt-in; needs a signed-in Google
// session to host the meeting):
//   - every participant is a headless Chromium signed in with the Google cookies read (read-only,
//     over CDP) from a signed-in Chrome profile (MEET_CDP, default http://127.0.0.1:9223); nothing
//     is opened in that Chrome. Meet refuses anonymous guests from automated browsers ("You can't
//     join this video call", headless or not), so the voice agents join the same account's
//     meeting with "Join here too", as a second device would.
//   - voice agent "Dana" creates the meeting (meet.google.com/new); voice agent "Lee" joins; each
//     has its own private microphone fed a TTS track of the script (make-real-meet-audio.sh).
//   - the recorder: headless Chromium with the VX Scribe extension, whose private microphone
//     speaks "my" lines; it records with "Record this tab + my mic" (tab capture, with
//     --allowlisted-extension-id instead of a toolbar click), through this checkout's daemon to
//     Deepgram, then the prerecorded pass and the meeting notes.
//   - afterwards the host ends the call for everyone. meet.google.com/new makes no calendar event.
// Every browser runs on the private PipeWire server (private-audio.sh), each microphone is its
// own private source (PULSE_SOURCE), and nothing reaches or changes the real audio devices.
//
//   test/e2e/private-audio.sh node test/e2e/real-meet.mjs
//
// KNOWN LIMIT (2026-11-28): reusing a desktop Chrome's Google cookies in other browsers gets the
// copied session signed out by Google after a few runs (cookie theft protection), and Meet
// refuses anonymous guests from automated browsers. Run it rarely, or with a dedicated test
// Google account signed in to its own CDP profile.

import { createRequire } from 'node:module';
import { execFileSync, spawn } from 'node:child_process';
import { mkdirSync, mkdtempSync, readFileSync, writeFileSync, existsSync, chmodSync, rmSync } from 'node:fs';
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
const PORT = Number(process.env.E2E_PORT || 47891);
const CDP = process.env.MEET_CDP || 'http://127.0.0.1:9223';
const bin = process.env.VXSCRIBE_BIN || join(repo, 'target/debug/vxscribe');
const work = process.env.E2E_WORKDIR ? resolve(process.env.E2E_WORKDIR) : mkdtempSync(join(tmpdir(), 'vxscribe-real-meet-'));
const [llmVendor, llmModel] = (process.env.E2E_LLM || 'local_cli:claude').split(/:(.*)/s);
const UA = 'Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/140.0.0.0 Safari/537.36';
const PULSE = process.env.VX_PRIVATE_PULSE;
const results = [];
const players = new Set();
const browsers = [];

function check(name, ok, detail = '') {
  results.push({ name, ok: Boolean(ok), detail: String(detail) });
  console.log(`${ok ? 'PASS' : 'FAIL'} ${name}${detail ? ` - ${detail}` : ''}`);
  return ok;
}
if (!PULSE || process.env.PULSE_SERVER !== PULSE) {
  console.error('run this through test/e2e/private-audio.sh, so no audio reaches the real devices');
  process.exit(2);
}
const PA = (...args) => execFileSync('pactl', args, { env: { ...process.env, PULSE_SERVER: PULSE }, encoding: 'utf8' });

// ---- private microphones, one per participant ----
for (const who of ['me', 'dana', 'lee']) {
  PA('load-module', 'module-null-sink', `sink_name=${who}feed`, `sink_properties=device.description=${who}feed`);
  PA('load-module', 'module-remap-source', `master=${who}feed.monitor`, `source_name=${who}mic`, `source_properties=device.description=${who}mic`);
}
const envFor = (who, extra = {}) => ({ ...process.env, PULSE_SERVER: PULSE, PULSE_SOURCE: `${who}mic`, PULSE_SINK: 'vxtest', ...extra });

// ---- script audio ----
const audioDir = join(work, 'audio');
if (!existsSync(join(audioDir, 'me.wav'))) execFileSync(join(here, 'make-real-meet-audio.sh'), [audioDir], { stdio: 'inherit' });
const script = readFileSync(join(audioDir, 'script.tsv'), 'utf8').trim().split('\n').map((l) => {
  const [at, who, text] = l.split('\t');
  return { at: Number(at), who, text };
});
const SCRIPT_SEC = Number(execFileSync('soxi', ['-D', join(audioDir, 'me.wav')]).toString().trim());

// ---- the daemon ----
const daemon = new TestDaemon({ bin, work, port: PORT, llm: { vendor: llmVendor, model: llmModel } });

// ---- the host's Google session (read over CDP; nothing opened in that browser) ----
async function hostState() {
  const cdp = await chromium.connectOverCDP(CDP);
  try {
    const cookies = (await cdp.contexts()[0].cookies()).filter((c) => /(^|\.)google\.com$/.test(c.domain));
    const path = join(work, 'host-state.json');
    writeFileSync(path, JSON.stringify({ cookies, origins: [] }));
    chmodSync(path, 0o600);
    return path;
  } finally {
    await cdp.close().catch(() => {});
  }
}

async function launch(who, { storageState, extension = false } = {}) {
  const args = ['--autoplay-policy=no-user-gesture-required', '--auto-accept-camera-and-microphone-capture', '--disable-blink-features=AutomationControlled'];
  let ctx;
  if (extension) {
    const dist = join(extRoot, 'dist');
    const profile = mkdtempSync(join(work, `profile-${who}-`));
    mkdirSync(join(profile, 'NativeMessagingHosts'), { recursive: true });
    execFileSync(bin, ['install-extension-host', '--dir', join(profile, 'NativeMessagingHosts')], { env: daemon.env, stdio: 'ignore' });
    ctx = await chromium.launchPersistentContext(profile, {
      channel: 'chromium',
      headless: true,
      userAgent: UA,
      ignoreDefaultArgs: ['--mute-audio'],
      env: envFor(who, daemon.dirs),
      permissions: ['microphone'],
      args: [...args, `--disable-extensions-except=${dist}`, `--load-extension=${dist}`, `--allowlisted-extension-id=${EXT_ID}`],
    });
    ctx.profile = profile;
    if (storageState) await ctx.addCookies(JSON.parse(readFileSync(storageState, 'utf8')).cookies);
  } else {
    const b = await chromium.launch({ channel: 'chromium', headless: true, ignoreDefaultArgs: ['--mute-audio'], env: envFor(who), args });
    ctx = await b.newContext({ userAgent: UA, storageState, permissions: ['microphone'], viewport: { width: 1280, height: 800 } });
    ctx.browserHandle = b;
  }
  browsers.push(ctx);
  return ctx;
}

// Meet's buttons are icons with aria-labels ("Leave call") or text ("Join now"): match the name.
const button = (page, re) => page.getByRole('button', { name: re }).first();
async function dismissTips(page) {
  for (const re of [/don.t show again/i, /^got it$/i, /^dismiss$/i, /^close$/i]) await button(page, re).click({ timeout: 1500 }).catch(() => {});
}
async function shot(page, name) {
  await page.screenshot({ path: join(work, `${name}.png`) }).catch(() => {});
}

/** Another session of the same account joins with "Join here too"; resolves once in the call. */
async function joinToo(ctx, who, url) {
  const page = await ctx.newPage();
  await page.goto(url);
  const inCall = button(page, /leave call/i);
  const too = page.getByText(/^join here too$/i).first();
  const more = button(page, /other ways to join/i);
  await too.or(more).first().waitFor({ timeout: 45000 }).catch(async (err) => {
    await shot(page, `${who}-prejoin`);
    throw new Error(`${who}: no join choice (${(await page.textContent('body')).slice(0, 200)}): ${err.message}`);
  });
  await dismissTips(page);
  if (!(await too.isVisible())) await more.click();
  await too.click();
  await inCall.waitFor({ timeout: 60000 }).catch(async (err) => {
    await shot(page, `${who}-joining`);
    throw new Error(`${who} did not get into the call: ${err.message}`);
  });
  await dismissTips(page);
  return page;
}

function play(who) {
  const p = spawn('paplay', [`--device=${who}feed`, join(audioDir, `${who}.wav`)], { env: { PATH: process.env.PATH, HOME: process.env.HOME, PULSE_SERVER: PULSE }, stdio: 'ignore' });
  players.add(p);
  p.on('exit', () => players.delete(p));
  return new Promise((r) => p.on('exit', r));
}

/** Which private source each browser's microphone stream reads from. */
function sourcesInUse() {
  const text = execFileSync('pactl', ['list', 'source-outputs'], { env: { ...process.env, PULSE_SERVER: PULSE, LC_ALL: 'C' }, encoding: 'utf8' });
  const sources = Object.fromEntries(PA('list', 'short', 'sources').trim().split('\n').map((l) => l.split('\t')).map(([id, name]) => [id, name]));
  return text.split('Source Output #').slice(1).map((b) => sources[(b.match(/Source: (\d+)/) || [])[1]]).filter(Boolean);
}

async function main() {
  if (!existsSync(bin)) throw new Error(`${bin} not built: run cargo build -p vx-app`);
  execFileSync('node', [join(extRoot, 'scripts/build.mjs')], { stdio: 'ignore' });
  await daemon.start();
  await daemon.api('/api/settings', { method: 'POST' }).catch(() => {});
  await fetch(`http://127.0.0.1:${PORT}/api/settings`, { method: 'POST', headers: { Authorization: `Bearer ${daemon.token}`, 'content-type': 'application/json' }, body: JSON.stringify({ host_name: 'Chris' }) });

  // 1. The host makes the meeting and joins, muted.
  const state = await hostState();
  const hostCtx = await launch('dana', { storageState: state });
  const host = await hostCtx.newPage();
  await host.goto('https://meet.google.com/new');
  // meet.google.com/new either shows a pre-join page or puts the host straight into the call.
  const inCall = button(host, /leave call/i);
  const joinButton = button(host, /^(join now|start now|join)$/i);
  await inCall.or(joinButton).first().waitFor({ timeout: 60000 }).catch(async (e) => {
    await shot(host, 'host-prejoin');
    throw new Error(`host: neither a join button nor the call at ${host.url()}: ${e.message}`);
  });
  if (!(await inCall.isVisible())) await joinButton.click();
  await inCall.waitFor({ timeout: 60000 });
  await dismissTips(host);
  const url = host.url().split('?')[0];
  check('a real Google Meet is created; voice agent Dana is in it', /meet\.google\.com\/[a-z]{3}-[a-z]{4}-[a-z]{3}/.test(url), url);

  // 2. Voice agent Lee and the recorder join too.
  const leeCtx = await launch('lee', { storageState: state });
  const recCtx = await launch('me', { extension: true, storageState: state });
  await joinToo(leeCtx, 'lee', url);
  const meet = await joinToo(recCtx, 'me', url);
  check('voice agent Lee and the VX Scribe recorder are in the call', true);

  // 3. Record this tab + my mic, from the extension (as the popup's first button does).
  const sw = recCtx.serviceWorkers().find((w) => w.url().includes(EXT_ID)) || (await recCtx.waitForEvent('serviceworker', { timeout: 15000 }));
  const target = await sw.evaluate(async () => {
    const [tab] = await chrome.tabs.query({ url: 'https://meet.google.com/*' });
    const streamId = await chrome.tabCapture.getMediaStreamId({ targetTabId: tab.id });
    return { streamId, tab: { id: tab.id, title: tab.title, url: tab.url } };
  });
  const ext = await recCtx.newPage();
  await ext.goto(`chrome-extension://${EXT_ID}/popup.html`);
  const reply = await ext.evaluate((t) => chrome.runtime.sendMessage({ type: 'start', mode: 'meeting', ...t }), target);
  if (!reply?.ok) throw new Error(`recording did not start: ${reply?.error}`);
  check('VX Scribe records the Meet tab + the recorder mic', true, target.tab.title);
  await meet.bringToFront();
  await sleep(2000);

  // 4. The script.
  const t0 = Date.now();
  await Promise.all(['me', 'dana', 'lee'].map(play).concat(sleep(3000).then(() => {
    const used = sourcesInUse();
    check('each browser reads only its own private microphone', ['danamic', 'leemic', 'memic'].every((s) => used.includes(s)), used.join(', '));
  })));
  check('the 3-voice script played', true, `${((Date.now() - t0) / 1000).toFixed(0)} s`);
  await sleep(3000);
  const stop = await ext.evaluate(() => chrome.runtime.sendMessage({ type: 'stop' }));
  check('Stop is accepted', stop?.ok, JSON.stringify(stop));

  // 5. End the meeting for everyone.
  for (const ctx of [leeCtx, recCtx]) for (const p of ctx.pages()) if (p.url().includes('meet.google.com')) await button(p, /leave call/i).click({ timeout: 3000 }).catch(() => {});
  await button(host, /leave call/i).click({ timeout: 5000 }).catch(() => {});
  const ended = await button(host, /end the call|end call for everyone|end for everyone/i).click({ timeout: 8000 }).then(() => true).catch(() => false);
  check('the host ended the call (meet.google.com/new creates no calendar event to delete)', ended || /left the meeting|you left/i.test(await host.textContent('body').catch(() => '')));

  // 6. What VX Scribe saved.
  const id = reply.session.id;
  const m = await waitFor(async () => {
    const x = await (await daemon.api(`/api/meetings/${id}`)).json().catch(() => null);
    return x && ['completed', 'failed', 'no_speech'].includes(x.status) ? x : null;
  }, { timeout: 600000, every: 3000, what: 'meeting saved, transcribed and noted' });
  check('the meeting is saved, transcribed (prerecorded nova-3) and noted', m.status === 'completed', `${m.status} ${m.error_message || ''}`);
  const [mine, theirs] = channelRms(m.audio_path, 2);
  check('2-channel FLAC: my mic left, the Meet tab right, both with signal', mine > 0.003 && theirs > 0.003, `L=${mine.toFixed(4)} R=${theirs.toFixed(4)}`);
  const txt = await (await daemon.api(`/api/meetings/${id}/transcript?format=txt`)).text();
  writeFileSync(join(work, 'real-meet-transcript.txt'), txt);
  writeFileSync(join(work, 'real-meet-notes.md'), m.summary_md || '');
  console.log(`\n----- transcript -----\n${txt}\n----- notes -----\n${m.summary_md}\n-----`);
  const paras = txt.split('\n').map((l) => l.match(/^\[(\d+(?::\d\d)+)\] ([^:]+): (.*)$/)).filter(Boolean).map((x) => ({ who: x[2], text: x[3] }));
  const words = (s) => s.toLowerCase().replace(/[^a-z0-9 ]/g, ' ').split(/\s+/).filter((w) => w.length > 3);
  const said = paras.map((p) => p.text).join(' ').toLowerCase();
  let found = 0;
  const speakerOf = {};
  for (const line of script) {
    const keys = words(line.text);
    const hit = keys.filter((k) => said.includes(k)).length / keys.length;
    if (hit >= 0.7) found += 1;
    const para = paras.map((p) => ({ p, score: words(line.text).filter((k) => p.text.toLowerCase().includes(k)).length })).sort((a, b) => b.score - a.score)[0];
    if (para && para.score >= 3) (speakerOf[line.who] ||= new Set()).add(para.p.who);
  }
  check('accuracy: at least 90% of the script lines are in the transcript', found / script.length >= 0.9, `${found}/${script.length} lines`);
  const label = (who) => [...(speakerOf[who] || [])].join('/');
  check('my lines (the recorder mic) are labelled Chris', label('me') === 'Chris', label('me'));
  check('Dana and Lee are remote speakers, never Chris, and told apart', !/Chris/.test(label('dana') + label('lee')) && label('dana') && label('lee') && label('dana') !== label('lee'), `Dana=${label('dana')} Lee=${label('lee')}`);
  const notes = m.summary_md || '';
  check('notes: the decision to ship Monday', /monday/i.test((notes.split('## Key Decisions')[1] || '').split('\n## ')[0]));
  check('notes: action items (install guide by Friday, upload button bug)', /install guide/i.test(notes) && /upload button/i.test(notes));
}

main()
  .catch((err) => check('run', false, err.stack || String(err)))
  .finally(async () => {
    for (const p of players) p.kill('SIGKILL');
    for (const ctx of browsers) {
      await ctx.close().catch(() => {});
      await ctx.browserHandle?.close().catch(() => {});
    }
    rmSync(join(work, 'host-state.json'), { force: true }); // the copied Google cookies
    for (const ctx of browsers) if (ctx.profile) rmSync(ctx.profile, { recursive: true, force: true });
    await daemon.stop();
    writeFileSync(join(work, 'real-meet-results.json'), JSON.stringify(results, null, 2));
    const failed = results.filter((c) => !c.ok);
    console.log(`\n${results.length - failed.length}/${results.length} checks passed; artifacts: ${work}`);
    for (const f of failed) console.log(`  FAILED ${f.name}: ${f.detail.slice(0, 400)}`);
    process.exit(failed.length ? 1 : 0);
  });
