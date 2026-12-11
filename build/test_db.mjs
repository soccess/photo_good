// DB 백업(.db) 내보내기 → 새 페이지에서 불러오기 왕복 검증 + 화면 캡처
import puppeteer from 'puppeteer-core';
import path from 'node:path';
import { pathToFileURL, fileURLToPath } from 'node:url';

const here = path.dirname(fileURLToPath(import.meta.url));
const root = path.resolve(here, '..');
const url = pathToFileURL(path.join(root, '스마트물품실사_불용사진대장.html')).href;
const chrome = 'C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe';
const browser = await puppeteer.launch({ executablePath: chrome, headless: 'new', args: ['--no-sandbox', '--disable-gpu'] });

async function freshPage() {
  const p = await browser.newPage();
  await p.setViewport({ width: 390, height: 844 });
  p.on('pageerror', e => console.log('PAGEERROR:', e.message));
  await p.goto(url, { waitUntil: 'load', timeout: 60000 });
  await p.waitForFunction(() => window.SmartAssetApp && window.SmartAssetApp.ready, { timeout: 40000 });
  return p;
}

const p1 = await freshPage();
await p1.screenshot({ path: path.join(here, '_shot_list.png') });
const dbB64 = await p1.evaluate(async () => {
  const cv = document.createElement('canvas'); cv.width = 200; cv.height = 150;
  const ctx = cv.getContext('2d'); ctx.fillStyle = '#aa3322'; ctx.fillRect(0, 0, 200, 150);
  const blob = await new Promise(r => cv.toBlob(r, 'image/jpeg', 0.85));
  const bytes = new Uint8Array(await blob.arrayBuffer());
  const a0 = window.SmartAssetApp.getAllAssets()[0];
  window.SmartAssetApp.setStatus(a0.no, '불용대상');
  window.SmartAssetApp.addPhotoBytes(a0.no, '전체외형', bytes, 200, 150);
  // 상세 화면 열기
  document.querySelector('#list .row').click();
  await new Promise(r => setTimeout(r, 600));
  return { b64: window.SmartAssetApp.exportDbB64(), counts: window.SmartAssetApp.counts(), no: a0.no,
           detailOpen: document.querySelector('#detailOverlay').classList.contains('open'),
           photoEls: document.querySelectorAll('#photoGrid .ph').length,
           cameraCapture: document.querySelector('#inpCamera').getAttribute('capture') };
});
console.log('페이지1 내보내기:', JSON.stringify(dbB64));
await p1.screenshot({ path: path.join(here, '_shot_detail.png') });

const p2 = await freshPage();
const restored = await p2.evaluate(async (b64) => {
  const before = window.SmartAssetApp.counts();
  window.SmartAssetApp.importDbB64(b64);
  const after = window.SmartAssetApp.counts();
  return { before, after };
}, dbB64.b64);
console.log('페이지2 복원:', JSON.stringify(restored));
const ok = restored.after.photos === 1 && restored.after.by['불용대상'] === 1;
console.log(ok ? '=== DB 왕복 검증 통과 ===' : '=== DB 왕복 검증 실패 ===');
await browser.close();
process.exitCode = ok ? 0 : 1;
