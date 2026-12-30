// Pistas de la partida (partida/pistas.ts) y revelar con «Solo swipe» (sin botón): capturas + comprobaciones.
//   · intro «toca una carta» → «coge del centro» → «↓ revelar · ← → cambiar de set» (unos 6 s)
//   · un set completo NO cambia la pista (no se chiva: equivocarse es parte del juego)
//   · no hay #flipBtn; la tecla ↓ revela y vuelve a ocultar el set que ves
// Uso: OUT=<carpeta> node browser/pistas.mjs [--base=local|beta]
import { lanzar, base } from './comun.mjs';
import { tmpdir } from 'node:os';
const espera = ms => new Promise(r => setTimeout(r, ms));
const OUT = process.env.OUT || tmpdir();
const b = await lanzar();
let fallos = 0;
const ok = (c, m) => { console.log(c ? '  ok ' : '  MAL', m); if (!c) fallos++; };
for (const [nombre, vp, mov] of [['movil', { width: 390, height: 844 }, true], ['pc', { width: 1280, height: 900 }, false]]) {
  console.log(nombre);
  const ctx = await b.newContext({ viewport: vp, deviceScaleFactor: mov ? 2 : 1, hasTouch: mov });
  const p = await ctx.newPage();
  const errores = []; p.on('pageerror', e => errores.push(e.message));
  // «Solo swipe»: las pistas del gesto ↓ solo salen sin el botón para revelar (accesible.mjs mira lo contrario)
  await p.addInitScript(() => { try { localStorage.removeItem('piles.pistas'); localStorage.setItem('piles.soloSwipe', '1'); } catch {} });
  await p.goto(base + '/'); await espera(1500);
  await p.fill('#nombre', 'Ana'); await p.locator('#nombre').blur();
  // Partida rápida contra bots, con el teclado del menú
  const k = async (t, x = 1) => { for (let i = 0; i < x; i++) { await p.keyboard.press(t); await espera(350); } };
  await k('ArrowRight'); await k('ArrowUp'); await espera(900); await k('ArrowUp'); await espera(2000);
  await k('ArrowRight'); await k('ArrowUp'); await espera(1000); await k('ArrowRight'); await k('ArrowUp'); await espera(1500);
  await k('ArrowDown'); await espera(1000); await k('ArrowUp');
  await p.waitForFunction(() => document.getElementById('gameScreen').classList.contains('active'), null, { timeout: 20000 });
  await espera(2500);
  const pista = () => p.evaluate(() => document.querySelector('#pista.ve .pista-texto')?.textContent ?? '');
  // El guante se congela a media animación (tocando / bajando) para la foto
  const congela = pausa => p.evaluate(pausa => document.querySelectorAll('#pista .pista-mano').forEach(m => m.getAnimations().forEach(a => {
    if (pausa) { a.pause(); a.currentTime = a.effect.getTiming().duration * 0.32; } else a.play();
  })), pausa);
  const foto = async n => { await congela(true); await p.screenshot({ path: `${OUT}/pista-${nombre}-${n}.png` }); await congela(false); const s = await pista(); console.log('  ', n, s || '(sin pista)'); return s; };

  ok(!(await p.locator('#flipBtn').count()), 'no hay #flipBtn');
  ok(/Toca/.test(await foto('1-inicio')), 'intro: toca una carta');
  await p.locator('#yourCards .card[data-tap]').first().click({ force: true }); await espera(500);
  ok(/centro/i.test(await foto('2-debe')), 'debes: coge del centro');
  // Coger del centro; si un bot se la lleva antes (o hay pelea), se intenta con otra
  // (la cogida es optimista: puede deshacerse 1–2 s después si un bot pelea por ella)
  for (let i = 0; i < 8; i++) {
    if (!(await p.evaluate(() => juego.owesCard()))) { await espera(1800); if (!(await p.evaluate(() => juego.owesCard()))) break; }
    await p.locator('#centerCards .card[data-tap]:not(.card-empty)').nth(i % 3).click({ force: true });
    await p.waitForFunction(() => !juego.owesCard(), null, { timeout: 4500 }).catch(() => {});
  }
  // Si hubo un fallo, primero sale su aviso (2,5 s) y luego la pista
  await p.waitForFunction(() => /revelar/.test(document.querySelector('#pista.ve .pista-texto')?.textContent ?? ''), null, { timeout: 4000 }).catch(() => {});
  ok(/revelar/.test(await foto('3-revelar')), 'tras la 1.ª jugada: cómo revelar');
  // Set completo solo en el cliente: la pista no debe enterarse
  await p.evaluate(() => { const s = juego.est.allSets[juego.est.currentSetIndex]; const t0 = s.find(c => c)?.clothing_type; s.forEach(c => { if (c) c.clothing_type = t0; }); juego.updateSetNav(); });
  await espera(6500);
  ok((await foto('4-completo')) === '', 'set completo: sin pista');
  // ↓ por teclado revela y vuelve a ocultar
  const volteado = () => p.evaluate(() => juego.est.myFlippedSets[juego.est.currentSetIndex]);
  await p.locator('body').click({ position: { x: 5, y: 5 }, force: true });
  await p.keyboard.press('ArrowDown'); await espera(900);
  ok(await volteado(), 'tecla ↓ revela');
  ok(/equivocaste/i.test(await foto('5-revelado')), 'primer revelado: cómo volver a taparlo');
  await p.keyboard.press('ArrowDown'); await espera(900);
  ok(!(await volteado()), 'tecla ↓ otra vez oculta');
  ok((await pista()) === '', 'tapado: la pista de tapar se va');
  // Un aviso (fallo de intercambio, carta forzada…) sale en la misma línea y se va solo
  await p.evaluate(() => juego.avisar('⚠️ prueba', 1200)); await espera(200);
  ok((await foto('6-aviso')) === '⚠️ prueba', 'avisar() se ve');
  await espera(1400);
  ok((await pista()) === '', 'el aviso se va solo');
  ok(!errores.length, `sin errores JS ${errores.join(' | ')}`);
  await ctx.close();
}
await b.close();
console.log(fallos ? `${fallos} fallos` : 'todo bien', '· capturas en', OUT);
process.exit(fallos ? 1 : 0);
