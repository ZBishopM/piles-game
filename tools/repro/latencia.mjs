// Latencias de una jugada, medidas en el cliente: soltar → swap_success / debt_started / game_update
// (y el game_update que le llega al otro), y coger → swap_success (incluye la ventana de 300 ms).
//   node repro/latencia.mjs [--base=beta|local] [--n=12]
import { crear, unirse, empezar, send, esperar, wait, pinguear } from './comun.mjs';
const N = Number(process.argv.find(a => a.startsWith('--n='))?.slice(4) ?? 12);
const a = await crear('LatA'), b = await unirse('LatB', a.lobby);
const paran = [pinguear(a), pinguear(b)];
await empezar(a, b);
await wait(800);
const desde = (c, t0, tipo) => esperar(c, m => m.type === tipo && m._t >= t0, 3000).then(m => m ? m._t - t0 : null);
const filas = [];
for (let i = 0; i < N; i++) {
  let t0 = Date.now();
  send(a, { type: 'drop_card', my_card_index: i % 4 });
  const [ok, deuda, upd, updB] = await Promise.all([desde(a, t0, 'swap_success'), desde(a, t0, 'debt_started'), desde(a, t0, 'game_update'), desde(b, t0, 'game_update')]);
  const centro = a.msgs.filter(m => m.type === 'swap_success').at(-1)?.center_cards ?? [];
  await wait(200);
  t0 = Date.now();
  send(a, { type: 'take_card', card_id: centro.at(-1)?.id });
  const coger = await desde(a, t0, 'swap_success');
  filas.push({ ok, deuda, upd, updB, coger });
  await wait(400);
}
const med = k => { const v = filas.map(f => f[k]).filter(x => x != null).sort((x, y) => x - y); return v.length ? `${v[Math.floor(v.length / 2)]} (${v[0]}–${v.at(-1)})` : '—'; };
console.log(`n=${filas.length}  ms desde que sale el mensaje, mediana (mín–máx)`);
console.log(`soltar → swap_success      ${med('ok')}`);
console.log(`soltar → debt_started      ${med('deuda')}`);
console.log(`soltar → game_update       ${med('upd')}`);
console.log(`soltar → game_update (otro) ${med('updB')}`);
console.log(`coger  → swap_success      ${med('coger')}`);
paran.forEach(f => f()); a.ws.close(); b.ws.close();
process.exit(0);
