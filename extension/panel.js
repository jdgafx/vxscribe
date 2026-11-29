import { send, api, exportSession, el, openDashboard } from './lib/ui.js';
import { LiveTranscript, stamp } from './lib/transcript.js';

const liveBox = document.getElementById('live');
const historyBox = document.getElementById('history');
const statusBox = document.getElementById('status');
const errorBox = document.getElementById('problem');
const view = new LiveTranscript();
let sessionId = null;
let follow = true;

const wordCount = (pieces) => pieces.reduce((n, p) => n + p.text.split(/\s+/).filter(Boolean).length, 0);

function renderLive() {
  const paras = view.paragraphs();
  if (!paras.length) {
    liveBox.replaceChildren(el('p', { class: 'muted' }, sessionId ? 'Listening… the transcript appears here as people speak.' : 'Nothing is recording. Start from the VX Scribe button.'));
    return;
  }
  liveBox.replaceChildren(
    ...paras.map((p) =>
      el('p', { class: p.interim ? 'interim' : '' }, el('span', { class: 'when' }, stamp(p.start)), el('span', { class: 'who' }, `${p.label}:`), p.text),
    ),
  );
  if (follow) liveBox.lastElementChild?.scrollIntoView({ block: 'end' });
}

async function loadState() {
  const s = await send('state');
  const live = s.live;
  if (live?.session) {
    if (sessionId !== live.session.id) {
      sessionId = live.session.id;
      view.reset();
    }
    // The recorder's copy is complete (finals since the start plus current interim words), unless
    // a final arrived here while this request was on its way: then the page's own copy is newer.
    const finals = (live.paragraphs || []).filter((p) => !p.interim).map((p) => ({ ...p }));
    if (wordCount(finals) >= wordCount(view.finals)) view.finals = finals;
    statusBox.textContent = `${{ meeting: 'Tab', think: 'Think out loud' }[live.session.mode] ?? 'Dictation'}: ${live.session.title} · ${live.status}${live.stats?.connected ? '' : ' · daemon unreachable, buffering locally'}`;
  } else {
    sessionId = null;
    statusBox.textContent = s.paired ? '' : 'Not paired with the daemon yet (see Options).';
  }
  renderLive();
}

async function loadHistory() {
  try {
    const { sessions } = await (await api('/api/live/sessions')).json();
    historyBox.replaceChildren(
      el(
        'table',
        {},
        sessions.slice(0, 30).map((m) =>
          el(
            'tr',
            {},
            el('td', {}, el('div', {}, m.title), el('div', { class: 'small muted' }, `${new Date(m.started_at).toLocaleString()} · ${m.mode} · ${m.status}`)),
            el(
              'td',
              { style: 'white-space:nowrap' },
              el('button', { class: 'export-md', title: 'Save as Markdown and copy to the clipboard', onclick: () => run(() => exportSession(m.id, 'md')) }, 'Markdown'),
              ' ',
              el('button', { class: 'export-txt', title: 'Save as text and copy to the clipboard', onclick: () => run(() => exportSession(m.id, 'txt')) }, 'Text'),
              m.meeting_id ? ' ' : null,
              m.meeting_id ? el('button', { class: 'open-meeting', title: 'The meeting page: transcript, write-up, retry, delete, Drive', onclick: () => run(() => openDashboard(m.meeting_id)) }, 'Open') : null,
            ),
          ),
        ),
      ),
    );
    if (!sessions.length) historyBox.replaceChildren(el('p', { class: 'muted' }, 'No recordings yet.'));
  } catch (err) {
    historyBox.replaceChildren(el('p', { class: 'error' }, `History unavailable: ${err.message}`));
  }
}

const doneBox = document.getElementById('export-result');

async function run(fn) {
  errorBox.textContent = '';
  try {
    const said = await fn();
    if (typeof said === 'string') doneBox.textContent = said;
  } catch (err) {
    errorBox.textContent = err.message;
  }
}

chrome.runtime.onMessage.addListener((msg) => {
  if (msg.type !== 'live-event') return;
  const e = msg.event;
  if (e.type === 'transcript' && e.session_id) {
    // Words of a recording this page has not picked up yet (it started after the last state poll):
    // follow it now instead of dropping its words until the next poll; the poll fills in the rest.
    if (e.session_id !== sessionId) {
      sessionId = e.session_id;
      view.reset();
      run(loadState);
    }
    view.apply(e);
    renderLive();
  }
  if (e.type === 'finalized') {
    loadHistory();
    loadState();
  }
});
liveBox.addEventListener('scroll', () => {
  follow = liveBox.scrollTop + liveBox.clientHeight >= liveBox.scrollHeight - 30;
});
document.getElementById('export-txt').addEventListener('click', () => run(async () => exportSession(sessionId || (await send('state')).lastSession?.id, 'txt')));
document.getElementById('export-md').addEventListener('click', () => run(async () => exportSession(sessionId || (await send('state')).lastSession?.id, 'md')));

run(loadState);
run(loadHistory);
setInterval(() => run(loadState), 3000);
