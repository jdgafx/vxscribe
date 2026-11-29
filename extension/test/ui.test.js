import test from 'node:test';
import assert from 'node:assert/strict';
import { lightFor, elapsed, REC_COLOR, REC_ICON, IDLE_ICON } from '../lib/light.js';
import { exportTranscript, exportSummary, filenameFrom, hasWords } from '../lib/export.js';
import { deepgramKey, keyProblem, verifyHttpProblem, readVerify, micVerdict, notesNeed } from '../lib/setup.js';

const session = (state, mode = 'meeting') => ({ id: 's1', mode, state, title: 'Standup', startedAt: '2026-11-28T10:00:00Z' });

test('the light is on only while a recording holds the microphone', () => {
  const on = lightFor(session('recording'), true);
  assert.equal(on.on, true);
  assert.equal(on.text, 'REC');
  assert.equal(on.color, REC_COLOR);
  assert.deepEqual(on.icon, REC_ICON);
  assert.match(on.title, /RECORDING \(tab \+ microphone\)/);
  assert.match(lightFor(session('recording', 'dictation'), true).title, /RECORDING \(microphone\)/);
  // Stop pressed, recorder still releasing: still on until the release is confirmed.
  assert.equal(lightFor(session('stopping'), true).on, true);
});

test('the light goes off once the microphone is released, and in every other state', () => {
  for (const [active, micOpen] of [
    [session('stopping'), false], // Stop released the mic; saving goes on with the light off
    [session('recording'), false], // recorder page gone, or the start has not opened the mic yet
    [session('interrupted'), false],
    [session('interrupted'), true],
    [null, true],
    [null, false],
  ]) {
    const l = lightFor(active, micOpen);
    assert.equal(l.on, false, JSON.stringify([active?.state, micOpen]));
    assert.notEqual(l.text, 'REC');
    assert.deepEqual(l.icon, IDLE_ICON);
  }
  assert.equal(lightFor(session('interrupted'), false).text, '!');
  assert.equal(lightFor(null, false).text, '');
});

test('elapsed reads m:ss, then h:mm:ss from an hour on', () => {
  const t0 = Date.parse('2026-11-28T10:00:00Z');
  assert.equal(elapsed('2026-11-28T10:00:00Z', t0 + 754_000), '12:34');
  assert.equal(elapsed('2026-11-28T10:00:00Z', t0 + 5_000), '0:05');
  assert.equal(elapsed('2026-11-28T10:00:00Z', t0 + 3_725_000), '1:02:05');
  assert.equal(elapsed('2026-11-28T10:00:00Z', t0 - 9_000), '0:00');
});

function response(text, headers) {
  return { text: async () => text, headers: { get: (k) => headers[k.toLowerCase()] ?? null } };
}
const MD = '# Standup\n\n- **Speakers:** Me, Remote 1\n\n**[00:01] Me:** Hello.\n\n**[00:04] Remote 1:** Hi there.\n';

test('export fetches once, copies and downloads the very same text with the daemon file name', async () => {
  const calls = [];
  const deps = {
    fetchTranscript: async (id, f) => (calls.push(['fetch', id, f]), response(MD, { 'content-disposition': 'attachment; filename="Standup 2026-11-28 1000.md"', 'content-type': 'text/markdown; charset=utf-8' })),
    copy: async (t) => calls.push(['copy', t]),
    download: async (name, t, mime) => calls.push(['download', name, t, mime]),
  };
  const r = await exportTranscript(deps, 's1', 'md');
  assert.deepEqual(calls[0], ['fetch', 's1', 'md']);
  assert.deepEqual(calls[1], ['copy', MD]);
  assert.deepEqual(calls[2], ['download', 'Standup 2026-11-28 1000.md', MD, 'text/markdown; charset=utf-8']);
  assert.equal(calls.length, 3);
  assert.equal(r.copied, true);
  assert.equal(r.empty, false);
  assert.equal(exportSummary(r), 'Saved “Standup 2026-11-28 1000.md” and copied it to the clipboard.');
});

test('a failed copy still downloads and says why; an empty transcript is called out', async () => {
  const deps = {
    fetchTranscript: async () => response('# Dictation\n\n', {}),
    copy: async () => {
      throw new Error('Document is not focused.');
    },
    download: async () => {},
  };
  const r = await exportTranscript(deps, 's2', 'txt');
  assert.equal(r.name, 'transcript.txt');
  assert.equal(r.copied, false);
  assert.match(exportSummary(r), /could not copy it \(Document is not focused\.\)/);
  assert.match(exportSummary(r), /still be transcribing/);
});

test('export fails closed: no session, unknown format, or the daemon error', async () => {
  const deps = { fetchTranscript: async () => { throw new Error('daemon answered 404'); }, copy: async () => {}, download: async () => {} };
  await assert.rejects(exportTranscript(deps, null, 'md'), /no recording to export/);
  await assert.rejects(exportTranscript(deps, 's', 'pdf'), /Unknown export format/);
  await assert.rejects(exportTranscript(deps, 's', 'md'), /daemon answered 404/);
});

test('file names and spoken lines', () => {
  assert.equal(filenameFrom('attachment; filename="A b.txt"', 'txt'), 'A b.txt');
  assert.equal(filenameFrom(null, 'md'), 'transcript.md');
  assert.equal(hasWords('[00:01] Me: hi'), true);
  assert.equal(hasWords('**[1:02:03] Speaker 0:** hi'), true);
  assert.equal(hasWords('# Dictation\n'), false);
});

test('the Deepgram key state comes from the daemon settings, never the key itself', () => {
  const view = (key) => ({ providers: [{ vendor: 'open_router', key: { configured: true } }, { vendor: 'deepgram', key }] });
  assert.deepEqual(deepgramKey(view({ configured: false, source: null })), { configured: false, source: null, where: null });
  assert.equal(deepgramKey(view({ configured: true, source: 'saved', masked: '••••abcd' })).where, 'saved in VX Scribe');
  assert.equal(deepgramKey(view({ configured: true, source: 'environment' })).where, 'from the DEEPGRAM_API_KEY environment variable');
  assert.equal(deepgramKey(view({ configured: true, source: 'detected', path: '/home/someone/.profile' })).where, 'found in ~/.profile');
  assert.equal(deepgramKey({}).configured, false);
  for (const v of ['saved', 'environment', 'detected']) assert.ok(!JSON.stringify(deepgramKey(view({ configured: true, source: v, masked: '••••abcd' }))).includes('abcd'));
});

test('a typed key is shape-checked before it is sent anywhere', () => {
  assert.match(keyProblem(''), /Paste/);
  assert.match(keyProblem('abc def ghi jkl mno pqr'), /spaces/);
  assert.match(keyProblem('short'), /too short/);
  assert.equal(keyProblem('  0123456789abcdef0123456789abcdef01234567  '), null);
  assert.match(verifyHttpProblem(404), /older than this extension/);
  assert.match(verifyHttpProblem(401), /Pair again/);
  assert.equal(verifyHttpProblem(500, 'boom'), 'The VX Scribe app answered 500: boom.');
});

test('mic test verdicts', () => {
  assert.equal(micVerdict(0).ok, false);
  assert.equal(micVerdict(NaN).ok, false);
  assert.match(micVerdict(0.005).text, /quiet/);
  assert.equal(micVerdict(0.08).text, 'The microphone works.');
});

test('every answer to the key check reads as plain words, including an older daemon', () => {
  // What a daemon from before /api/providers/verify answers (checked against the f5a81c0 build).
  assert.deepEqual(readVerify(404, { error: 'unknown endpoint' }), { ok: false, saved: false, kind: 'error', text: verifyHttpProblem(404) });
  assert.match(readVerify(200, null).text, /older than this extension/); // HTML or empty body
  assert.match(readVerify(200, { hello: 1 }).text, /older than this extension/);
  assert.deepEqual(readVerify(200, { ok: false, message: 'Deepgram refused this key (HTTP 401).' }), { ok: false, saved: false, kind: 'error', text: 'Deepgram refused this key (HTTP 401).' });
  assert.deepEqual(readVerify(200, { ok: true, saved: true, message: 'Deepgram accepted the key (1 project).' }), { ok: true, saved: true, kind: 'ok', text: 'Deepgram accepted the key (1 project). Saved in VX Scribe.' });
  assert.equal(readVerify(200, { ok: true, saved: false, message: 'Deepgram accepted the key (2 projects).' }).text, 'Deepgram accepted the key (2 projects).');
  assert.match(readVerify(500, { error: 'boom' }).text, /answered 500: boom/);
});

test('first run says when notes still need a key, naming the provider, and nothing once they are set', () => {
  const missing = { readiness: { missing: ['OpenRouter API key, for the notes (Settings › Providers)', 'Google account for Drive (Connect Google)'] } };
  const text = notesNeed(missing);
  assert.match(text, /^Transcripts work now\./);
  assert.match(text, /need a key for the notes model \(OpenRouter\)/);
  assert.match(text, /Settings › Providers/);
  assert.equal(notesNeed({ readiness: { missing: ['Google account for Drive (Connect Google)'] } }), null);
  assert.equal(notesNeed({}), null);
});
