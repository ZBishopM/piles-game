// webm → mp4 (H.264) con el MediaRecorder de Google Chrome (no hay ffmpeg).
//   node browser/a-mp4.mjs <entrada.webm> <salida.mp4>
import { chromium } from '@playwright/test';
import { readFileSync, writeFileSync } from 'node:fs';
const [ent, sal] = process.argv.slice(2);
const b = await chromium.launch({ channel: 'chrome' });
const p = await b.newPage();
await p.setContent('<body></body>');
const b64 = await p.evaluate(async datos => {
  const tipo = ['video/mp4;codecs=avc1.42E01E', 'video/mp4;codecs=avc1', 'video/mp4'].find(t => MediaRecorder.isTypeSupported(t));
  if (!tipo) return 'SIN_MP4';
  const v = document.createElement('video');
  const cargado = new Promise(r => v.oncanplay = r);
  v.src = URL.createObjectURL(new Blob([Uint8Array.from(atob(datos), c => c.charCodeAt(0))], { type: 'video/webm' }));
  v.muted = true;
  document.body.append(v);
  await cargado;
  const rec = new MediaRecorder(v.captureStream(), { mimeType: tipo, videoBitsPerSecond: 4e6 });
  const trozos = [];
  rec.ondataavailable = e => trozos.push(e.data);
  const listo = new Promise(r => rec.onstop = r);
  rec.start();
  await v.play();
  // el webm de Playwright no trae duración: se para al acabar o si el tiempo deja de avanzar
  await new Promise(r => {
    let antes = -1;
    v.onended = r;
    const id = setInterval(() => { if (v.currentTime === antes) { clearInterval(id); r(); } antes = v.currentTime; }, 1000);
  });
  rec.stop(); await listo;
  const buf = await new Blob(trozos).arrayBuffer();
  let s = ''; const u = new Uint8Array(buf);
  for (let i = 0; i < u.length; i += 32768) s += String.fromCharCode(...u.subarray(i, i + 32768));
  return btoa(s);
}, readFileSync(ent).toString('base64'));
if (b64 === 'SIN_MP4') console.log('Chrome no graba mp4');
else { writeFileSync(sal, Buffer.from(b64, 'base64')); console.log('ok', sal); }
await b.close();
