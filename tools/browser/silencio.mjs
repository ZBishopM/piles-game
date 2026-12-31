// El altavoz de la partida abre el panel de sonido (2026-12-30): música y efectos por separado y
// «Silenciar todo». Un toque basta (data-toque), también con los gestos activos.
// Antes silenciaba directamente; y antes aún había que mantenerlo pulsado 0,6 s.
//   node browser/silencio.mjs [--base=...] [carpeta para capturas]
import { lanzar, pagina, aPartida, ok, wait, fin } from './comun.mjs';

const nav = await lanzar();
const ctx = await nav.newContext({ viewport: { width: 390, height: 700 } });
const p = await pagina(ctx);
await aPartida(p, 'Silencio');
await p.evaluate(() => localStorage.setItem('piles.gestos', '1'));    // los gestos, también bajo Playwright
const toca = async sel => { const b = await p.locator(sel).boundingBox(); await p.mouse.click(b.x + b.width / 2, b.y + b.height / 2); await wait(300); };
const mudo = () => p.evaluate(() => juego.est.sfxMuted);
const icono = () => p.locator('#muteBtn').innerHTML();
const abierto = () => p.locator('#volumenPanel').isVisible();

await toca('#muteBtn');
ok(await abierto(), 'un toque en el altavoz abre el panel');
const capturas = process.argv.slice(2).find(a => !a.startsWith('--'));
if (capturas) await p.screenshot({ path: `${capturas}/silencio-panel.png` });

const antes = await mudo(), ico0 = await icono();
await toca('#volMudo');
ok(await mudo() === !antes && await icono() !== ico0, `«Silenciar todo» cambia el silencio y el icono (${antes} → ${await mudo()})`);
ok(await p.locator('#volMudo').getAttribute('aria-pressed') === String(!antes), 'el botón se marca');
await toca('#volMudo');
ok(await mudo() === antes && await icono() === ico0, 'otro toque lo devuelve');

// Las barras: guardan el volumen, y mover una con todo silenciado lo reactiva
await toca('#volMudo');
await p.locator('#volMusica').fill('30');
ok(await p.evaluate(() => localStorage.getItem('piles.volMusica')) === '0.3', 'música a 30 → guardada');
ok(await mudo() === false, 'mover la barra quita el silencio');
await p.locator('#volEfectos').fill('0');
ok(await p.evaluate(() => localStorage.getItem('piles.volEfectos')) === '0', 'efectos a 0 → guardados');
const set0 = await p.evaluate(() => juego.est.currentSetIndex);
await p.locator('#volEfectos').focus();
await p.keyboard.press('ArrowRight');   // con el foco en la barra: sube un paso, no cambia de set
ok(await abierto() && await p.evaluate(() => juego.est.currentSetIndex) === set0, 'las flechas mueven la barra, no el set');

await toca('#volListo');
ok(!(await abierto()), '«Listo» cierra el panel');
await p.reload(); await wait(800);
const tras = await p.evaluate(() => [localStorage.getItem('piles.volEfectos'), typeof juego === 'object' ? juego.volumenEfectos() : 'sin juego']);
ok(tras[1] === 0.05, `el volumen de efectos sobrevive a recargar (${tras})`);
ok(p.errores.length === 0, `sin errores de página ${p.errores.join(' | ')}`);
await nav.close();
fin();
