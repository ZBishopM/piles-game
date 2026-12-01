// Hoja de sprites de guantes: filas = colores de puño, columnas = poses; celdas de 256.
//   node browser/guantes-hoja.mjs <salida.webp> <carpeta fila 0> <carpeta fila 1> <pose>...
import { chromium } from '@playwright/test';
import { readFileSync, writeFileSync } from 'node:fs';
const [out, f0, f1, ...poses] = process.argv.slice(2);
const filas = [f0, f1].map(f => poses.map(p => 'data:image/png;base64,' + readFileSync(`${f}/g_${p}.png`).toString('base64')));
const b = await chromium.launch();
const p = await b.newPage();
const url = await p.evaluate(async ([filas, C]) => {
  const cv = document.createElement('canvas');
  cv.width = filas[0].length * C; cv.height = filas.length * C;
  const g = cv.getContext('2d');
  g.imageSmoothingQuality = 'high';
  for (const [r, fila] of filas.entries())
    for (const [c, src] of fila.entries()) {
      const im = new Image(); im.src = src; await im.decode();
      g.drawImage(im, c * C, r * C, C, C);
    }
  return cv.toDataURL('image/webp', 0.9);
}, [filas, 256]);
writeFileSync(out, Buffer.from(url.split(',')[1], 'base64'));
await b.close();
console.log('ok', out);
