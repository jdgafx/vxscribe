import { send, downloadTranscript, micPermission, el, elapsed } from './lib/ui.js';
import { stamp } from './lib/transcript.js';

const root = document.getElementById('app');
let current = null;
let levels = null;
let problem = '';

async function activeTab() {
  const [tab] = await chrome.tabs.query({ active: true, currentWindow: true });
  return tab;
}

async function needMic() {
  if ((await micPermission()) === 'granted') return false;
  await chrome.tabs.create({ url: chrome.runtime.getURL('permission.html') });
  return true;
}

async function act(fn) {
  problem = '';
  try {
    await fn();
  } catch (err) {
    problem = err.message || String(err);
  }
  await refresh();
}

async function startMeeting() {
  if (await needMic()) return;
  const tab = await activeTab();
  // Must run here, in the click on the extension: Chrome grants tab audio only after the user
  // invokes the extension on that tab.
  const streamId = await chrome.tabCapture.getMediaStreamId({ targetTabId: tab.id });
  await send('start', { mode: 'meeting', streamId, tab: { id: tab.id, title: tab.title, url: tab.url } });
}

async function startDictation() {
  if (await needMic()) return;
  const tab = await activeTab().catch(() => null);
  await send('start', { mode: 'dictation', tab: { title: 'Dictation', url: tab?.url ?? null } });
}

async function attachTab() {
  const tab = await activeTab();
  const streamId = await chrome.tabCapture.getMediaStreamId({ targetTabId: tab.id });
  await send('attach-tab', { streamId, tab: { id: tab.id } });
}

async function resumeRecording() {
  if (await needMic()) return;
  const s = current.activeSession;
  let streamId = null;
  let tab = null;
  if (s.mode === 'meeting') {
    tab = await activeTab();
    streamId = await chrome.tabCapture.getMediaStreamId({ targetTabId: tab.id });
  }
  await send('resume', { capture: true, streamId, tab: tab && { id: tab.id } });
}

function meters(live) {
  if (!levels || !live) return null;
  const names = live.session?.mode === 'meeting' ? ['Me (mic)', 'Meeting tab'] : ['Mic'];
  return el(
    'div',
    { class: 'stack' },
    names.map((name, i) => {
      const pct = Math.min(100, Math.round(Math.sqrt(levels.rms[i] || 0) * 220));
      const m = el('div', { class: `meter${levels.speaking[i] ? ' speaking' : ''}` }, el('i', { style: `width:${pct}%` }));
      return el('div', { class: 'row small' }, el('span', { style: 'width:84px' }, name), m);
    }),
  );
}

function lastLines(live) {
  const paras = (live?.paragraphs || []).slice(-3);
  if (!paras.length) return el('p', { class: 'muted small' }, 'Listening… words appear here as they are recognised.');
  return el(
    'div',
    { class: 'transcript lines small' },
    paras.map((p) => el('p', { class: p.interim ? 'interim' : '' }, el('span', { class: 'when' }, stamp(p.start)), el('span', { class: 'who' }, `${p.label}:`), p.text)),
  );
}

function render() {
  const s = current;
  const live = s?.live;
  const active = s?.activeSession;
  const kids = [el('h1', {}, el('img', { src: 'icons/icon32.png', alt: '' }), 'VX Scribe')];

  if (!active) {
    kids.push(
      el(
        'div',
        { class: 'card stack' },
        el('button', { class: 'primary wide', id: 'start-meeting', onclick: () => act(startMeeting) }, 'Record this meeting tab + my mic'),
        el('button', { class: 'wide', id: 'start-dictation', onclick: () => act(startDictation) }, 'Dictate (mic only)'),
        el('p', { class: 'muted small' }, 'No bot joins. Your mic is “Me”; the tab’s audio is the other speakers.'),
      ),
    );
  } else {
    const state = active.state;
    const dg = live?.deepgram;
    const statusText =
      state === 'interrupted'
        ? 'Interrupted (browser or extension restarted)'
        : state === 'stopping' || live?.status === 'saving'
          ? 'Saving…'
          : `Recording ${active.mode === 'meeting' ? 'meeting' : 'dictation'} · ${elapsed(active.startedAt)}`;
    const card = el(
      'div',
      { class: 'card stack' },
      el('div', { class: 'status', id: 'status' }, el('span', { class: `dot ${state === 'recording' ? 'rec' : 'warn'}` }), statusText),
      el('div', { class: 'small muted', id: 'title' }, active.title),
    );
    if (live?.stats) {
      const unconfirmed = live.stats.unconfirmedFrames;
      card.append(
        el(
          'div',
          { class: 'small' },
          live.stats.connected ? el('span', { class: 'status' }, el('span', { class: 'dot ok' }), 'Daemon connected') : el('span', { class: 'status' }, el('span', { class: 'dot warn' }), 'Daemon unreachable, buffering locally'),
          unconfirmed > 10 ? ` · ${(unconfirmed / 10).toFixed(0)} s saved locally, not yet on disk` : '',
        ),
      );
    }
    if (dg && dg.deepgram !== 'connected') card.append(el('div', { class: 'small' }, `Transcription: ${dg.deepgram}${dg.message ? ` (${dg.message})` : ''}`));
    if (live?.tabEnded) card.append(el('div', { class: 'small error' }, 'The meeting tab stopped; the mic is still recording.'), el('button', { onclick: () => act(attachTab) }, 'Attach the current tab'));
    const m = meters(live);
    if (m) card.append(m);
    if (live) card.append(lastLines(live));
    const buttons = el('div', { class: 'row' });
    if (state === 'interrupted') {
      buttons.append(el('button', { class: 'primary', onclick: () => act(resumeRecording) }, 'Resume recording'));
      buttons.append(el('button', { onclick: () => act(() => send('resume', { capture: false, finish: true })) }, 'Finish & save'));
    } else if (state === 'recording') {
      buttons.append(el('button', { class: 'danger', id: 'stop', onclick: () => act(() => send('stop')) }, 'Stop & save'));
    }
    buttons.append(el('button', { onclick: () => openPanel() }, 'Live transcript'));
    card.append(buttons);
    kids.push(card);
  }

  const last = s?.lastSession;
  if (last && !active) {
    kids.push(
      el(
        'div',
        { class: 'card stack' },
        el('div', { class: 'small' }, el('b', {}, 'Saved: '), last.title, last.transcribed === false ? ' (transcribing in the daemon)' : ''),
        el(
          'div',
          { class: 'row' },
          el('button', { onclick: () => act(() => downloadTranscript(last.id, 'txt')) }, 'Export .txt'),
          el('button', { onclick: () => act(() => downloadTranscript(last.id, 'md')) }, 'Export .md'),
          el('button', { onclick: () => openPanel() }, 'History'),
        ),
      ),
    );
  }
  if (s && !s.paired) kids.push(el('p', { class: 'small muted' }, 'Not paired yet; starting a recording pairs automatically, or see ', el('a', { href: 'options.html', target: '_blank' }, 'Options'), '.'));
  if (problem) kids.push(el('p', { class: 'error small', id: 'problem' }, problem));
  root.replaceChildren(...kids);
}

async function openPanel() {
  const win = await chrome.windows.getCurrent();
  await chrome.sidePanel.open({ windowId: win.id }).catch(() => chrome.tabs.create({ url: chrome.runtime.getURL('panel.html') }));
}

async function refresh() {
  try {
    current = await send('state');
  } catch (err) {
    problem = err.message;
  }
  render();
}

chrome.runtime.onMessage.addListener((msg) => {
  if (msg.type === 'live-event' && msg.event.type === 'levels') levels = msg.event;
});
refresh();
setInterval(refresh, 700);
