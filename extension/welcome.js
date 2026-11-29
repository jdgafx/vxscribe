// First-run page (opened on install, and from the popup's "Setup & mic test"). Nothing here opens
// the microphone until "Test microphone" is pressed, and the test releases it on every path.
// The Deepgram key is only ever typed here and sent to the local VX Scribe app; it is never kept
// in the extension and never written to a log.

import { send, daemon, el } from './lib/ui.js';
import { deepgramKey, keyProblem, verifyHttpProblem, readVerify, micVerdict, notesNeed } from './lib/setup.js';
import { stopStreams, closeContexts } from './lib/media.js';

const $ = (id) => document.getElementById(id);
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

function say(id, text, kind = '') {
  $(id).textContent = text;
  $(id).className = `small${kind ? ` ${kind}` : ''}`;
}
function done(stepId, ok) {
  $(stepId).classList.toggle('done', Boolean(ok));
}

/** POST to the daemon; returns { status, body } and never throws on an HTTP error. */
async function post(path, payload) {
  const d = await daemon();
  const res = await fetch(`${d.url}${path}`, {
    method: 'POST',
    headers: { Authorization: `Bearer ${d.token}`, 'Content-Type': 'application/json' },
    body: JSON.stringify(payload),
  });
  let body = null;
  try {
    body = await res.json();
  } catch {}
  return { status: res.status, body };
}

// 1. Daemon ---------------------------------------------------------------------------------

let connected = false;

async function connect() {
  say('daemon-status', 'Connecting…');
  $('daemon-retry').hidden = true;
  try {
    const d = await send('daemon');
    connected = true;
    say('daemon-status', `Connected to VX Scribe at ${d.url}.`, 'ok');
    done('step-daemon', true);
    await loadKey();
  } catch (err) {
    connected = false;
    done('step-daemon', false);
    say('daemon-status', `${err.message}`, 'error');
    $('daemon-retry').hidden = false;
    say('key-result', 'Connect to VX Scribe first (step 1).', 'muted');
  }
}

// 2. Deepgram key ---------------------------------------------------------------------------

async function loadKey() {
  const d = await daemon();
  const res = await fetch(`${d.url}/api/settings`, { headers: { Authorization: `Bearer ${d.token}` } });
  if (!res.ok) {
    say('key-result', verifyHttpProblem(res.status), 'error');
    return;
  }
  const settings = await res.json();
  const notes = notesNeed(settings);
  $('notes-status').hidden = !notes;
  $('open-settings').hidden = !notes;
  $('notes-status').textContent = notes || '';
  const key = deepgramKey(settings);
  $('key-found').hidden = !key.configured;
  $('key-form').hidden = key.configured;
  if (key.configured) {
    $('key-where').textContent = `(${key.where}). Test it to make sure Deepgram still accepts it.`;
    say('key-result', '');
  } else {
    say('key-result', 'No Deepgram key on this computer yet. Paste one above.');
  }
}

async function verify(apiKey) {
  say('key-result', 'Asking Deepgram…');
  const { status, body } = await post('/api/providers/verify', apiKey ? { vendor: 'deepgram', api_key: apiKey } : { vendor: 'deepgram' });
  const answer = readVerify(status, body);
  say('key-result', answer.text, answer.kind);
  done('step-key', answer.ok);
  return answer.ok;
}

$('key-test').addEventListener('click', async () => {
  $('key-test').disabled = true;
  try {
    await verify(null);
  } catch (err) {
    say('key-result', `Could not check the key: ${err.message}`, 'error');
  } finally {
    $('key-test').disabled = false;
  }
});

$('key-replace').addEventListener('click', () => {
  $('key-form').hidden = false;
  $('key-input').focus();
});

$('key-form').addEventListener('submit', async (e) => {
  e.preventDefault();
  const typed = $('key-input').value.trim();
  const problem = keyProblem(typed);
  if (problem) return say('key-result', problem, 'error');
  if (!connected) return say('key-result', 'Connect to VX Scribe first (step 1).', 'error');
  $('key-save').disabled = true;
  try {
    if (await verify(typed)) {
      $('key-input').value = '';
      await loadKey();
      say('key-result', 'Deepgram accepted the key. Saved in VX Scribe.', 'ok');
      done('step-key', true);
    }
  } catch (err) {
    say('key-result', `Could not check the key: ${err.message}`, 'error');
  } finally {
    $('key-save').disabled = false;
  }
});

$('daemon-retry').addEventListener('click', () => connect());

// The daemon's own settings page, signed in the way `vxscribe open` signs it in.
$('open-settings').addEventListener('click', async () => {
  const d = await daemon();
  await chrome.tabs.create({ url: `${d.url}/#token=${encodeURIComponent(d.token)}` });
});

// 3. Microphone test ------------------------------------------------------------------------

let mic = null; // { stream, ctx, timer } while the test holds the microphone

async function releaseMic() {
  const m = mic;
  mic = null;
  if (!m) return;
  clearInterval(m.timer);
  stopStreams(m.stream);
  await closeContexts(m.ctx);
}
// Leaving the page mid-test lets go of the microphone too.
window.addEventListener('pagehide', () => {
  releaseMic();
});

function recordFor(stream, ms) {
  return new Promise((resolve, reject) => {
    const chunks = [];
    const rec = new MediaRecorder(stream);
    rec.ondataavailable = (e) => e.data.size && chunks.push(e.data);
    rec.onerror = (e) => reject(e.error || new Error('recording failed'));
    rec.onstop = () => resolve(new Blob(chunks, { type: rec.mimeType || 'audio/webm' }));
    rec.start();
    setTimeout(() => rec.state !== 'inactive' && rec.stop(), ms);
  });
}

async function micTest() {
  const btn = $('mic-test');
  btn.disabled = true;
  document.body.dataset.micTest = 'running';
  $('mic-playback').hidden = true;
  say('mic-result', '');
  let peak = 0;
  let clip = null;
  let stream = null;
  try {
    say('mic-phase', 'Opening the microphone…');
    stream = await navigator.mediaDevices.getUserMedia({
      audio: { echoCancellation: true, noiseSuppression: true, autoGainControl: true, channelCount: 1 },
      video: false,
    });
    const ctx = new AudioContext();
    mic = { stream, ctx, timer: null };
    const analyser = ctx.createAnalyser();
    analyser.fftSize = 2048;
    ctx.createMediaStreamSource(stream).connect(analyser);
    const buf = new Float32Array(analyser.fftSize);
    mic.timer = setInterval(() => {
      analyser.getFloatTimeDomainData(buf);
      const rms = Math.sqrt(buf.reduce((a, v) => a + v * v, 0) / buf.length);
      peak = Math.max(peak, rms);
      $('mic-level').style.width = `${Math.min(100, Math.round(Math.sqrt(rms) * 220))}%`;
    }, 50);
    say('mic-phase', 'Listening: speak and watch the bar move.');
    await sleep(4000);
    say('mic-phase', 'Recording 3 seconds: say a short sentence.');
    clip = await recordFor(stream, 3000);
  } catch (err) {
    say('mic-result', `Microphone test failed: ${err.message}. If Chrome blocked it, allow the microphone for VX Scribe in the address bar and try again.`, 'error');
  } finally {
    await releaseMic();
    stopStreams(stream);
    $('mic-level').style.width = '0%';
    btn.disabled = false;
  }
  const released = !stream || stream.getTracks().every((t) => t.readyState === 'ended');
  document.body.dataset.micReleased = String(released);
  if (!clip) {
    document.body.dataset.micTest = 'failed';
    say('mic-phase', released ? 'Microphone closed.' : 'The microphone could not be closed.');
    return;
  }
  const verdict = micVerdict(peak);
  document.body.dataset.micPeak = peak.toFixed(4);
  document.body.dataset.micClipBytes = String(clip.size);
  say('mic-phase', `Microphone closed. Playing back what it heard (${(clip.size / 1024).toFixed(0)} KB)…`);
  say('mic-result', verdict.text, verdict.ok ? 'ok' : 'error');
  done('step-mic', verdict.ok);
  const player = $('mic-playback');
  player.hidden = false;
  player.src = URL.createObjectURL(clip);
  try {
    await player.play();
  } catch {
    say('mic-phase', 'Microphone closed. Press play to hear what it recorded.');
  }
  document.body.dataset.micTest = verdict.ok ? 'passed' : 'quiet';
}

$('mic-test').addEventListener('click', () => micTest());

// 4. Tab audio and the toolbar button -------------------------------------------------------

async function tabStep() {
  const granted = await chrome.permissions.contains({ permissions: ['tabCapture'] });
  $('tab-status').replaceChildren(
    granted
      ? el('span', {}, el('span', { class: 'pill good' }, 'Allowed'), ' Chrome needs nothing more here. It lets VX Scribe hear a tab only when you click the VX Scribe button while that tab is open, then shows its own “captured” mark on the tab until you press Stop.')
      : el('span', { class: 'error' }, 'Tab capture is not allowed for this extension. Reinstall VX Scribe.'),
  );
  done('step-tab', granted);
  let pinned = null;
  try {
    pinned = (await chrome.action.getUserSettings()).isOnToolbar;
  } catch {}
  $('pin-status').textContent =
    pinned === true
      ? 'VX Scribe is pinned to the toolbar, so its red REC light is visible while recording.'
      : 'Pin VX Scribe to the toolbar (puzzle-piece icon, then the pin) so its red REC light is always visible while recording.';
}

tabStep();
connect();
