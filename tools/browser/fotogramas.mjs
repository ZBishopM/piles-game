// Fotogramas de un video (mp4) en una hoja.  node browser/fotogramas.mjs <video> <salida.png> <desde s> <hasta s> <n>
import { chromium } from '@playwright/test';
import { readFileSync, writeFileSync } from 'node:fs';
const [vid, out, desde, hasta, n] = process.argv.slice(2);
const b = await chromium.launch({ channel: 'chrome' });
const p = await b.newPage();
const url = await p.evaluate(async ([d, a, z, n]) => {
  const v = document.createElement('video');
  v.muted = true;
  v.src = URL.createObjectURL(new Blob([Uint8Array.from(atob(d), c => c.charCodeAt(0))], { type: 'video/mp4' }));
  await new Promise(r => v.onloadeddata = r);
  const W = 195, H = 400, cv = document.createElement('canvas');
  cv.width = W * n; cv.height = H + 18;
  const g = cv.getContext('2d');
  g.fillStyle = '#111'; g.fillRect(0, 0, cv.width, cv.height);
  for (let i = 0; i < n; i++) {
    const t = a + (z - a) * i / (n - 1);
    v.currentTime = t;
    await new Promise(r => v.onseeked = r);
    g.drawImage(v, i * W, 0, W, H);
    g.fillStyle = '#eee'; g.font = '12px sans-serif'; g.fillText(`${t.toFixed(2)} s`, i * W + 6, H + 14);
  }
  return cv.toDataURL('image/png');
}, [readFileSync(vid).toString('base64'), +desde, +hasta, +n]);
writeFileSync(out, Buffer.from(url.split(',')[1], 'base64'));
await b.close();
