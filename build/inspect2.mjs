import JSZip from 'jszip';
import fs from 'node:fs';

async function load(p){ return JSZip.loadAsync(fs.readFileSync(p)); }

const zd = await load('cands/desktop-consumer.hwpx');
const secD = await zd.file('Contents/section0.xml').async('string');
const picM = secD.match(/<hp:pic[\s\S]*?<\/hp:pic>/);
console.log('--- desktop pic ---');
console.log(picM ? picM[0] : 'NONE');
const tblM = secD.match(/<hp:tbl[\s\S]*?<\/hp:tbl>/);
console.log('--- desktop tbl (first 3000) ---');
console.log(tblM ? tblM[0].slice(0,3000) : 'NONE');

const zt = await load('cands/test-image.hwpx');
const secT = await zt.file('Contents/section0.xml').async('string');
const pp = secT.match(/<hp:pagePr[\s\S]*?(?:\/>|<\/hp:pagePr>)/);
console.log('--- test-image pagePr ---');
console.log(pp ? pp[0] : 'NONE');
const sp = secT.match(/<hp:secPr[\s\S]*?<\/hp:secPr>/);
console.log('--- test-image secPr (first 2000) ---');
console.log(sp ? sp[0].slice(0,2000) : 'NONE');

for (const [name,path] of [['test-image','cands/test-image.hwpx'],['gokseong','cands/19439117_gokseong_voucher_form.hwpx'],['desktop','cands/desktop-consumer.hwpx']]) {
  const z = await load(path);
  const h = await z.file('Contents/header.xml').async('string');
  const chars = [...h.matchAll(/<hh:charPr id="(\d+)"[^>]*height="(\d+)"[^>]*>([\s\S]*?)<\/hh:charPr>/g)]
    .map(m => ({id:m[1], h:m[2], bold:/bold="1"/.test(m[3]) || /<hc:bold/.test(m[3])}));
  const paras = [...h.matchAll(/<hh:paraPr id="(\d+)"[\s\S]*?<hh:align horizontal="([A-Z_]+)"/g)].map(m=>m[1]+':'+m[2]);
  const bfs = [...h.matchAll(/<hh:borderFill id="(\d+)"/g)].map(m=>m[1]);
  const styles = [...h.matchAll(/<hh:style id="(\d+)" name="([^"]*)"[^>]*paraPrIDRef="(\d+)"[^>]*charPrIDRef="(\d+)"/g)].map(m=>m[1]+':'+m[2]+'(p'+m[3]+',c'+m[4]+')');
  console.log(name, 'charPr:', JSON.stringify(chars));
  console.log(name, 'paraPr:', paras.join(' '));
  console.log(name, 'borderFill:', bfs.join(','));
  console.log(name, 'styles:', styles.slice(0,12).join(' | '));
}
