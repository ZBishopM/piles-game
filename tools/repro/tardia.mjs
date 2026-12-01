// Pelea tardía: B (ping 180) pide la carta que A acaba de coger.
//   node repro/tardia.mjs [--base=local|beta]
// Antes de poder verlo (justo tras el swap_success de A) → pelea; mucho después → la perdió.
import { crear, unirse, empezar, send, esperar, wait, ok, info, fin } from './comun.mjs';

async function ronda(retraso) {
  const a = await crear('TarA'), b = await unirse('TarB', a.lobby);
  await empezar(a, b);
  await wait(600);
  send(b, { type: 'ping', rtt_ms: 180 });   // el ping que B dice tener
  send(a, { type: 'drop_card', my_card_index: 0 });
  send(b, { type: 'drop_card', my_card_index: 0 });
  const sa = await esperar(a, m => m.type === 'swap_success');
  await esperar(b, m => m.type === 'swap_success');
  await wait(300);
  const x = sa.center_cards[0].id;
  const t0 = Date.now();
  send(a, { type: 'take_card', card_id: x });
  await esperar(a, m => m.type === 'swap_success' && m._t > t0, 2000);   // A ya la tiene
  await wait(retraso);
  const t1 = Date.now();
  send(b, { type: 'take_card', card_id: x });
  const r = await esperar(b, m => m._t > t1 && ['swap_conflict', 'swap_failed', 'swap_success'].includes(m.type), 2000);
  const resync = await esperar(a, m => m.type === 'sets_resynced' && m._t > t1, 800);
  a.ws.close(); b.ws.close();
  return { tipo: r?.type, code: r?.code, resync: !!resync };
}

const pronto = await ronda(0);
info(`B pide al instante: ${JSON.stringify(pronto)}`);
ok(pronto.tipo === 'swap_conflict', 'pidió antes de poder verla: pelea');
ok(pronto.resync, 'A recibe su mano con el hueco otra vez');
const tarde = await ronda(1500);
info(`B pide 1,5 s después: ${JSON.stringify(tarde)}`);
ok(tarde.tipo === 'swap_conflict', 'una persona que la toca la veía libre: pelea, no robo');
const vieja = await ronda(3300);
info(`B pide 3,3 s después: ${JSON.stringify(vieja)}`);
ok(vieja.tipo === 'swap_failed' && !vieja.resync, 'pasado el seguro del cliente: petición vieja, A no la pierde');
fin();
