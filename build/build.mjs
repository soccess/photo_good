// 단일 HTML 빌드 스크립트
// - ../*.xlsx (물품보유현황) → EMBED_ASSETS JSON
// - sql.js(본체+wasm) / JSZip(min) 인라인
// - ../assets/*.hwpx (표준양식 기반) → base64 임베딩
// 산출: ../스마트물품실사_불용사진대장.html
import fs from 'node:fs';
import path from 'node:path';
import crypto from 'node:crypto';
import vm from 'node:vm';
import { fileURLToPath } from 'node:url';
import XLSX from 'xlsx';

const here = path.dirname(fileURLToPath(import.meta.url)); // build/
const root = path.resolve(here, '..');
const fail = (m) => { console.error('[빌드 실패] ' + m); process.exit(1); };

// ---------- 1) 엑셀 파싱 ----------
const xlsxFile = fs.readdirSync(root).find(n => n.toLowerCase().endsWith('.xlsx'));
if (!xlsxFile) fail('루트 폴더에 .xlsx 파일이 없습니다.');
const wb = XLSX.readFile(path.join(root, xlsxFile));
const ws = wb.Sheets[wb.SheetNames[0]];
const rows = XLSX.utils.sheet_to_json(ws, { header: 1, defval: null, raw: true });

const headerIdx = rows.findIndex(r => (r || []).some(c => String(c || '').trim() === '물품목록번호'));
if (headerIdx < 0) fail('헤더 행(물품목록번호)을 찾지 못했습니다.');
const header = rows[headerIdx].map(c => String(c || '').trim());
const col = (...labels) => {
  for (const L of labels) { const i = header.indexOf(L); if (i >= 0) return i; }
  for (let i = 0; i < header.length; i++) if (labels.some(L => header[i].includes(L))) return i;
  return -1;
};
const C = {
  cls: col('물품목록번호'), name: col('물품분류명'), spec: col('품명/규격', '품명'),
  date: col('취득일'), dept: col('운용부서'), qty: col('수량'), unit: col('단가'),
  price: col('취득금액'), life: col('내용연수'), loc: col('설치장소'), orig: col('진행상태'),
};
for (const k of ['cls', 'name', 'spec', 'date', 'price', 'loc']) if (C[k] < 0) fail('필수 열을 찾지 못함: ' + k);
console.log('열 매핑:', C, '| 헤더행:', headerIdx + 1);

// 기관명: 푸터 셀에서 '교육청...학교' 패턴 탐색
let org = '';
outer: for (const r of rows) for (const c of (r || [])) {
  const s = String(c || '').trim();
  if (/교육청/.test(s) && /학교|미추홀/.test(s) && s.length < 40) { org = s; break outer; }
}

const num = v => { const n = parseInt(String(v == null ? '' : v).replace(/[^\d-]/g, ''), 10); return isNaN(n) ? 0 : n; };
const str = v => String(v == null ? '' : v).trim();

const assets = [];
const groupSeq = new Map();
for (let i = headerIdx + 1; i < rows.length; i++) {
  const r = rows[i] || [];
  const cls = str(r[C.cls]);
  if (!cls) continue;                       // 빈 행/서브헤더 행
  if (/^합\s*계/.test(cls)) break;          // 합계 행에서 종료
  if (!/^[\d][\d\-]*$/.test(cls)) continue; // 푸터 등
  const date = str(r[C.date]);
  const dateDigits = (date.replace(/\D/g, '') || '00000000').padStart(8, '0');
  const gkey = cls + '|' + dateDigits;
  const seq = (groupSeq.get(gkey) || 0) + 1;
  groupSeq.set(gkey, seq);
  const manageNo = cls + '-' + dateDigits + '-' + seq;
  const name = str(r[C.name]) || str(r[C.spec]).split(',')[0];
  assets.push([
    manageNo, cls, name, str(r[C.spec]), date,
    num(r[C.price]), num(r[C.qty]) || 1, num(r[C.unit]),
    str(r[C.loc]), str(r[C.dept]), str(r[C.orig]), str(r[C.life]),
  ]);
}
if (!assets.length) fail('데이터 행이 0건입니다.');
console.log('자산 행:', assets.length, '기관명:', org || '(미탐지)');
console.log('샘플:', JSON.stringify(assets[0]));

// ---------- 2) 라이브러리/템플릿 로드 ----------
const sqlJsText = fs.readFileSync(path.join(here, 'node_modules/sql.js/dist/sql-wasm.js'), 'utf8');
const wasmB64 = fs.readFileSync(path.join(here, 'node_modules/sql.js/dist/sql-wasm.wasm')).toString('base64');
const jszipText = fs.readFileSync(path.join(here, 'node_modules/jszip/dist/jszip.min.js'), 'utf8');
for (const [nm, t] of [['sql-wasm.js', sqlJsText], ['jszip.min.js', jszipText]]) {
  if (/<\/script/i.test(t)) fail(nm + ' 안에 </script> 문자열이 있어 인라인 불가');
}
const hwpxName = (fs.readdirSync(path.join(root, 'assets')).find(n => n.toLowerCase().endsWith('.hwpx')) || '');
if (!hwpxName) fail('assets/*.hwpx (표준양식 기반 파일)가 없습니다.');
const hwpxB64 = fs.readFileSync(path.join(root, 'assets', hwpxName)).toString('base64');

// ---------- 3) 치환 후 산출 ----------
let tpl = fs.readFileSync(path.join(here, 'src/app_template.html'), 'utf8');
const meta = { sourceXlsx: xlsxFile, assetCount: assets.length, buildDate: new Date().toISOString().slice(0, 10), org };
const replacements = [
  ['/*__SQLJS__*/', sqlJsText],
  ['/*__JSZIP__*/', jszipText],
  ['"/*__WASM_B64__*/"', JSON.stringify(wasmB64)],
  ['"/*__HWPX_B64__*/"', JSON.stringify(hwpxB64)],
  ['/*__ASSETS_JSON__*/', JSON.stringify(assets)],
  ['/*__BUILD_META__*/', JSON.stringify(meta)],
];
for (const [ph, val] of replacements) {
  if (!tpl.includes(ph)) fail('플레이스홀더 누락: ' + ph);
  tpl = tpl.split(ph).join(val);
}
if (/__[A-Z_]+__/.test(tpl)) fail('미치환 플레이스홀더가 남아 있습니다.');

// 앱 스크립트 구문 점검
const appMatch = tpl.match(/<script>\r?\n'use strict';/);
const appStart = appMatch ? appMatch.index : -1;
const appEnd = tpl.lastIndexOf('</script>');
if (appStart < 0) fail('앱 스크립트 블록을 찾지 못함');
const appCode = tpl.slice(appStart + '<script>'.length, appEnd);
try { new vm.Script(appCode); console.log('앱 JS 구문 OK (' + appCode.length + '자)'); }
catch (e) { fail('앱 JS 구문 오류: ' + e.message); }

const outPath = path.join(root, '스마트물품실사_불용사진대장.html');
fs.writeFileSync(outPath, tpl, 'utf8');
const size = fs.statSync(outPath).size;
const hash = crypto.createHash('sha256').update(fs.readFileSync(outPath)).digest('hex');
console.log('산출:', outPath);
console.log('크기:', size.toLocaleString(), 'bytes (' + (size / 1024 / 1024).toFixed(2) + 'MB) · sha256:', hash.slice(0, 16) + '…');
console.log('양식 기반 파일:', hwpxName);
