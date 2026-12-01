const $ = (id) => document.getElementById(id);
const port = chrome.runtime.connect({ name: 'vx-copilot' });
let state = null;

function render() {
  if (!state) return;
  $('dot').classList.toggle('live', Boolean(state.running));
  $('b-pin').classList.toggle('pin-on', Boolean(state.pinned));
  $('b-pin').textContent = state.pinned ? 'Pinned [P]' : 'Pin [P]';
  const lv = state.levels || {};
  $('m-them').style.width = `${Math.round((lv.them || 0) * 100)}%`;
  $('m-you').style.width = `${Math.round((lv.you || 0) * 100)}%`;

  const s = state.currentSuggestion;
  if (s && s.lead) {
    $('empty').hidden = true;
    $('sug').hidden = false;
    $('lead').textContent = s.lead;
    $('bullets').replaceChildren(...(s.bullets || []).map((b) => {
      const li = document.createElement('li');
      li.textContent = b;
      return li;
    }));
    $('ttft').textContent = s.ttft_ms ? `${Math.round(s.ttft_ms)}ms` : '';
  } else {
    $('empty').hidden = false;
    $('sug').hidden = true;
  }

  const ctxInput = $('ctx-input');
  if (document.activeElement !== ctxInput && ctxInput.value !== (state.context || '')) {
    ctxInput.value = state.context || '';
  }

  const tx = $('tx');
  tx.replaceChildren(...(state.history || []).slice(-12).map((t) => {
    const p = document.createElement('p');
    const b = document.createElement('b');
    b.style.color = t.speaker === 'THEM' ? '#38bdf8' : '#34d399';
    b.textContent = `${t.speaker}: `;
    p.append(b, t.text);
    return p;
  }));
  tx.scrollTop = tx.scrollHeight;
}

port.onMessage.addListener((msg) => {
  if (msg.type === 'copilot-state') { state = msg; render(); }
  else if (msg.type === 'copilot-levels' && state) { state.levels = msg.levels; render(); }
  else if (msg.type === 'copilot-utterance' && state) { state.history = msg.history; render(); }
  else if (msg.type === 'copilot-suggestion' && state) { state.currentSuggestion = msg.suggestion; render(); }
});

$('b-off').onclick = () => port.postMessage({ type: 'copilot-stop' });
$('b-sug').onclick = () => port.postMessage({ type: 'copilot-suggest' });
$('b-pin').onclick = () => port.postMessage({ type: 'copilot-pin' });
$('b-clr').onclick = () => port.postMessage({ type: 'copilot-clear' });
$('b-ctx').onclick = () => { $('ctx-box').hidden = !$('ctx-box').hidden; };
$('ctx-input').oninput = () => port.postMessage({ type: 'copilot-set-context', context: $('ctx-input').value });
document.addEventListener('keydown', (e) => {
  if (document.activeElement?.tagName === 'TEXTAREA') return;
  if (e.code === 'Space') { e.preventDefault(); $('b-sug').click(); }
  else if (e.key === 'p' || e.key === 'P') { e.preventDefault(); $('b-pin').click(); }
  else if (e.key === 'c' || e.key === 'C') { e.preventDefault(); $('b-clr').click(); }
  else if (e.key === 'm' || e.key === 'M') { e.preventDefault(); $('b-ctx').click(); }
});
