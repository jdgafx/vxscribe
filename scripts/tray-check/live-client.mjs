// Streams 8 s of silence as a Think out loud session over /ws/live, like the extension does.
const [port, token] = process.argv.slice(2);
const ws = new WebSocket(`ws://127.0.0.1:${port}/ws/live`, ['vx-live', `vx-bearer.${token}`]);
ws.binaryType = 'arraybuffer';
ws.onmessage = (e) => typeof e.data === 'string' && console.log('daemon:', e.data.slice(0, 120));
ws.onerror = (e) => console.log('ws error', e.message);
ws.onopen = async () => {
  ws.send(JSON.stringify({ type: 'hello', session_id: crypto.randomUUID(), mode: 'think', title: 'Tray check think', sample_rate: 16000, frame_ms: 100 }));
  for (let seq = 0; seq < 80; seq++) {
    const f = new Uint8Array(4 + 3200);
    new DataView(f.buffer).setUint32(0, seq, true);
    ws.send(f);
    await new Promise((r) => setTimeout(r, 100));
  }
  ws.send(JSON.stringify({ type: 'stop', frames: 80 }));
  setTimeout(() => process.exit(0), 3000);
};
