// The desktop Settings model picker (ui/model-options.js), run as the browser runs it: a classic
// script evaluated in its own context.
import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import vm from 'node:vm';

const src = readFileSync(new URL('../../ui/model-options.js', import.meta.url), 'utf8');
const ctx = vm.createContext({});
vm.runInContext(src, ctx);
// Plain JSON out, so results compare like same-realm values.
const modelOptions = (...args) => JSON.parse(JSON.stringify(ctx.modelOptions(...args)));
const fmt = (iso) => `at ${iso}`;
const labels = (r) => r.groups.flatMap((g) => g.options.map((o) => o.value));

// Shape of a live /api/providers/gemini/models answer.
const gemini = {
  vendor: 'gemini', source: 'live', endpoint: 'https://generativelanguage.googleapis.com/v1beta/models',
  fetched_at: '2026-11-29T23:00:00Z', error: null, pages: 1, unclassified: 2,
  models: [
    { model_id: 'gemini-2.5-flash', display_name: 'Gemini 2.5 Flash', capabilities: ['llm', 'stt'], recommended_for: [] },
    { model_id: 'gemini-3-pro-preview', display_name: 'Gemini 3 Pro Preview', capabilities: ['llm', 'stt'], recommended_for: ['stt'] },
    { model_id: 'gemini-2.5-flash-preview-tts', display_name: 'TTS', capabilities: ['tts'], recommended_for: [] },
    { model_id: 'gemini-embedding-001', display_name: 'Embedding', capabilities: ['other'], recommended_for: [] },
    { model_id: 'imagen-4.0-generate-001', display_name: 'Imagen 4', capabilities: ['other'], recommended_for: [] },
  ],
};

test('every model is an option, grouped by capability, the picked capability first', () => {
  const r = modelOptions(gemini, 'stt', 'gemini-3-pro-preview', fmt);
  assert.deepEqual(r.groups.map((g) => g.cap), ['stt', 'tts', 'other']);
  assert.equal(labels(r).length, 5, 'nothing hidden');
  assert.deepEqual(r.groups[0].options.map((o) => o.value), ['gemini-3-pro-preview', 'gemini-2.5-flash'], 'newest first');
  assert.equal(r.groups[0].options[0].label, 'Gemini 3 Pro Preview · recommended', 'a model reads by its name');
  assert.equal(r.groups[2].label, 'Other models');
  assert.equal(r.groups[0].options[0].selected, true);
  assert.deepEqual(r.notices, []);
  assert.equal(r.status, '5 models · up to date (checked at 2026-11-29T23:00:00Z)');
  assert.doesNotMatch(r.status, /https?:|unclassified|endpoint/, 'no internals in the status line');
});

test('no key: the error is inside the box, and the saved model stays an option', () => {
  const none = { vendor: 'gemini', source: 'none', endpoint: gemini.endpoint, fetched_at: null, models: [], unclassified: 0,
    error: 'No API key saved (GEMINI_API_KEY). Add one under Providers, then press Refresh.' };
  const r = modelOptions(none, 'stt', 'gemini-2.5-flash', fmt);
  assert.deepEqual(r.notices, ['⚠ No API key saved (GEMINI_API_KEY). Add one under Providers, then press Refresh.']);
  assert.deepEqual(r.groups.map((g) => g.cap), ['saved']);
  assert.equal(r.groups[0].options[0].label, 'gemini-2.5-flash (current choice)');
  // Even with nothing saved the box is not empty: it holds the error.
  const bare = modelOptions(none, 'stt', '', fmt);
  assert.equal(bare.notices.length + bare.groups.length, 1);
});

test('a cached list says so, with when, and why the live call failed', () => {
  const cached = { ...gemini, source: 'cache', error: 'gemini returned HTTP 503' };
  const r = modelOptions(cached, 'llm', 'gemini-2.5-flash', fmt);
  assert.deepEqual(r.notices, ['List from at 2026-11-29T23:00:00Z', '⚠ gemini returned HTTP 503']);
  assert.equal(r.status, "5 models · last checked at 2026-11-29T23:00:00Z; couldn't check again just now (gemini returned HTTP 503)");
  assert.equal(r.groups[0].cap, 'llm');
});

test('a list that is not live (no API lists AssemblyAI speech models) is labelled as such', () => {
  const docs = { vendor: 'assemblyai', source: 'documented', endpoint: null, fetched_at: null, error: null, unclassified: 0,
    note: 'AssemblyAI has no API that lists its speech-to-text models, so this list is not live.', models: [
      { model_id: 'assemblyai-stt-3-7', display_name: 'AssemblyAI-STT-3.7', capabilities: ['stt'], recommended_for: ['stt'] }] };
  const r = modelOptions(docs, 'stt', 'universal-2', fmt);
  assert.match(r.notices[0], /^This provider doesn't publish a live list/);
  assert.equal(r.status, 'AssemblyAI has no API that lists its speech-to-text models, so this list is not live.');
  assert.deepEqual(labels(r), ['universal-2', 'assemblyai-stt-3-7']);
});

test('while the first list loads the box says so', () => {
  const r = modelOptions(null, 'stt', 'nova-3', fmt);
  assert.deepEqual(r.notices, ['Loading models…']);
  assert.deepEqual(labels(r), ['nova-3']);
});

test('two models with the same name are told apart by their id', () => {
  const twins = { ...gemini, models: [
    { model_id: 'gemini-2.5-flash', display_name: 'Gemini 2.5 Flash', capabilities: ['stt'], recommended_for: [] },
    { model_id: 'gemini-2.5-flash-001', display_name: 'Gemini 2.5 Flash', capabilities: ['stt'], recommended_for: [] },
    { model_id: 'nova-3', display_name: null, capabilities: ['stt'], recommended_for: [] }] };
  const all = modelOptions(twins, 'stt', '', fmt).groups.flatMap((g) => g.options.map((o) => o.label));
  assert.deepEqual(all.sort(), ['Gemini 2.5 Flash (gemini-2.5-flash)', 'Gemini 2.5 Flash (gemini-2.5-flash-001)', 'nova-3']);
});

test('families A–Z, newest version first inside each family', () => {
  const ids = ['openai/gpt-4.1-mini', 'anthropic/claude-sonnet-4.5', 'openai/gpt-5', 'anthropic/claude-opus-4.1', 'google/gemini-3-pro-preview', 'google/gemini-2.5-flash'];
  const list = { ...gemini, models: ids.map((id) => ({ model_id: id, display_name: id, capabilities: ['llm'], recommended_for: [] })) };
  assert.deepEqual(labels(modelOptions(list, 'llm', '', fmt)), [
    'anthropic/claude-opus-4.1', 'anthropic/claude-sonnet-4.5', 'google/gemini-3-pro-preview', 'google/gemini-2.5-flash', 'openai/gpt-5', 'openai/gpt-4.1-mini']);
});
