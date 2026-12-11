import JSZip from 'jszip';
import fs from 'node:fs';

async function load(p){ return JSZip.loadAsync(fs.readFileSync(p)); }

for (const f of fs.readdirSync('cands')) {
  const b = fs.readFileSync('cands/'+f);
  if (b.length < 100) continue;
  try {
    const z = await JSZip.loadAsync(b);
    const secName = Object.keys(z.files).find(n=>/section0\.xml$/i.test(n));
    if (!secName) continue;
    const s = await z.file(secName).async('string');
    const pp = s.match(/<hp:pagePr[\s\S]*?(?:\/>|<\/hp:pagePr>)/);
    console.log(f, 'pagePr:', pp ? pp[0].replace(/>\s*</g,'><') : 'NONE');
    console.log(f, 'has colPr:', /<hp:colPr/.test(s));
  } catch(e){ console.log(f,'ERR',e.message); }
}

const zg = await load('cands/19439117_gokseong_voucher_form.hwpx');
const hg = await zg.file('Contents/header.xml').async('string');
for (const id of ['1','2','4','5','7','9']) {
  const m = hg.match(new RegExp('<hh:borderFill id="'+id+'"[^>]*>[\\s\\S]*?<\\/hh:borderFill>'));
  console.log('--- borderFill', id, '---');
  console.log(m ? m[0].slice(0,1200) : 'NOT FOUND');
}
for (const id of ['0','8','10','32']) {
  const m = hg.match(new RegExp('<hh:charPr id="'+id+'"[^>]*>[\\s\\S]*?<\\/hh:charPr>'));
  console.log('--- charPr', id, '---');
  console.log(m ? m[0].slice(0,900) : 'NOT FOUND');
}
const pm = hg.match(/<hh:paraPr id="20"[\s\S]*?<\/hh:paraPr>/);
console.log('--- paraPr 20 ---'); console.log(pm ? pm[0].slice(0,700) : 'NOT FOUND');

const sg = await zg.file('Contents/section0.xml').async('string');
const firstP = sg.match(/<hp:p[\s\S]*?<\/hp:p>/);
console.log('--- gokseong first p (3000) ---');
console.log(firstP ? firstP[0].slice(0,3000) : 'NONE');
console.log('--- gokseong manifest.xml ---');
console.log(await zg.file('META-INF/manifest.xml').async('string'));
console.log('--- gokseong container.xml ---');
console.log(await zg.file('META-INF/container.xml').async('string'));
console.log('--- version.xml ---');
console.log(await zg.file('version.xml').async('string'));
console.log('--- mimetype ---');
console.log(JSON.stringify(await zg.file('mimetype').async('string')));
