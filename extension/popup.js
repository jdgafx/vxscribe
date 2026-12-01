import { send, exportSession, micPermission, el, elapsed, openDashboard } from './lib/ui.js';
import { stamp } from './lib/transcript.js';

const COPILOT_API = 'http://127.0.0.1:47830';
const root = document.getElementById('app');
let current = null;
let copilot = null;
let audioHealth = null;
let levels = null;
let problem = '';
let notice = '';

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
  notice = '';
  try {
    const said = await fn();
    if (typeof said === 'string') notice = said;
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

// Think out loud: the mic alone for as long as it takes; saved with a full transcript and an
// organized write-up (ideas by topic, decisions, to-dos, coding tasks).
async function startThink() {
  if (await needMic()) return;
  await send('start', { mode: 'think', tab: { title: 'Think out loud', url: null } });
}

async function toggleRecording() {
  const active = current?.activeSession;
  if (!active) {
    await startMeeting();
    return;
  }
  if (active.state === 'interrupted') {
    await resumeRecording();
  } else {
    await send('stop');
  }
}

async function toggleAutoRecord() {
  const cur = current?.autoDetectMeetings;
  if (typeof cur !== 'boolean') throw new Error('VX Scribe daemon is not reachable yet.');
  const res = await send('set-auto-record', { enabled: !cur });
  notice = res.autoDetectMeetings
    ? 'Auto-Record Meetings: ON (Free Local Whisper)'
    : 'Auto-Record Meetings: OFF';
}

async function toggleCopilot() {
  const tab = await activeTab().catch(() => null);
  copilot = await send('copilot-toggle', {
    tab: tab ? { id: tab.id, url: tab.url, windowId: tab.windowId } : null,
    windowId: tab?.windowId,
  });
  if (copilot?.error) throw new Error(copilot.error);
}

async function checkAudioHealth() {
  try {
    const res = await fetch(`${COPILOT_API}/api/audio-health`);
    if (res.ok) audioHealth = await res.json();
  } catch {
    audioHealth = null;
  }
}

async function fixAudioNow() {
  const res = await fetch(`${COPILOT_API}/api/audio-fix`, { method: 'POST' });
  if (!res.ok) throw new Error('Could not adjust audio settings');
  audioHealth = await res.json();
  if (audioHealth.ok) notice = `Audio ready: Mic ${Math.round(audioHealth.mic.volume * 100)}%`;
}

const MODE_NAMES = { meeting: 'Tab', dictation: 'Dictation', think: 'Think out loud' };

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
  const names = live.session?.mode === 'meeting' ? ['Me (mic)', 'Tab'] : ['Mic'];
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

function renderAudioBar() {
  if (!audioHealth) return null;
  if (audioHealth.ok) {
    const micPct = Math.round((audioHealth.mic?.volume || 0) * 100);
    return el('div', { class: 'audio-pill ok', id: 'audio-health' }, `✓ Mic ${micPct}% · Speakers OK`);
  }
  const msg = (audioHealth.warnings || ['Audio check warning']).join(' · ');
  return el(
    'div',
    { class: 'audio-pill warn', id: 'audio-health' },
    el('span', {}, `⚠ ${msg}`),
    el('button', { class: 'fix-btn', id: 'fix-audio', onclick: () => act(fixAudioNow) }, 'Fix Audio Now'),
  );
}

function render() {
  const s = current;
  const live = s?.live;
  const active = s?.activeSession;
  const copilotOn = Boolean(copilot?.enabled);
  const kids = [el('h1', {}, el('img', { src: 'icons/icon32.png', alt: '' }), 'VX Scribe')];

  const audioBar = renderAudioBar();
  if (audioBar) kids.push(audioBar);

  // Big primary controls at the very top: Toggle Recording + Toggle Live Co-Pilot
  let recBtn;
  if (!active) {
    recBtn = el(
      'button',
      { class: 'hero-btn rec-start', id: 'rec-toggle', onclick: () => act(toggleRecording) },
      'Start Recording',
    );
  } else if (active.state === 'interrupted') {
    recBtn = el(
      'button',
      { class: 'hero-btn rec-start', id: 'rec-toggle', onclick: () => act(toggleRecording) },
      'Resume Recording',
    );
  } else {
    recBtn = el(
      'button',
      { class: 'hero-btn rec-stop', id: 'rec-toggle', onclick: () => act(toggleRecording) },
      el('span', { class: 'recdot' }),
      `Stop · ${elapsed(active.startedAt)}`,
    );
  }

  const copilotBtn = el(
    'button',
    {
      class: `hero-btn ${copilotOn ? 'copilot-on' : 'copilot-off'}`,
      id: 'copilot-toggle',
      onclick: () => act(toggleCopilot),
    },
    copilotOn ? 'Live Co-Pilot: ON' : 'Live Co-Pilot: OFF',
  );

  kids.push(el('div', { class: 'card stack' }, el('div', { class: 'hero-toggles' }, recBtn, copilotBtn)));

  const autoVal = s?.autoDetectMeetings;
  const autoKnown = typeof autoVal === 'boolean';
  const autoBtn = el(
    'button',
    {
      class: `auto-sync-btn ${autoKnown ? (autoVal ? 'on' : 'off') : 'off'}`,
      id: 'auto-record-toggle',
      disabled: !autoKnown,
      onclick: () => act(toggleAutoRecord),
    },
    autoKnown
      ? autoVal
        ? '⚡ Auto-Record Meetings: ON (Free Local)'
        : '⚡ Auto-Record Meetings: OFF'
      : '⚡ Auto-Record Meetings: Daemon offline',
  );
  kids.push(el('div', { class: 'card stack' }, autoBtn));

  if (!active) {
    kids.push(
      el(
        'div',
        { class: 'card stack' },
        el(
          'div',
          { class: 'row' },
          el('button', { id: 'start-dictation', style: 'flex:1', onclick: () => act(startDictation) }, 'Mic only'),
          el(
            'button',
            {
              id: 'start-think',
              style: 'flex:1',
              title: 'Mic only, as long as you like. Saved with the full transcript and an organized write-up: ideas, decisions, to-dos, coding tasks.',
              onclick: () => act(startThink),
            },
            'Think out loud',
          ),
        ),
        el('p', { class: 'muted small' }, 'Start Recording captures this tab + your mic. Live Co-Pilot floats real-time talking points right over your call.'),
      ),
    );
  } else {
    const state = active.state;
    const dg = live?.deepgram;
    const lightOn = Boolean(s.light?.on);
    const card = el('div', { class: 'card stack' });
    if (lightOn) {
      card.append(
        el('div', { class: 'recbar', id: 'rec-light', role: 'status' }, el('span', { class: 'recdot' }), `Recording · ${elapsed(active.startedAt)}`),
      );
    } else {
      const statusText =
        state === 'interrupted'
          ? 'Not recording: interrupted (browser or extension restarted)'
          : state === 'stopping' || live?.status === 'saving'
            ? 'Stopped · saving…'
            : !live
              ? 'Not recording: the recorder closed. Stop & save keeps what was captured.'
              : 'Starting…';
      card.append(el('div', { class: 'status', id: 'status' }, el('span', { class: 'dot warn' }), statusText));
    }
    card.append(el('div', { class: 'small muted', id: 'title' }, `${MODE_NAMES[active.mode] || 'Dictation'}: ${active.title}`));
    if (lightOn && active.mode === 'meeting') {
      const captured = (s.capturedTabs || []).includes(active.tabId);
      card.append(
        el(
          'div',
          { class: 'small', id: 'tab-capture' },
          captured ? 'Microphone + this tab’s audio. Chrome also marks the tab as captured.' : 'Microphone only: the tab is not being captured.',
        ),
      );
    }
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
    if (live?.tabEnded) card.append(el('div', { class: 'small error' }, 'The recorded tab stopped; the mic is still recording.'), el('button', { onclick: () => act(attachTab) }, 'Attach the current tab'));
    const m = meters(live);
    if (m) card.append(m);
    if (live) card.append(lastLines(live));
    const buttons = el('div', { class: 'row' });
    if (state === 'interrupted') {
      buttons.append(el('button', { onclick: () => act(() => send('resume', { capture: false, finish: true })) }, 'Finish & save'));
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
        el('div', { class: 'small' }, el('b', {}, 'Last recording: '), last.title, last.transcribed === false ? ' (still transcribing in VX Scribe)' : ''),
        el('div', { class: 'small muted' }, 'Export the transcript (saves the file and copies it to the clipboard):'),
        el(
          'div',
          { class: 'row' },
          el('button', { class: 'primary', id: 'export-md', title: 'Save as Markdown and copy to the clipboard', onclick: () => act(() => exportSession(last.id, 'md')) }, 'Markdown'),
          el('button', { id: 'export-txt', title: 'Save as text and copy to the clipboard', onclick: () => act(() => exportSession(last.id, 'txt')) }, 'Text'),
          el('button', { onclick: () => openPanel() }, 'All recordings'),
        ),
      ),
    );
  }
  if (s && !s.paired) kids.push(el('p', { class: 'small muted' }, 'Not paired yet; starting a recording pairs automatically, or see ', el('a', { href: 'options.html', target: '_blank' }, 'Options'), '.'));
  if (notice) kids.push(el('p', { class: 'small ok', id: 'notice' }, notice));
  if (problem) kids.push(el('p', { class: 'error small', id: 'problem' }, problem));
  kids.push(
    el(
      'p',
      { class: 'small muted footer' },
      el('a', { href: '#', id: 'open-dashboard', title: 'Every recording with its transcript and write-up, retry, delete, Drive, settings', onclick: (e) => (e.preventDefault(), act(() => openDashboard())) }, 'Library & write-ups'),
      ' · ',
      el('a', { href: 'welcome.html', target: '_blank' }, 'Setup & mic test'),
      ' · ',
      el('a', { href: 'options.html', target: '_blank' }, 'Options'),
    ),
  );
  root.replaceChildren(...kids);
}

async function openPanel() {
  const win = await chrome.windows.getCurrent();
  await chrome.sidePanel.open({ windowId: win.id }).catch(() => chrome.tabs.create({ url: chrome.runtime.getURL('panel.html') }));
}

async function refresh() {
  try {
    const [st, cp] = await Promise.all([
      send('state'),
      send('copilot-status').catch(() => copilot),
    ]);
    current = st;
    if (cp) copilot = cp;
  } catch (err) {
    problem = err.message;
  }
  render();
}

// New words: show them now rather than at the next poll. One request at a time; words that come
// in meanwhile are picked up by one more right after it.
let refreshing = null;
let again = false;
function refreshSoon() {
  if (refreshing) {
    again = true;
    return;
  }
  refreshing = refresh().finally(() => {
    refreshing = null;
    if (again) {
      again = false;
      refreshSoon();
    }
  });
}

chrome.runtime.onMessage.addListener((msg) => {
  if (msg.type === 'live-event' && msg.event.type === 'levels') levels = msg.event;
  if (msg.type === 'live-event' && msg.event.type === 'transcript') refreshSoon();
});
checkAudioHealth().then(render);
refresh();
setInterval(refresh, 700);
