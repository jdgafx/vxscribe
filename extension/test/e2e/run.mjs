// Headless end-to-end check of the VX Scribe extension against a real `vxscribe serve`.
//
//   E2E_DEEPGRAM=1 node test/e2e/run.mjs     # also streams to Deepgram (one short session)
//
// What it does, with nothing mocked:
//  1. builds the extension, starts this checkout's daemon on 127.0.0.1:47831 with its own config,
//     data and state folders (never the running vxscribe.service's), auto-detect off, and a notes
//     provider without a key (so no notes call is made);
//  2. registers the native-messaging host in a fresh Chromium profile and loads the extension
//     unpacked (Playwright Chromium, new headless) with a fake microphone playing a two-voice WAV;
//  3. checks the service worker starts, pairing works, the offscreen recorder loads, and records
//     whether tabCapture can be granted headless;
//  4. with E2E_DEEPGRAM=1: dictates the WAV, kills the daemon with SIGKILL a few seconds in and
//     restarts it (the extension must buffer, reconnect, replay; the daemon must pick the session
//     up from disk), stops, and checks the saved transcript: two diarized speakers, every
//     sentence once, timestamps in order, a FLAC and a meeting row in the daemon.
// Exit 0 = everything held. Artifacts (transcripts, logs, events) go to the work folder.

import { createRequire } from 'node:module';
import { execFileSync } from 'node:child_process';
import { mkdirSync, writeFileSync, readFileSync, existsSync, mkdtempSync } from 'node:fs';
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
const PORT = Number(process.env.E2E_PORT || 47831);
const DEEPGRAM = process.env.E2E_DEEPGRAM === '1';
// E2E_NO_KEY=1: the same recording flow with a daemon that has no Deepgram key (no external
// call): the audio must still be kept and the meeting queued for batch transcription.
const NO_KEY = !DEEPGRAM && process.env.E2E_NO_KEY === '1';
const LIVE = DEEPGRAM || NO_KEY;
const work = process.env.E2E_WORKDIR ? resolve(process.env.E2E_WORKDIR) : mkdtempSync(join(tmpdir(), 'vxscribe-ext-e2e-'));
const bin = process.env.VXSCRIBE_BIN || join(repo, 'target/debug/vxscribe');
const results = { checks: [], blocked: [], work };
const events = [];

function check(name, ok, detail = '') {
  results.checks.push({ name, ok: Boolean(ok), detail });
  console.log(`${ok ? 'PASS' : 'FAIL'} ${name}${detail ? ` - ${detail}` : ''}`);
  return ok;
}
const daemon = new TestDaemon({ bin, work, port: PORT, noKey: NO_KEY });
const { env } = daemon;
// Chromium (and the native host it starts) sees the test config folder, with the real HOME.
const chromeEnv = { ...process.env, ...daemon.dirs };
const startDaemon = () => daemon.start();
const killDaemon = (signal = 'SIGKILL') => daemon.stop(signal);

async function main() {
  if (!existsSync(bin)) throw new Error(`${bin} not built: run cargo build -p vx-app`);
  execFileSync('node', [join(extRoot, 'scripts/build.mjs')], { stdio: 'inherit' });
  const dist = join(extRoot, 'dist');

  const wav = join(work, 'two-voices.wav');
  if (!existsSync(wav)) execFileSync(join(here, 'make-audio.sh'), [wav], { stdio: 'inherit' });
  const wavSec = Number(execFileSync('soxi', ['-D', wav]).toString().trim());

  await startDaemon();
  const api = (path, init) => daemon.api(path, init);
  check('daemon (this branch) answers /api/health with the owner token', (await api('/api/health')).ok);

  const profile = join(work, 'chromium-profile');
  mkdirSync(join(profile, 'NativeMessagingHosts'), { recursive: true });
  execFileSync(bin, ['install-extension-host', '--dir', join(profile, 'NativeMessagingHosts')], { env, stdio: 'inherit' });

  const context = await chromium.launchPersistentContext(profile, {
    channel: 'chromium',
    headless: true,
    env: chromeEnv,
    args: [
      `--disable-extensions-except=${dist}`,
      `--load-extension=${dist}`,
      '--use-fake-device-for-media-stream',
      '--use-fake-ui-for-media-stream',
      `--use-file-for-fake-audio-capture=${wav}%noloop`,
    ],
  });
  const pageErrors = [];
  context.on('page', (p) => {
    if (!p.url().startsWith('chrome-extension://') && p.url() !== 'about:blank') return;
    p.on('pageerror', (e) => pageErrors.push(`${p.url()}: ${e.message}`));
    p.on('console', (m) => m.type() === 'error' && p.url().startsWith('chrome-extension://') && pageErrors.push(`${p.url()}: ${m.text()}`));
  });

  try {
    const sw = context.serviceWorkers()[0] || (await context.waitForEvent('serviceworker', { timeout: 15000 }));
    check('service worker loads at the pinned extension id', sw.url() === `chrome-extension://${EXT_ID}/sw.js`, sw.url());

    const pair = await sw.evaluate(async () => {
      const reply = await chrome.runtime.sendNativeMessage('com.vxscribe.daemon', { type: 'pair' });
      return { ok: reply.ok, url: reply.url, tokenLength: reply.token?.length, error: reply.error };
    });
    check('native-messaging host pairs the extension with the daemon', pair.ok && pair.url === `http://127.0.0.1:${PORT}`, JSON.stringify(pair));

    const popup = await context.newPage();
    await popup.goto(`chrome-extension://${EXT_ID}/permission.html`);
    await popup.click('#allow');
    await waitFor(() => popup.evaluate(() => document.body.dataset.granted === 'true'), { what: 'microphone grant' });
    check('microphone permission granted from the visible extension page', true);

    // tabCapture needs the user to invoke the extension (toolbar click or shortcut) on that tab.
    const meetingTab = await context.newPage();
    await meetingTab.goto(`http://127.0.0.1:${PORT}/`);
    await popup.goto(`chrome-extension://${EXT_ID}/popup.html`);
    const capture = await popup.evaluate(async () => {
      const tabs = await chrome.tabs.query({ url: 'http://127.0.0.1/*' });
      try {
        const id = await chrome.tabCapture.getMediaStreamId({ targetTabId: tabs[0].id });
        return { ok: true, id: Boolean(id) };
      } catch (err) {
        return { ok: false, error: err.message };
      }
    });
    if (capture.ok) check('tabCapture granted headless', true);
    else results.blocked.push(`tabCapture.getMediaStreamId without a toolbar click: "${capture.error}"`);
    console.log(`INFO tabCapture headless: ${JSON.stringify(capture)}`);

    // The recorder itself: start dictation, confirm the offscreen document and its graph run.
    await popup.bringToFront();
    if (!LIVE) {
      // Load check only: start, see the offscreen recorder come up, stop, no audio sent to Deepgram.
      results.blocked.push('E2E_DEEPGRAM not set: no live transcription was attempted');
    }
    await sw.evaluate(() => {
      chrome.runtime.onMessage.addListener((m) => {
        if (m.type === 'live-event') (self.__events ||= []).push(m.event);
      });
    });
    if (!LIVE) {
      const contexts = await sw.evaluate(async () => {
        await chrome.offscreen.createDocument({ url: 'offscreen.html', reasons: ['USER_MEDIA'], justification: 'e2e load check' });
        const c = await chrome.runtime.getContexts({ contextTypes: ['OFFSCREEN_DOCUMENT'] });
        const snap = await chrome.runtime.sendMessage({ target: 'offscreen', type: 'snapshot' });
        await chrome.offscreen.closeDocument();
        return { count: c.length, url: c[0]?.documentUrl, snap };
      });
      check('offscreen recorder document loads and answers', contexts.count === 1 && contexts.snap?.ok, JSON.stringify(contexts));
    } else {
      await popup.click('#start-dictation');
      const started = Date.now();
      await waitFor(async () => (await sw.evaluate(() => chrome.storage.local.get('activeSession'))).activeSession, { what: 'session start' }).catch(async (err) => {
        const why = await popup.evaluate(() => document.getElementById('problem')?.textContent || document.body.innerText);
        const errs = await sw.evaluate(() => chrome.storage.session.get('errors'));
        throw new Error(`${err.message}; popup says: ${why}; errors: ${JSON.stringify(errs)}`);
      });
      const off = await sw.evaluate(async () => (await chrome.runtime.getContexts({ contextTypes: ['OFFSCREEN_DOCUMENT'] })).map((c) => c.documentUrl));
      check('offscreen recorder document is running', off.length === 1 && off[0].endsWith('/offscreen.html'), off.join());
      await waitFor(async () => (await sw.evaluate(() => (self.__events || []).some((e) => e.type === 'ready'))), { what: 'daemon ready' });

      // Crash the daemon mid-sentence, keep recording, bring it back.
      await sleep(7000);
      await killDaemon('SIGKILL');
      const killedAt = (Date.now() - started) / 1000;
      await sleep(4000);
      const during = await sw.evaluate(async () => chrome.runtime.sendMessage({ target: 'offscreen', type: 'snapshot' }));
      check('while the daemon is down the extension keeps recording and buffers locally', during.stats && !during.stats.connected && during.stats.unconfirmedFrames >= 30, JSON.stringify(during.stats));
      await startDaemon();
      await waitFor(async () => (await sw.evaluate(async () => (await chrome.runtime.sendMessage({ target: 'offscreen', type: 'snapshot' })).stats.connected)), { what: 'reconnect', timeout: 30000 });
      check('the extension reconnects by itself after the daemon restarts', true, `killed at ${killedAt.toFixed(1)} s`);

      const remaining = wavSec + 1 - (Date.now() - started) / 1000;
      if (remaining > 0) await sleep(remaining * 1000);
      await popup.click('#stop');
      await waitFor(async () => (await sw.evaluate(() => chrome.storage.local.get('lastSession'))).lastSession?.state === 'saved', {
        what: 'session saved',
        timeout: 90000,
        every: 500,
      });
      const { lastSession } = await sw.evaluate(() => chrome.storage.local.get('lastSession'));
      events.push(...(await sw.evaluate(() => self.__events || [])));
      if (NO_KEY) {
        check('without a Deepgram key the session is still saved, marked not transcribed live', lastSession.transcribed === false, JSON.stringify(lastSession));
        const m = await (await api(`/api/meetings/${lastSession.id}`)).json();
        const flacSec = Number(execFileSync('soxi', ['-D', m.audio_path]).toString().trim());
        check('...as a captured meeting queued for batch transcription, with all the audio', m.status === 'captured' && flacSec >= wavSec - 1, `${m.status} ${flacSec.toFixed(1)} s`);
        const [level] = channelRms(m.audio_path, 1);
        check('the saved recording holds the speech (not silence)', level > 0.02, `rms ${level.toFixed(4)}`);
        const meta = await (await api(`/api/live/sessions/${lastSession.id}`)).json();
        check('the session says why live transcription did not run', /Deepgram API key/.test(meta.meta.transcription_problem || ''), meta.meta.transcription_problem);
        check('no Deepgram connection was made', daemon.deepgramConnections() === 0);
        const reconnects = events.filter((e) => e.type === 'uplink' && e.state === 'reconnecting').length;
        check('uplink reconnected with backoff (events seen)', reconnects >= 1, `${reconnects} reconnect attempts`);
      } else {
      check('the daemon saved the session as a meeting with the live transcript', lastSession.transcribed === true, JSON.stringify(lastSession));

      const md = await (await api(`/api/live/sessions/${lastSession.id}/transcript?format=md`)).text();
      const txt = await (await api(`/api/live/sessions/${lastSession.id}/transcript?format=txt`)).text();
      writeFileSync(join(work, 'transcript.md'), md);
      writeFileSync(join(work, 'transcript.txt'), txt);
      console.log(`\n----- transcript.txt -----\n${txt}--------------------------\n`);

      const lines = txt.split('\n').filter((l) => /^\[\d\d:\d\d\]/.test(l));
      const speakers = new Set(lines.map((l) => /^\[[\d:]+\] ([^:]+):/.exec(l)?.[1]));
      check('diarization: at least two speakers in the transcript', speakers.size >= 2, [...speakers].join(', '));
      const text = txt.toLowerCase().replace(/[^a-z0-9$ ]/g, ' ');
      const phrases = ['quarterly planning', 'marketing budget', 'denver', 'spreadsheet', 'friday', 'finance department', 'tuesday'];
      const counts = Object.fromEntries(phrases.map((p) => [p, text.split(p).length - 1]));
      check('every sentence made it through the crash', phrases.every((p) => counts[p] >= 1), JSON.stringify(counts));
      check('nothing transcribed twice across the reconnect', counts['quarterly planning'] === 1 && counts['denver'] === 1 && counts['finance department'] === 1, JSON.stringify(counts));
      const stamps = lines.map((l) => l.slice(1, 6).split(':').reduce((m, s) => m * 60 + Number(s), 0));
      check('timestamps are in order and span the recording', stamps.every((s, i) => i === 0 || s >= stamps[i - 1]) && stamps.at(-1) > wavSec - 12, stamps.join(','));
      check('markdown export has the title, participants and bold stamps', md.startsWith('# Dictation') && md.includes('- **Participants:**') && /\*\*\[\d\d:\d\d\] [^*]+:\*\*/.test(md));

      const meeting = await (await api(`/api/meetings/${lastSession.id}`)).json();
      const m = meeting.meeting || meeting;
      check(
        'meeting row: FLAC recording, live transcript, queued for notes',
        m.source === 'chrome-extension:dictation' && String(m.audio_path).endsWith('.flac') && existsSync(m.audio_path) && Boolean(m.transcript_json),
        `${m.status} ${m.audio_path}`,
      );
      const flacSec = Number(execFileSync('soxi', ['-D', m.audio_path]).toString().trim());
      check('the recording kept all the audio through the crash', flacSec >= wavSec - 1, `flac ${flacSec.toFixed(1)} s vs wav ${wavSec.toFixed(1)} s`);
      const [level] = channelRms(m.audio_path, 1);
      check('the saved recording holds the speech (not silence)', level > 0.02, `rms ${level.toFixed(4)}`);
      const deepgramConnects = daemon.deepgramConnections();
      console.log(`INFO Deepgram connections made: ${deepgramConnects}`);
      const reconnects = events.filter((e) => e.type === 'uplink' && e.state === 'reconnecting').length;
      check('uplink reconnected with backoff (events seen)', reconnects >= 1, `${reconnects} reconnect attempts`);
      }
    }

    const { errors = [] } = await sw.evaluate(() => chrome.storage.session.get('errors'));
    const unexpected = errors.filter((e) => !/Failed to fetch|not reachable|NetworkError/.test(e.message));
    check('no errors from the service worker or offscreen recorder', unexpected.length === 0, JSON.stringify(unexpected));
    check('no page errors in extension pages', pageErrors.length === 0, pageErrors.join(' | '));
  } finally {
    writeFileSync(join(work, 'events.json'), JSON.stringify(events, null, 1));
    await context.close().catch(() => {});
    await killDaemon('SIGTERM');
  }
}

main()
  .catch((err) => {
    check('e2e run', false, err.stack || String(err));
  })
  .finally(() => {
    writeFileSync(join(work, 'results.json'), JSON.stringify(results, null, 2));
    const failed = results.checks.filter((c) => !c.ok);
    console.log(`\n${results.checks.length - failed.length}/${results.checks.length} checks passed; blocked: ${results.blocked.length ? results.blocked.join('; ') : 'none'}`);
    console.log(`artifacts: ${work}`);
    process.exit(failed.length ? 1 : 0);
  });
