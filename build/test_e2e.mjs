// E2E 검증: 헤드리스 Chrome으로 단일 HTML을 열고
// 1) sql.js 모드/목록 렌더 2) 검색 3) 가짜 사진 저장 4) 실제 HWPX 생성→구조 검사
import puppeteer from 'puppeteer-core';
import fs from 'node:fs';
import path from 'node:path';
import { pathToFileURL, fileURLToPath } from 'node:url';
import JSZip from 'jszip';
import { DOMParser } from '@xmldom/xmldom';

const here = path.dirname(fileURLToPath(import.meta.url));
const root = path.resolve(here, '..');
const htmlPath = path.join(root, '스마트물품실사_불용사진대장.html');
const chrome = 'C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe';

const browser = await puppeteer.launch({ executablePath: chrome, headless: 'new', args: ['--no-sandbox', '--disable-gpu'] });
const page = await browser.newPage();
const errors = [];
page.on('console', m => { if (m.type() === 'error') errors.push(m.text()); });
page.on('pageerror', e => errors.push('PAGEERROR: ' + e.message));

await page.goto(pathToFileURL(htmlPath).href, { waitUntil: 'load', timeout: 60000 });
await page.waitForFunction(() => window.SmartAssetApp && window.SmartAssetApp.ready, { timeout: 40000 });

const info = await page.evaluate(() => ({
  mode: window.SmartAssetApp.getMode(),
  counts: window.SmartAssetApp.counts(),
  rowsShown: document.querySelectorAll('#list .row').length,
  qInfo: document.querySelector('#qInfo').textContent,
  org: document.querySelector('#orgLabel').textContent,
  locOptions: document.querySelector('#fLoc').options.length,
}));
console.log('초기 로딩:', JSON.stringify(info, null, 1));

await page.type('#q', '예취기');
await new Promise(r => setTimeout(r, 900));
const searchInfo = await page.evaluate(() => document.querySelector('#qInfo').textContent);
console.log('검색(예취기):', searchInfo);
await page.evaluate(() => { const q = document.querySelector('#q'); q.value = ''; q.dispatchEvent(new Event('input', { bubbles: true })); });
await new Promise(r => setTimeout(r, 900));

// 가짜 사진 생성 + 저장 + HWPX 생성(사진 1건 포함 3행)
const hwpxB64 = await page.evaluate(async () => {
  const cv = document.createElement('canvas'); cv.width = 320; cv.height = 240;
  const ctx = cv.getContext('2d'); ctx.fillStyle = '#3366cc'; ctx.fillRect(0, 0, 320, 240);
  ctx.fillStyle = '#fff'; ctx.font = '28px sans-serif'; ctx.fillText('TEST PHOTO', 40, 120);
  const blob = await new Promise(r => cv.toBlob(r, 'image/jpeg', 0.85));
  const bytes = new Uint8Array(await blob.arrayBuffer());
  const all = window.SmartAssetApp.getAllAssets();
  const a0 = all[0], a1 = all[1], a2 = all[2];
  window.SmartAssetApp.setStatus(a0.no, '불용대상');
  window.SmartAssetApp.addPhotoBytes(a0.no, '전체외형', bytes, 320, 240);
  window.SmartAssetApp.addPhotoBytes(a0.no, '파손부위', bytes, 320, 240);
  const updated = window.SmartAssetApp.getAllAssets();
  const out = await window.SmartAssetApp.buildHwpxTest([updated[0], updated[1], updated[2]], { org: '인천광역시교육청 미추홀학교', date: '2026-12-11', dept: '행정실', name: '테스트' });
  const fr = new FileReader();
  return await new Promise(res => { fr.onload = () => res(fr.result.split(',')[1]); fr.readAsDataURL(out); });
});
const outHwpx = path.join(here, '_test_사진대장.hwpx');
fs.writeFileSync(outHwpx, Buffer.from(hwpxB64, 'base64'));
console.log('생성된 테스트 HWPX:', outHwpx, fs.statSync(outHwpx).size, 'bytes');
console.log('콘솔 오류:', errors.length ? errors.join(' | ') : '없음');

await browser.close();

// ---------- 구조 검사 ----------
const zip = await JSZip.loadAsync(fs.readFileSync(outHwpx));
const names = Object.keys(zip.files).filter(n => !zip.files[n].dir);
console.log('엔트리:', names.join(', '));
const fail = m => { console.error('검사 실패:', m); process.exitCode = 1; };

if (names[0] !== 'mimetype') fail('첫 엔트리가 mimetype 아님: ' + names[0]);
const mime = await zip.file('mimetype').async('string');
if (mime.trim() !== 'application/hwp+zip') fail('mimetype 내용 불일치');

function parseChecked(xml, label) {
  try {
    const doc = new DOMParser().parseFromString(xml, 'text/xml');
    if (doc.getElementsByTagName('parsererror').length) fail(label + ' parsererror 존재');
    return doc;
  } catch (e) { fail(label + ' XML 파싱 실패: ' + e.message); return null; }
}
const secDoc = parseChecked(await zip.file('Contents/section0.xml').async('string'), 'section0');
const hdrDoc = parseChecked(await zip.file('Contents/header.xml').async('string'), 'header');
const hpfDoc = parseChecked(await zip.file('Contents/content.hpf').async('string'), 'content.hpf');

const trs = secDoc.getElementsByTagName('hp:tr');
console.log('표 행 수(tr):', trs.length, '(기대 4 = 헤더+3)');
if (trs.length !== 4) fail('행 수 불일치');
const tcs = secDoc.getElementsByTagName('hp:tc');
console.log('셀 수(tc):', tcs.length, '(기대 48 = 4x12)');
if (tcs.length !== 48) fail('셀 수 불일치');
const pics = secDoc.getElementsByTagName('hp:pic');
console.log('그림 수(pic):', pics.length);
if (pics.length !== 1) fail('pic 1개 아님');
const binRef = pics[0].getElementsByTagName('hc:img')[0].getAttribute('binaryItemIDRef');
console.log('binaryItemIDRef:', binRef);
const binFile = zip.file('BinData/' + binRef + '.jpg');
if (!binFile) fail('BinData 파일 없음: ' + binRef); else console.log('BinData 크기:', (await binFile.async('uint8array')).length);

let manifestHas = false;
for (const it of hpfDoc.getElementsByTagName('opf:item')) {
  if (it.getAttribute('id') === binRef) { manifestHas = true; console.log('manifest href:', it.getAttribute('href'), it.getAttribute('media-type')); }
}
if (!manifestHas) fail('content.hpf manifest에 이미지 없음');

const beginNum = hdrDoc.getElementsByTagName('hh:beginNum')[0];
console.log('beginNum pic/tbl:', beginNum.getAttribute('pic'), beginNum.getAttribute('tbl'));
const pagePr = secDoc.getElementsByTagName('hp:pagePr')[0];
console.log('pagePr 가로/세로:', pagePr.getAttribute('width'), pagePr.getAttribute('height'), pagePr.getAttribute('landscape'));
const ps = secDoc.getElementsByTagName('hp:p');
console.log('문단 수:', ps.length, '| linesegarray 존재:', secDoc.getElementsByTagName('hp:linesegarray').length);
console.log(process.exitCode ? '=== 검증 실패 있음 ===' : '=== 구조 검증 통과 ===');
