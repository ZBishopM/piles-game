// Junta PNGs en una hoja con su nombre.  node browser/hoja-png.mjs <salida.png> <celda px> <img>...
import { chromium } from '@playwright/test';
import { readFileSync } from 'node:fs';
import { basename } from 'node:path';
const [out, celda, ...imgs] = process.argv.slice(2);
const b = await chromium.launch();
const p = await b.newPage({ viewport: { width: Math.min(imgs.length, 4) * (+celda + 8), height: 400 } });
await p.setContent(`<body style="margin:0;background:#1b1d17;color:#e9e4d2;font:14px sans-serif;display:flex;flex-wrap:wrap">${imgs.map(f => `<div style="width:${celda}px;margin:4px;text-align:center"><img src="data:image/png;base64,${readFileSync(f).toString('base64')}" style="width:${celda}px;height:${celda}px;object-fit:contain"><div>${basename(f, '.png')}</div></div>`).join('')}</body>`);
await p.screenshot({ path: out, fullPage: true });
await b.close();
