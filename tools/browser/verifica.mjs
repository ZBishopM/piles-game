// Verificación nueva: tu lista y, a mitad, entran dos más con el rayo. Todo simulado en el cliente.
import { lanzar, base } from './comun.mjs';
const espera = ms => new Promise(r => setTimeout(r, ms));
const OUT = process.env.OUT || '.';
const b = await lanzar();
for (const [nombre, vp, mov] of [['movil', { width: 390, height: 844 }, true], ['pc', { width: 1280, height: 900 }, false]]) {
  const ctx = await b.newContext({ viewport: vp, deviceScaleFactor: mov ? 2 : 1, hasTouch: mov });
  const p = await ctx.newPage();
  const errores = []; p.on('pageerror', e => errores.push(e.message));
  await p.goto(base + '/lobby.html'); await espera(1500);
  await p.fill('#nombre', 'Ana'); await p.locator('#nombre').blur();
  const k = async (t, x = 1) => { for (let i = 0; i < x; i++) { await p.keyboard.press(t); await espera(350); } };
  await k('ArrowRight'); await k('ArrowUp'); await espera(900); await k('ArrowUp'); await espera(2000);
  await k('ArrowRight'); await k('ArrowUp'); await espera(1000); await k('ArrowRight'); await k('ArrowUp'); await espera(1500);
  await k('ArrowDown'); await espera(1000); await k('ArrowUp');
  await p.waitForFunction(() => document.getElementById('gameScreen').classList.contains('active'), null, { timeout: 20000 });
  await espera(2500);
  const foto = async n => { await p.screenshot({ path: `${OUT}/${nombre}-${n}.png` }); console.log(nombre, n); };
  // set falso de 4 cartas del mismo tipo (o mezclado si mal)
  const res = (quien, i, ok) => p.evaluate(([q, i, ok]) => {
    const c = (t, id) => ({ id, clothing_type: t, name: '' });
    const cards = ok ? [0, 1, 2, 3].map(j => c(i + 2, j)) : [c(i, 0), c(i + 3, 1), c(i, 2), c(i + 5, 3)];
    juego.revealVerifySet(q === 'yo' ? juego.est.currentNickname : q, i, ok, cards);
  }, [quien, i, ok]);
  await p.evaluate(() => juego.openVerifyOverlay(juego.est.currentNickname));
  await espera(400); await foto('v0-abre');
  await res('yo', 0, true); await espera(120); await foto('v1-golpe'); await espera(500); await foto('v1-tachada');
  await res('yo', 1, true); await espera(300);
  await p.evaluate(() => juego.openVerifyOverlay('🤖 Bot 1'));
  await espera(200); await foto('v2-rayo'); await espera(700); await foto('v2-partida');
  await res('yo', 2, true); await res('🤖 Bot 1', 0, true); await espera(300);
  await p.evaluate(() => juego.openVerifyOverlay('🤖 Bot 2'));
  await espera(200); await foto('v3-rayo2'); await espera(700);
  await res('yo', 3, false); await res('🤖 Bot 1', 1, true); await res('🤖 Bot 2', 0, true); await espera(800); await foto('v4-mal');
  for (const i of [2, 3, 4, 5]) await res('🤖 Bot 1', i, true);
  await p.evaluate(() => juego.onVerificationSuccess('🤖 Bot 1', 1)); await espera(250); await foto('v5-gana'); await espera(600);
  await res('yo', 4, true); await res('yo', 5, true); await p.evaluate(() => juego.onVerificationFailed(juego.est.currentNickname, [3]));
  await res('🤖 Bot 2', 1, true); await espera(900); await foto('v6-fin');
  console.log(nombre, 'errores:', errores.length ? errores : 'ninguno');
  await ctx.close();
}
await b.close();
