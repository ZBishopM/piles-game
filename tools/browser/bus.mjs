// Sonda: los efectos de partida.js que antes envolvían funciones siguen saliendo por el bus.
import { lanzar, pagina, aPartida, ok, fin, wait } from './comun.mjs';
const b = await lanzar();
const p = await pagina(await b.newContext({ viewport: { width: 1280, height: 800 } }));
await aPartida(p, 'Bus', 'Fácil');
ok(await p.evaluate(() => !!document.querySelector('#muteBtn svg.ico')), 'mute: icono (onGameStart)');
ok(await p.evaluate(() => [...document.querySelectorAll('#hud .hud-name')].every(n => !/\p{Extended_Pictographic}/u.test(n.textContent) && n.dataset.nick)), 'marcador sin emoji (renderPlayersProgress)');
ok(await p.evaluate(() => document.querySelectorAll('#setNav .set-mini').length === 6), 'seis montoncitos (updateSetNav)');
ok(await p.evaluate(() => !!getComputedStyle(document.getElementById('centerCards')).getPropertyValue('--cc')), 'centro encajado (renderCenterCards)');
// Cambiar de set: la mano entra deslizando
const anim = await p.evaluate(() => { juego.switchSet((juego.est.currentSetIndex + 1) % 6); return document.getElementById('yourCards').getAnimations().length; });
ok(anim > 0, `cambiar de set anima la mano (switchSet, ${anim})`);
// Soltar: golpe en la mesa (aterriza → golpe)
await p.evaluate(() => { window.__golpes = 0; juego.al('golpe', () => { __golpes++; }); });
const r = await p.evaluate(() => { const q = document.querySelector('#yourCards [data-tap]').getBoundingClientRect(); return [q.x + q.width / 2, q.y + q.height / 2]; });
await p.mouse.click(...r);
await wait(1500);
ok(await p.evaluate(() => __golpes > 0), 'soltar: golpe en la mesa (markLanded → golpe)');
// Aviso de otro con icono
const t = await p.evaluate(() => { const el = juego.pintarAviso('Zoe', '🔌 Zoe se cayó', [['x']]); return el.querySelector('.qbn-title').innerHTML; });
ok(/svg/.test(t) && !/🔌/.test(t), 'aviso: icono en vez de emoji (pintarAviso)');
// Falla por nombre: aviso sinNombre
await p.evaluate(() => { window.__sin = 0; juego.al('sinNombre', () => __sin++); document.getElementById('nombre').value = ''; juego.requireNickname(); });
ok(await p.evaluate(() => __sin === 1), 'sin nombre: aviso a la mesa');
ok(p.errores.length === 0, `sin errores (${p.errores.join(' | ')})`);
await b.close(); fin();
