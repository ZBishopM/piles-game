// Graba material para el tráiler: fotogramas JPEG por CDP (1080×1920) y un registro de marcas.
//   node browser/trailer-grabar.mjs <carpeta de salida>
import { chromium } from '@playwright/test';
import fs from 'node:fs';
import path from 'node:path';

const OUT = process.argv[2];
fs.mkdirSync(path.join(OUT, 'f'), { recursive: true });
const BASE = 'http://127.0.0.1:3077/';
const wait = ms => new Promise(r => setTimeout(r, ms));
const b = await chromium.launch({ headless: false, args: ['--lang=es-ES', '--window-position=40,10'] });
const T0 = Date.now();
const ctx = await b.newContext({ viewport: { width: 540, height: 960 }, deviceScaleFactor: 2, hasTouch: false, recordVideo: { dir: OUT, size: { width: 1080, height: 1920 } } });
await ctx.addInitScript(() => { try { localStorage.setItem('piles.visto', '1'); localStorage.setItem('piles.mute', '1'); localStorage.setItem('piles_nickname', 'Ana'); } catch { /* */ } });
const p = await ctx.newPage();
const T1 = Date.now();   // el vídeo empieza con la página
p.on('pageerror', e => console.log('ERROR página:', e.message));
await p.goto(BASE, { waitUntil: 'networkidle' });
await wait(1500);

const marcas = [];
const marca = k => { const t = (Date.now() - T1) / 1000; marcas.push({ k, t }); console.log(k.padEnd(16), t.toFixed(2)); };
const tecla = async (k, ms = 450) => { await p.keyboard.press(k); await wait(ms); };

// 1 · Menú: pasar por las cartas y crear sala
marca('menu'); await wait(1200);
await tecla('ArrowRight', 600); await tecla('ArrowRight', 600); await tecla('ArrowLeft', 700);
marca('crear'); await tecla('ArrowUp', 1400);
marca('abrir'); await tecla('ArrowUp', 2200);
// 2 · Sala: llenar de bots
marca('sala'); await tecla('ArrowRight', 500); await tecla('ArrowUp', 1300);
await p.evaluate(() => juego.setBotDifficulty('easy'));
marca('bots'); await tecla('ArrowRight', 500); await tecla('ArrowUp', 1900);
await tecla('ArrowDown', 1200);
// 3 · Listo → victoria + cuenta atrás 3-2-1 → reparto
marca('listo'); await tecla('ArrowUp', 300);
await p.locator('#gameScreen.active').waitFor({ timeout: 20000 });
marca('partida'); await wait(2600);

// 4 · Jugar: soltar una carta y coger otra del centro, unas cuantas veces
const punto = sel => p.evaluate(s => { const e = [...document.querySelectorAll(s)]; const r = e[Math.floor(e.length / 2)]?.getBoundingClientRect(); return r ? { x: r.left + r.width / 2, y: r.top + r.height / 2 } : null; }, sel);
marca('jugar');
for (let i = 0; i < 5; i++) {
  const mia = await punto('#yourCards [data-tap]'); if (mia) { await p.mouse.click(mia.x, mia.y); await wait(650); }
  const c = await punto('#centerCards [data-tap]'); if (c) { await p.mouse.click(c.x, c.y); await wait(900); }
}
// 5 · Pelea (inyectada): machacar y ganar
const X = await p.evaluate(() => juego.est.centerCards.find(c => c)?.id);
const bot = await p.evaluate(() => juego.est.players?.find?.(n => n !== 'Ana') ?? '🤖 Bot 1');
marca('pelea');
await p.evaluate(m => juego.handleMsg(m), { type: 'swap_conflict', players: ['Ana', bot], card_id: X, qte_duration: 3000 });
let mios = 0, suyos = 0;
for (let i = 0; i < 26; i++) {
  await p.mouse.click(270, 520); mios++; if (i % 2 === 0 && i < 20) suyos++;
  await p.evaluate(m => juego.handleMsg(m), { type: 'qte_update', card_id: X, clicks: { Ana: mios, [bot]: suyos } });
  await wait(95);
}
marca('gana');
await p.evaluate(m => juego.handleMsg(m), { type: 'qte_resolved', card_id: X, winner: 'Ana', clicks: { Ana: mios, [bot]: suyos } });
await wait(2600);
// 6 · Fin: ganaste, el Elo sube de rango, confeti
marca('fin');
await p.evaluate(bot => juego.handleMsg({ type: 'game_over',
  rankings: [{ position: 1, nickname: 'Ana', points: 120, max_combo: 5 }, { position: 2, nickname: bot, points: 80, max_combo: 2 }, { position: 3, nickname: '🤖 Bot 2', points: 40, max_combo: 1 }, { position: 4, nickname: '🤖 Bot 3', points: 20, max_combo: 1 }],
  elo: [{ nickname: 'Ana', before: 1188, after: 1214, pool: 'glory', top3_before: false, top3_after: false }] }), bot);
await wait(6500);
marca('final');
fs.writeFileSync(path.join(OUT, 'marcas.json'), JSON.stringify(marcas, null, 1));
await ctx.close();   // cierra el vídeo
await b.close();
