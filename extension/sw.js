// Service worker: pairs with the local daemon, owns the offscreen document that records, and
// relays between the popup / side panel and that document. Nothing important lives in globals
// here (a service worker can be stopped at any time): the active session is in storage and the
// recording itself runs in the offscreen document.

import { lightFor } from './lib/light.js';
import { handleCopilotAction, initCopilotBridge } from './lib/copilot.js';

const OFFSCREEN = 'offscreen.html';
const WELCOME = 'welcome.html';
const HOST = 'com.vxscribe.daemon';
const DEFAULT_SETTINGS = { gateMic: true, gateTab: true };

async function getLocal(key) {
  return (await chrome.storage.local.get(key))[key];
}

async function logError(message, source = 'service-worker') {
  const { errors = [] } = await chrome.storage.session.get('errors');
  errors.push({ at: new Date().toISOString(), source, message: String(message).slice(0, 500) });
  await chrome.storage.session.set({ errors: errors.slice(-50) });
}

self.addEventListener('error', (e) => logError(e.message || e));
self.addEventListener('unhandledrejection', (e) => logError(e.reason?.stack || e.reason));

/** Ask the native host (vxscribe extension-host) for the daemon URL and owner token. */
async function pair() {
  let reply;
  try {
    reply = await chrome.runtime.sendNativeMessage(HOST, { type: 'pair' });
  } catch (err) {
    return {
      ok: false,
      error: `Could not reach the VX Scribe pairing helper (${err.message}). Run "vxscribe install-extension-host" once, or paste the daemon token in Options.`,
    };
  }
  if (!reply?.ok) return { ok: false, error: reply?.error || 'pairing was refused' };
  await chrome.storage.local.set({ daemon: { url: reply.url, token: reply.token, via: 'native' } });
  return { ok: true, url: reply.url };
}

async function health(daemon) {
  try {
    const res = await fetch(`${daemon.url}/api/health`, { headers: { Authorization: `Bearer ${daemon.token}` } });
    return { status: res.status, ok: res.ok };
  } catch (err) {
    return { status: 0, ok: false, error: String(err) };
  }
}

/** A paired, reachable daemon, or a clear error. Re-pairs once if the token was refused. */
async function ensureDaemon() {
  let daemon = await getLocal('daemon');
  if (!daemon) {
    const paired = await pair();
    if (!paired.ok) throw new Error(paired.error);
    daemon = await getLocal('daemon');
  }
  let h = await health(daemon);
  if (h.status === 401 && daemon.via === 'native') {
    const paired = await pair();
    if (!paired.ok) throw new Error(paired.error);
    daemon = await getLocal('daemon');
    h = await health(daemon);
  }
  if (h.status === 401) throw new Error('The daemon refused the saved token. Pair again in Options.');
  if (!h.ok) throw new Error(`The VX Scribe daemon is not reachable at ${daemon.url} (is vxscribe.service running?).`);
  return daemon;
}

async function hasOffscreen() {
  const contexts = await chrome.runtime.getContexts({ contextTypes: ['OFFSCREEN_DOCUMENT'] });
  return contexts.length > 0;
}

async function ensureOffscreen() {
  if (await hasOffscreen()) return;
  await chrome.offscreen.createDocument({
    url: OFFSCREEN,
    reasons: ['USER_MEDIA'],
    justification: 'Records the microphone and the meeting tab for live transcription.',
  });
}

/** Close the offscreen document when no recording is open in it (nothing to save or upload),
 *  so no recorder page lingers after a failed start. */
async function closeOffscreenIfIdle() {
  if (!(await hasOffscreen())) return;
  const snap = await chrome.runtime.sendMessage({ target: 'offscreen', type: 'snapshot' }).catch(() => null);
  if (snap?.ok && !snap.session) await chrome.offscreen.closeDocument().catch(() => {});
}

/** Send to the offscreen document, waiting for it to finish loading. */
async function toOffscreen(msg) {
  for (let i = 0; i < 40; i++) {
    try {
      const reply = await chrome.runtime.sendMessage({ ...msg, target: 'offscreen' });
      if (reply !== undefined) return reply;
    } catch (err) {
      if (!String(err).includes('Receiving end does not exist')) throw err;
    }
    await new Promise((r) => setTimeout(r, 50));
  }
  throw new Error('the recorder did not start');
}

// The recording light (badge, icon, tooltip). `micOpen` (session storage) is set when the
// recorder's start reply says the microphone is open and cleared when its stop reply says it has
// been released, so the light follows the microphone itself, not the button press.
async function setMicOpen(open) {
  await chrome.storage.session.set({ micOpen: Boolean(open) });
  return syncLight();
}

async function syncLight() {
  const active = await getLocal('activeSession');
  let { micOpen = false } = await chrome.storage.session.get('micOpen');
  // The recorder page went away (closed, crashed): it released the microphone on the way out.
  if (micOpen && !(await hasOffscreen())) {
    micOpen = false;
    await chrome.storage.session.set({ micOpen: false });
  }
  const light = lightFor(active, micOpen);
  await Promise.all([
    chrome.action.setBadgeText({ text: light.text }),
    chrome.action.setBadgeBackgroundColor({ color: light.color }),
    chrome.action.setBadgeTextColor({ color: '#ffffff' }),
    chrome.action.setIcon({ path: light.icon }),
    chrome.action.setTitle({ title: light.title }),
  ]);
  return light;
}

/** Tabs Chrome itself shows as captured right now (its own tab-capture indicator). */
async function capturedTabs() {
  try {
    const list = await chrome.tabCapture.getCapturedTabs();
    return list.filter((c) => c.status === 'active' || c.status === 'pending').map((c) => c.tabId);
  } catch {
    return [];
  }
}

async function settings() {
  return { ...DEFAULT_SETTINGS, ...((await getLocal('settings')) || {}) };
}

async function start({ mode, streamId, tab }) {
  if (await getLocal('activeSession')) throw new Error('A recording is already running. Stop it first.');
  if (mode === 'meeting' && !streamId) throw new Error('No tab audio stream was granted for this tab.');
  const daemon = await ensureDaemon();
  await ensureOffscreen();
  const session = {
    id: crypto.randomUUID(),
    mode,
    title: tab?.title || ({ meeting: 'Browser tab', think: 'Think out loud' }[mode] ?? 'Dictation'),
    url: tab?.url || null,
    tabId: tab?.id ?? null,
    startedAt: new Date().toISOString(),
  };
  await chrome.storage.local.set({ activeSession: { ...session, state: 'recording' } });
  let reply;
  try {
    reply = await toOffscreen({ type: 'start', session, daemon, streamId, settings: await settings() });
  } catch (err) {
    reply = { ok: false, error: err.message || String(err) };
  }
  const now = await getLocal('activeSession');
  if (!reply.ok) {
    // Stop was pressed while the microphone was opening: that session is being saved, or already
    // is (its recorder page may have closed before this start could answer). Not a failed start.
    const last = await getLocal('lastSession');
    if (last?.id === session.id || (now?.id === session.id && now.state === 'stopping')) {
      await setMicOpen(false);
      return { session, stopped: true };
    }
    await chrome.storage.local.remove('activeSession');
    await closeOffscreenIfIdle();
    await setMicOpen(false);
    throw new Error(reply.error);
  }
  // Stop pressed while the microphone was opening: the recorder closed it again and is saving.
  const recording = !reply.stopped && now?.id === session.id && now.state === 'recording';
  await setMicOpen(recording);
  return { session, stopped: !recording };
}

/** After a browser or extension restart: upload what was buffered; recording waits for the user. */
async function recoverInterrupted() {
  const active = await getLocal('activeSession');
  if (!active || active.state === 'stopping') {
    if (active) await resume({ capture: false, finish: true }).catch((e) => logError(e));
    return;
  }
  await chrome.storage.local.set({ activeSession: { ...active, state: 'interrupted' } });
  await setMicOpen(false);
  try {
    const daemon = await ensureDaemon();
    await ensureOffscreen();
    await toOffscreen({ type: 'resume', session: active, daemon, capture: false, settings: await settings() });
  } catch (err) {
    await logError(`could not upload the interrupted recording yet: ${err.message}`);
  }
}

async function resume({ capture, finish, streamId, tab }) {
  const active = await getLocal('activeSession');
  if (!active) throw new Error('There is no interrupted recording.');
  const daemon = await ensureDaemon();
  await ensureOffscreen();
  const state = finish ? 'stopping' : 'recording';
  const session = { ...active, tabId: tab?.id ?? active.tabId };
  await chrome.storage.local.set({ activeSession: { ...session, state } });
  const reply = await toOffscreen({ type: 'resume', session, daemon, capture, finish, streamId, settings: await settings() });
  if (!reply.ok) {
    await syncLight();
    throw new Error(reply.error);
  }
  await setMicOpen(Boolean(capture) && !finish);
  return reply;
}

async function stop() {
  const active = await getLocal('activeSession');
  if (!active) throw new Error('Nothing is recording.');
  await chrome.storage.local.set({ activeSession: { ...active, state: 'stopping' } });
  if (!(await hasOffscreen())) return resume({ capture: false, finish: true });
  const reply = await toOffscreen({ type: 'stop' });
  // The recorder answers only after every track is stopped and its audio contexts are closed.
  await setMicOpen(false);
  if (!reply.ok) throw new Error(reply.error);
  return reply;
}

async function onFinalized(event) {
  const active = await getLocal('activeSession');
  if (active && active.id === event.session_id) {
    await chrome.storage.local.set({
      lastSession: { ...active, state: 'saved', meetingId: event.meeting_id, transcribed: event.transcribed, endedAt: new Date().toISOString() },
    });
    await chrome.storage.local.remove('activeSession');
  }
  if (await hasOffscreen()) await chrome.offscreen.closeDocument().catch(() => {});
  await syncLight();
}

async function daemonSettings() {
  const daemon = await ensureDaemon();
  const res = await fetch(`${daemon.url}/api/settings`, {
    headers: { Authorization: `Bearer ${daemon.token}` },
  });
  if (!res.ok) throw new Error(`HTTP ${res.status}`);
  return res.json();
}

async function setAutoRecord({ enabled }) {
  const daemon = await ensureDaemon();
  const res = await fetch(`${daemon.url}/api/settings`, {
    method: 'POST',
    headers: {
      Authorization: `Bearer ${daemon.token}`,
      'Content-Type': 'application/json',
    },
    body: JSON.stringify({ auto_detect_meetings: Boolean(enabled) }),
  });
  const data = await res.json().catch(() => ({}));
  if (!res.ok) throw new Error(data.error || `HTTP ${res.status}`);
  if (data.auto_detect_meetings) reportMeetingTabsSoon();
  return { autoDetectMeetings: Boolean(data.auto_detect_meetings) };
}

let hintTimer = null;
async function reportMeetingTabs() {
  try {
    const daemon = await getLocal('daemon');
    if (!daemon?.url || !daemon?.token) return;
    const tabs = await chrome.tabs.query({});
    const payload = tabs
      .filter((t) => /^https?:\/\//i.test(t.url || ''))
      .map((t) => ({
        title: t.title || '',
        url: t.url || '',
        audible: Boolean(t.audible),
      }));
    await fetch(`${daemon.url}/api/autodetect/browser`, {
      method: 'POST',
      headers: {
        Authorization: `Bearer ${daemon.token}`,
        'Content-Type': 'application/json',
      },
      body: JSON.stringify({ tabs: payload }),
    });
  } catch {
    // Daemon may not be running yet; ignore silently until next tab event.
  }
}

function reportMeetingTabsSoon() {
  if (hintTimer) clearTimeout(hintTimer);
  hintTimer = setTimeout(() => {
    hintTimer = null;
    reportMeetingTabs();
  }, 800);
}

async function state() {
  const [activeSession, lastSession, daemon] = await Promise.all([getLocal('activeSession'), getLocal('lastSession'), getLocal('daemon')]);
  let live = null;
  if (await hasOffscreen()) live = await toOffscreen({ type: 'snapshot' }).catch(() => null);
  let autoDetectMeetings = null;
  try {
    const cfg = await daemonSettings();
    autoDetectMeetings = Boolean(cfg.auto_detect_meetings);
  } catch {
    autoDetectMeetings = null;
  }
  const { errors = [] } = await chrome.storage.session.get('errors');
  const light = await syncLight();
  return { activeSession, lastSession, paired: Boolean(daemon), daemonUrl: daemon?.url, live, errors, light, capturedTabs: await capturedTabs(), autoDetectMeetings };
}

const handlers = {
  start,
  stop,
  state,
  'set-auto-record': setAutoRecord,
  pair: () => pair(),
  daemon: () => ensureDaemon(),
  resume,
  'attach-tab': async ({ streamId, tab }) => {
    const reply = await toOffscreen({ type: 'attach-tab', streamId, tabId: tab?.id });
    if (!reply.ok) throw new Error(reply.error);
    // The recording now follows this tab: closing it (not the old one) is what ends the meeting.
    const active = await getLocal('activeSession');
    if (active && tab?.id != null) await chrome.storage.local.set({ activeSession: { ...active, tabId: tab.id } });
    return reply;
  },
  log: ({ message, source }) => logError(message, source),
};

chrome.runtime.onMessage.addListener((msg, sender, sendResponse) => {
  if (msg.target === 'offscreen') return false;
  if (msg.type === 'live-event') {
    if (msg.event?.type === 'finalized') onFinalized(msg.event).catch((e) => logError(e));
    return false;
  }
  if (typeof msg.type === 'string' && msg.type.startsWith('copilot-')) {
    Promise.resolve(handleCopilotAction(msg, sender))
      .then((result) => sendResponse({ ok: true, ...(result || {}) }))
      .catch((err) => {
        logError(err.message || err, 'copilot');
        sendResponse({ ok: false, error: err.message || String(err) });
      });
    return true;
  }
  const handler = handlers[msg.type];
  if (!handler) return false;
  Promise.resolve(handler(msg))
    .then((result) => sendResponse({ ok: true, ...(result || {}) }))
    .catch((err) => {
      logError(err.message || err);
      sendResponse({ ok: false, error: err.message || String(err) });
    });
  return true;
});

// The meeting tab was closed: the meeting is over. Stop and save, so the recording and its
// transcript are made and the microphone is released, instead of recording the mic on its own
// until someone presses Stop. (A tab that only navigates keeps recording.)
chrome.tabs.onRemoved.addListener(async (tabId) => {
  try {
    const active = await getLocal('activeSession');
    if (!active || active.mode !== 'meeting' || active.tabId !== tabId) return;
    if (active.state !== 'recording' && active.state !== 'interrupted') return;
    if (active.state === 'interrupted') await resume({ capture: false, finish: true });
    else await stop();
  } catch (err) {
    logError(`could not save the recording after its meeting tab closed: ${err.message || err}`);
  }
});

chrome.runtime.onStartup.addListener(() => recoverInterrupted().catch((e) => logError(e)));
chrome.runtime.onInstalled.addListener((details) => {
  recoverInterrupted().catch((e) => logError(e));
  // First install only: an update or a reload of the unpacked extension never opens it again.
  if (details.reason === 'install') chrome.tabs.create({ url: chrome.runtime.getURL(WELCOME) }).catch((e) => logError(e));
});
syncLight().catch((e) => logError(e));
initCopilotBridge();
chrome.tabs.onUpdated.addListener((_tabId, info) => {
  if (info.title || info.url || typeof info.audible === 'boolean') reportMeetingTabsSoon();
});
chrome.tabs.onActivated.addListener(() => reportMeetingTabsSoon());
chrome.tabs.onRemoved.addListener(() => reportMeetingTabsSoon());
reportMeetingTabsSoon();
