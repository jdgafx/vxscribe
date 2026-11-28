// Service worker: pairs with the local daemon, owns the offscreen document that records, and
// relays between the popup / side panel and that document. Nothing important lives in globals
// here (a service worker can be stopped at any time): the active session is in storage and the
// recording itself runs in the offscreen document.

const OFFSCREEN = 'offscreen.html';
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
    title: tab?.title || (mode === 'meeting' ? 'Browser meeting' : 'Dictation'),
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
  if (!reply.ok) {
    await chrome.storage.local.remove('activeSession');
    await closeOffscreenIfIdle();
    throw new Error(reply.error);
  }
  return { session };
}

/** After a browser or extension restart: upload what was buffered; recording waits for the user. */
async function recoverInterrupted() {
  const active = await getLocal('activeSession');
  if (!active || active.state === 'stopping') {
    if (active) await resume({ capture: false, finish: true }).catch((e) => logError(e));
    return;
  }
  await chrome.storage.local.set({ activeSession: { ...active, state: 'interrupted' } });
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
  if (!reply.ok) throw new Error(reply.error);
  return reply;
}

async function stop() {
  const active = await getLocal('activeSession');
  if (!active) throw new Error('Nothing is recording.');
  await chrome.storage.local.set({ activeSession: { ...active, state: 'stopping' } });
  if (!(await hasOffscreen())) return resume({ capture: false, finish: true });
  const reply = await toOffscreen({ type: 'stop' });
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
}

async function state() {
  const [activeSession, lastSession, daemon] = await Promise.all([getLocal('activeSession'), getLocal('lastSession'), getLocal('daemon')]);
  let live = null;
  if (await hasOffscreen()) live = await toOffscreen({ type: 'snapshot' }).catch(() => null);
  const { errors = [] } = await chrome.storage.session.get('errors');
  return { activeSession, lastSession, paired: Boolean(daemon), daemonUrl: daemon?.url, live, errors };
}

const handlers = {
  start,
  stop,
  state,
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

chrome.runtime.onMessage.addListener((msg, _sender, sendResponse) => {
  if (msg.target === 'offscreen') return false;
  if (msg.type === 'live-event') {
    if (msg.event?.type === 'finalized') onFinalized(msg.event).catch((e) => logError(e));
    return false;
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
chrome.runtime.onInstalled.addListener(() => recoverInterrupted().catch((e) => logError(e)));
