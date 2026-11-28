import { send, micPermission } from './lib/ui.js';

const $ = (id) => document.getElementById(id);

async function show() {
  const { daemon, settings = {} } = await chrome.storage.local.get(['daemon', 'settings']);
  $('pair-status').textContent = daemon ? `Paired with ${daemon.url} (${daemon.via === 'native' ? 'automatically' : 'token entered here'}).` : 'Not paired.';
  $('url').value = daemon?.url || 'http://127.0.0.1:47821';
  $('gate-mic').checked = settings.gateMic !== false;
  $('gate-tab').checked = settings.gateTab !== false;
  $('mic-status').textContent = `Microphone permission: ${await micPermission()}.`;
}

function say(id, text, bad = false) {
  $(id).textContent = text;
  $(id).className = bad ? 'error small' : 'small';
}

$('pair').addEventListener('click', async () => {
  try {
    const r = await send('pair');
    say('pair-result', `Paired with ${r.url}.`);
  } catch (err) {
    say('pair-result', err.message, true);
  }
  show();
});

$('save-token').addEventListener('click', async () => {
  const url = $('url').value.trim().replace(/\/$/, '');
  const token = $('token').value.trim();
  if (!/^http:\/\/(127\.0\.0\.1|localhost):\d+$/.test(url)) return say('pair-result', 'The daemon URL must be http://127.0.0.1:<port> on this computer.', true);
  if (token.length < 40) return say('pair-result', 'That does not look like the owner token (43 characters).', true);
  await chrome.storage.local.set({ daemon: { url, token, via: 'manual' } });
  $('token').value = '';
  try {
    await send('daemon');
    say('pair-result', 'Saved and checked: the daemon accepted the token.');
  } catch (err) {
    say('pair-result', err.message, true);
  }
  show();
});

for (const id of ['gate-mic', 'gate-tab']) {
  $(id).addEventListener('change', async () => {
    await chrome.storage.local.set({ settings: { gateMic: $('gate-mic').checked, gateTab: $('gate-tab').checked } });
    say('gate-result', 'Saved. Applies to the next recording.');
  });
}

$('mic').addEventListener('click', async () => {
  try {
    const s = await navigator.mediaDevices.getUserMedia({ audio: true });
    s.getTracks().forEach((t) => t.stop());
  } catch (err) {
    say('mic-status', `Microphone not allowed: ${err.message}`, true);
    return;
  }
  show();
});

show();
