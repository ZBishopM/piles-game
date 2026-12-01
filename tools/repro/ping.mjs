// Mide la ida y vuelta ping → pong por el WebSocket del juego. Sin sala: el servidor contesta igual.
//   node repro/ping.mjs [--base=beta|prod|local] [--n=60]
import WebSocket from 'ws';
import { base } from './comun.mjs';
const N = Number(process.argv.find(a => a.startsWith('--n='))?.slice(4) ?? 60);
const url = base.replace(/^http/, 'ws') + '/ws';
const ws = new WebSocket(url);
const rtts = [];
await new Promise(r => ws.on('open', r));
for (let i = 0; i < N; i++) {
  const t0 = performance.now();
  const ok = new Promise(r => { const f = d => { if (JSON.parse(d).type === 'pong') { ws.off('message', f); r(); } }; ws.on('message', f); });
  ws.send(JSON.stringify({ type: 'ping' }));
  await ok;
  rtts.push(performance.now() - t0);
  await new Promise(r => setTimeout(r, 150));
}
ws.close();
const s = rtts.sort((a, b) => a - b), q = p => s[Math.floor(p * (s.length - 1))].toFixed(1);
console.log(`${url}  n=${N}  min ${q(0)}  p50 ${q(0.5)}  p90 ${q(0.9)}  max ${q(1)} ms`);
