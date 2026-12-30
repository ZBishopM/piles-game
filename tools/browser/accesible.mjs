// Para quien no se apaña deslizando (2026-12-30):
//   1. Enlace de sala sin nombre guardado: sale el diálogo del nombre y, al darlo, se entra.
//   2. Los botones deslizables (gestos.ts) aceptan también un clic normal, una sola vez.
//   3. El frenesí se suelta con un clic.
//   4. El botón para revelar: está por defecto (en la fila de los sets), revela y no deja salir
//      la pista del gesto; el ojo de la partida («Solo swipe») lo quita.
//   node browser/accesible.mjs [--base=...] [--ver] [carpeta para capturas]
import { lanzar, pagina, aPartida, espiarEnvios, cuenta, ok, wait, fin, base } from './comun.mjs';

const capturas = process.argv.slice(2).find(a => !a.startsWith('--'));
const foto = async (p, n) => { if (capturas) await p.screenshot({ path: `${capturas}/${n}.png` }); };
const nav = await lanzar();
const movil = { viewport: { width: 390, height: 760 }, hasTouch: true };

// ── 1. Enlace sin nombre ─────────────────────────────────────────────────────
const anfitrion = await pagina(await nav.newContext(movil));
const codigo = await aPartida(anfitrion, 'Anfitrion').catch(() => null)
    ?? await anfitrion.evaluate(() => juego.est.currentLobbyId);
// aPartida ya empezó la partida con un bot: el invitado entra a mirar o a la cola, da igual
const ctxB = await nav.newContext(movil);
const b = await ctxB.newPage();
b.errores = []; b.on('pageerror', e => b.errores.push(e.message));
await b.goto(`${base}/?join=${codigo}`, { waitUntil: 'networkidle' });
await b.locator('#nombreDialogo:not([hidden])').waitFor({ timeout: 5000 });
ok(true, 'sin nombre, el enlace abre el diálogo del nombre');
await wait(400); await foto(b, '1-nombre');
await b.click('#nombreDialogo button[type=submit]');
await wait(300);
ok(await b.locator('#nombreDialogo').isVisible(), 'vacío no entra: el diálogo sigue');
await b.fill('#nombreDialogoCampo', 'Invitada');
await b.click('#nombreDialogo button[type=submit]');
await b.waitForFunction(c => juego.est.currentLobbyId === c, codigo, { timeout: 5000 });
ok(await b.locator('#nombreDialogo').isHidden(), `con nombre entra en la sala ${codigo} y el diálogo se cierra`);
ok(await b.evaluate(() => localStorage.getItem('piles_nickname')) === 'Invitada', 'el nombre queda guardado');
await wait(1500); await foto(b, '2-dentro');

// ── 2. Clic en un botón deslizable ───────────────────────────────────────────
const p = anfitrion;
await p.evaluate(() => localStorage.setItem('piles.gestos', '1'));   // los gestos, también bajo Playwright
await p.evaluate(() => {
    window.__clics = 0;
    const x = document.createElement('button');
    Object.assign(x, { id: 'pruebaDesliza', textContent: 'Prueba deslizable', onclick: () => __clics++ });
    Object.assign(x.style, { position: 'fixed', left: '20px', top: '300px', zIndex: 999, width: '220px', height: '44px' });
    document.body.append(x);
});
await wait(100);
ok(await p.locator('#pruebaDesliza.desliza').count() === 1, 'el botón nuevo es deslizable');
await p.click('#pruebaDesliza');
await wait(700);
ok(await p.evaluate(() => __clics) === 1, `un clic lo pulsa una vez (${await p.evaluate(() => __clics)})`);
await p.evaluate(() => document.getElementById('pruebaDesliza').remove());

// ── 3. Frenesí con un clic ───────────────────────────────────────────────────
await espiarEnvios(p);
// Lo que hace updateFrenzyBtn(true): el rayo y su cartel (sin «active» el cartel no se ve)
await p.evaluate(() => { document.getElementById('frenzyBtn').hidden = false; document.getElementById('comboBox').classList.add('active'); });
await wait(100);
await p.locator('#frenzyBtn').click({ force: true });   // late sin parar: nunca está «quieto»
await wait(300);
ok(await cuenta(p, 'frenzy') === 1, `un clic en el rayo manda un frenzy (${await cuenta(p, 'frenzy')})`);

// ── 4. Botón para revelar: lo normal; «Solo swipe» lo quita ──────────────────
ok(await p.locator('#revelarBtn').isVisible(), 'por defecto hay botón de revelar');
const fila = async () => { const a = await p.locator('#setNav').boundingBox(), r = await p.locator('#revelarBtn').boundingBox(); return Math.abs((a.y + a.height / 2) - (r.y + r.height / 2)) < 12; };
ok(await fila(), 'a 390 px, en la misma fila que los sets');
await foto(p, '3-partida-con-boton');
await p.waitForFunction(() => !juego.owesCard() && !juego.est.pendingTake, null, { timeout: 5000 });
await espiarEnvios(p);
await p.click('#revelarBtn');
await wait(400);
ok(await cuenta(p, 'flip_set') === 1, `el botón manda flip_set (${await cuenta(p, 'flip_set')})`);
await wait(600);
const pista = () => p.evaluate(() => document.querySelector('#pista.ve .pista-texto')?.textContent ?? '');
ok(!/↓/.test(await pista()), `con el botón no se enseña el gesto (pista: «${await pista()}»)`);
await foto(p, '4-revelado');
await p.click('#revelarOpcion');
await wait(300);
ok(await p.locator('#revelarBtn').isHidden(), 'el ojo de la partida activa «Solo swipe»: sin botón');
ok(await p.evaluate(() => localStorage.getItem('piles.soloSwipe')) === '1', 'y se guarda');
await foto(p, '5-solo-swipe');

ok(p.errores.length === 0 && b.errores.length === 0, `sin errores de página ${[...p.errores, ...b.errores].join(' | ')}`);
await nav.close();
fin();
