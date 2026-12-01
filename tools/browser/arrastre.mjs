// Arrastre en la partida (ratón) y el revelado que se fija al empezar.
import { lanzar, base } from './comun.mjs';
const espera = ms => new Promise(r => setTimeout(r, ms));
const b = await lanzar();
const ctx = await b.newContext({ viewport: { width: 1280, height: 900 } });
const p = await ctx.newPage();
const errores = []; p.on('pageerror', e => errores.push(e.message));
await p.addInitScript(() => {
  window.__env = [];
  const W = window.WebSocket;
  window.WebSocket = function (...a) { const ws = new W(...a); const o = ws.send.bind(ws); ws.send = d => { try { const m = JSON.parse(d); if (!['ping', 'client_note'].includes(m.type)) window.__env.push(m); } catch {} return o(d); }; return ws; };
  window.WebSocket.prototype = W.prototype; Object.assign(window.WebSocket, { OPEN: 1, CLOSED: 3, CONNECTING: 0, CLOSING: 2 });
});
await p.goto(base + '/lobby.html'); await espera(1500);
await p.fill('#nombre', 'Ana'); await p.locator('#nombre').blur();
const k = async (t, x = 1) => { for (let i = 0; i < x; i++) { await p.keyboard.press(t); await espera(350); } };
await k('ArrowRight'); await k('ArrowUp'); await espera(900); await k('ArrowUp'); await espera(2000);
await k('ArrowRight'); await k('ArrowUp'); await espera(1000); await k('ArrowRight'); await k('ArrowUp'); await espera(1500);
await k('ArrowDown'); await espera(1000); await k('ArrowUp');
await p.waitForFunction(() => document.getElementById('gameScreen').classList.contains('active'), null, { timeout: 20000 });
await espera(2500);

const env = async tipo => (await p.evaluate(() => window.__env)).filter(m => m.type === tipo);
const limpiar = () => p.evaluate(() => { window.__env = []; });
const centro = async sel => { const r = await p.locator(sel).first().boundingBox(); return [r.x + r.width / 2, r.y + r.height / 2]; };
const res = {};
const ok = (k, v) => { res[k] = v; console.log(v ? '✔' : '✘', k); };

// touch-action en las dos filas
ok('touch-action none', await p.evaluate(() => ['yourCards', 'centerCards'].every(id => getComputedStyle(document.getElementById(id)).touchAction === 'none')));

// 1. ↑ corto (20 px) y soltar: nada
await limpiar();
let [x, y] = await centro('#yourCards .card[data-tap]');
await p.mouse.move(x, y); await p.mouse.down(); await p.mouse.move(x, y - 20, { steps: 5 }); await espera(150); await p.mouse.up(); await espera(300);
ok('↑ 20 px no suelta', (await env('drop_card')).length === 0);

// 2. sostener 600 ms sin mover: nada
await p.mouse.move(x, y); await p.mouse.down(); await espera(600); await p.mouse.up(); await espera(300);
ok('sostener no suelta', (await env('drop_card')).length === 0);

const zona = await p.locator('#centerCards').boundingBox();
const [zx, zy] = [zona.x + zona.width / 2, zona.y + zona.height / 2];

// 3a. ↑ hasta justo debajo del recuadro y soltar: nada
// (el dedo 30 px bajo el borde; la carta sostenida sube 12 px: algo menos de la mitad dentro)
await p.mouse.move(x, y); await p.mouse.down(); await p.mouse.move(x, zona.y + zona.height + 30, { steps: 8 }); await espera(150);
console.log('  ', JSON.stringify(zona), await p.evaluate(() => { const c = document.querySelector('#yourCards .card.sostenida'); const r = c?.getBoundingClientRect(); return c ? `carta ${Math.round(r.top)}-${Math.round(r.bottom)}` : 'ninguna sostenida'; }));
ok('con menos de la mitad dentro no se enciende', !(await p.evaluate(() => !!document.querySelector('#yourCards .card.casi'))));
await p.mouse.up(); await espera(300);
ok('con menos de la mitad dentro no suelta', (await env('drop_card')).length === 0);

// 3b. dentro del recuadro, sostenida: aún nada (se puede dudar) y se enciende; al soltar, suelta
await p.mouse.move(x, y); await p.mouse.down(); await p.mouse.move(zx, zy, { steps: 10 }); await espera(400);
ok('dentro del recuadro, sostenida, no suelta', (await env('drop_card')).length === 0);
ok('dentro del recuadro se enciende', await p.evaluate(() => !!document.querySelector('#yourCards .card.sostenida.casi')));
await p.evaluate(() => { const id = document.querySelector('#yourCards .card.sostenida')?.dataset.cardId; window.__vuelo = null; new MutationObserver((ms, o) => { for (const m of ms) for (const n of m.addedNodes) if (n.classList?.contains('card') && n.dataset.cardId === id) { const r = n.getBoundingClientRect(); window.__vuelo = [r.left + r.width / 2, r.top + r.height / 2]; o.disconnect(); } }).observe(document.getElementById('fxLayer'), { childList: true }); });
await p.mouse.up(); await espera(600);
ok('soltada en el recuadro, suelta', (await env('drop_card')).length === 1);
const v = await p.evaluate(() => window.__vuelo);
ok(`el vuelo sale de donde la soltaste (${v?.map(Math.round)} vs ${[zx, zy].map(Math.round)})`, v && Math.hypot(v[0] - zx, v[1] - zy) < 60);
ok('debe una carta', await p.evaluate(() => juego.owesCard()));

// 4a. una del centro movida dentro del recuadro: nada
await limpiar();
[x, y] = await centro('#centerCards .card[data-tap]:not(.center-gap)');
await p.mouse.move(x, y); await p.mouse.down(); await p.mouse.move(x + 25, y + 15, { steps: 6 }); await espera(150); await p.mouse.up(); await espera(300);
ok('del centro, dentro del recuadro, no coge', (await env('take_card')).length === 0);

// 4b. sacada del recuadro: nada hasta soltar, y al soltar la coge
await p.mouse.move(x, y); await p.mouse.down(); await p.mouse.move(x, zona.y + zona.height + 40, { steps: 10 }); await espera(300);
ok('del centro, fuera y sostenida, aún no coge', (await env('take_card')).length === 0);
await p.mouse.up(); await espera(300);
ok('del centro, soltada fuera, coge', (await env('take_card')).length === 1);
await espera(1200);

// 5. toque corto sobre tu carta: suelta como siempre
await limpiar();
if (!(await p.evaluate(() => juego.owesCard()))) {
  await p.locator('#yourCards .card[data-tap]').first().click({ force: true }); await espera(400);
  ok('toque suelta', (await env('drop_card')).length === 1);
} else console.log('· (aún debía carta: salto el toque)');

// 6. Revelar el set 0 y cambiar al 2 durante la espera: se revela el 0
// (sin deber carta: debiendo no se cambia de set; si sigue debiendo, coge una con un toque)
for (let i = 0; i < 10 && await p.evaluate(() => juego.owesCard()); i++) {
  await p.locator('#centerCards .card[data-tap]:not(.center-gap)').nth(i % 3).click({ force: true }); await espera(700);
}
await espera(500);
await limpiar();
// 6. Revelar: ↓ desde arriba de la mano. A medio giro y soltar: nada; vuelta entera: flip_set
const set0 = await p.evaluate(() => juego.est.currentSetIndex);
const mano = await p.locator('#yourCards').boundingBox();
const [mx, my] = [mano.x + mano.width / 2, mano.y + 10], fondo = 900 - 12;
await p.mouse.move(mx, my); await p.mouse.down(); await p.mouse.move(mx, my + (fondo - my) * .6, { steps: 10 }); await espera(200);
ok('↓ hace la mano tabla', await p.evaluate(() => !!document.querySelector('#tablas .tabla')));
await p.mouse.up(); await espera(500);
ok('a medio giro, soltar no revela', (await env('flip_set')).length === 0);
ok('al soltar, se van las tablas', await p.evaluate(() => !document.getElementById('tablas')));
// con el dedo subiendo de vuelta tampoco
await p.mouse.move(mx, my); await p.mouse.down(); await p.mouse.move(mx, fondo - 20, { steps: 10 }); await p.mouse.move(mx, my + 20, { steps: 10 }); await p.mouse.up(); await espera(500);
ok('subir el dedo deshace', (await env('flip_set')).length === 0);
await p.mouse.move(mx, my); await p.mouse.down(); await p.mouse.move(mx, fondo, { steps: 14 }); await espera(200);
await p.mouse.up(); await espera(800);
let flips = await env('flip_set');
ok(`vuelta entera revela el set ${set0}`, flips.length === 1 && flips[0].set_index === set0 && await p.evaluate(s => juego.est.myFlippedSets[s], set0));
// otro ↓ lo oculta
await limpiar();
await p.mouse.move(mx, my); await p.mouse.down(); await p.mouse.move(mx, fondo, { steps: 14 }); await p.mouse.up(); await espera(800);
flips = await env('flip_set');
ok('otro ↓ lo oculta', flips.length === 1 && flips[0].set_index === set0 && !(await p.evaluate(s => juego.est.myFlippedSets[s], set0)));
// ← elige el set de al lado y la vuelta entera revela ese
await limpiar();
await p.mouse.move(mx, my); await p.mouse.down(); await p.mouse.move(mx, my + 40, { steps: 6 });
const w = await p.evaluate(() => document.querySelector('#tablas .tabla').offsetWidth);
const lado = set0 < 5 ? -1 : 1;
await p.mouse.move(mx + lado * (w + 14), my + 40, { steps: 10 }); await p.mouse.move(mx + lado * (w + 14), fondo, { steps: 14 }); await p.mouse.up(); await espera(800);
flips = await env('flip_set');
const otro = set0 - lado;
ok(`← → elige el ${otro} y lo revela`, flips.length === 1 && flips[0].set_index === otro && await p.evaluate(() => juego.est.currentSetIndex) === otro);

console.log(JSON.stringify(res));
console.log('errores:', errores.length ? errores : 'ninguno');
await b.close();
