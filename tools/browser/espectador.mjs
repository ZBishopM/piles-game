// Sonda: entrar a mirar una partida empezada pinta la mano de cada jugador (espectador.ts).
import { lanzar, pagina, aPartida, ok, fin, wait } from './comun.mjs';
const b = await lanzar();
const A = await pagina(await b.newContext({ viewport: { width: 1280, height: 800 } }));
const codigo = await aPartida(A, 'Jugadora', 'Fácil');
const M = await pagina(await b.newContext({ viewport: { width: 1280, height: 800 } }));
await M.fill('#nombre', 'Mirona'); await M.locator('#nombre').blur();
await M.evaluate(c => juego.joinLobby(c, true), codigo);
await M.locator('#gameScreen.active.espectador').waitFor({ timeout: 10000 });
await wait(1500);
const asientos = await M.evaluate(() => [...document.querySelectorAll('#specSeats .spec-seat')].map(b => b.dataset.nick));
ok(asientos.length >= 3 && asientos.includes('*'), `asientos: ${asientos.join(', ')}`);
ok(await M.evaluate(() => document.querySelectorAll('#specCards .card').length > 0), 'se ve la mano de uno');
ok(await M.evaluate(() => document.querySelectorAll('#specSetNav .set-btn').length === 6), 'seis botones de set');
await M.click('#specSeats .spec-seat[data-nick="*"]'); await wait(300);
ok(await M.evaluate(() => !document.getElementById('specAll').hidden && document.querySelectorAll('#specAll .spec-player').length >= 2), 'todos a la vez');
ok(M.errores.length === 0 && A.errores.length === 0, `sin errores (${[...M.errores, ...A.errores].join(' | ')})`);
await b.close(); fin();
