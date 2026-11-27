const result = document.getElementById('result');
document.getElementById('allow').addEventListener('click', async () => {
  try {
    const stream = await navigator.mediaDevices.getUserMedia({ audio: true });
    stream.getTracks().forEach((t) => t.stop());
    result.textContent = 'Done. Close this tab and press the VX Scribe button again to start.';
    result.className = 'small';
    result.id = 'result';
    document.body.dataset.granted = 'true';
  } catch (err) {
    result.textContent = `Not allowed: ${err.message}. Allow it in the address bar's site settings and try again.`;
    result.className = 'error small';
  }
});
