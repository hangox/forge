const { chromium } = require('playwright-core');
const os = require('os'); const path = require('path');
setTimeout(() => { console.log('❌ 超时'); process.exit(3); }, 150000);
(async () => {
  const exe = path.join(os.homedir(), 'Library/Caches/ms-playwright/chromium-1234/chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing');
  const browser = await chromium.launch({ executablePath: exe, headless: true });
  const page = await browser.newPage();
  const errs = []; page.on('pageerror', e => errs.push(e.message.split('\n')[0]));
  // ⚠️ 旧格式 ?job= 链接在 9fa3c21+ 失效（applyRoute 清空 selected）——修复落地前此 URL 会得到 selected=null（见 docs/client/09 §5）
  await page.goto(`${process.env.B}/?t=${process.env.T}&job=job_HVUULBYUbKiH`, { timeout: 20000 });
  await page.waitForTimeout(2500);
  await page.click('.tabs button:has-text("诊断")');
  await page.waitForTimeout(6000);
  const small = await page.evaluate(() => {
    const rows = [...document.querySelectorAll('table.raw tbody tr')];
    const seqs = rows.map(r => r.querySelector('td.seq')?.textContent.trim());
    return { rows: rows.length, seqs: seqs.slice(0, 6), dupRows: document.querySelectorAll('table.raw tr.dup').length, note: document.querySelector('#pane-diag p')?.textContent.slice(0, 80) };
  });
  console.log('小 job 诊断: rows=' + small.rows + ' dup=' + small.dupRows);
  console.log('  前6个 localSeq: ' + JSON.stringify(small.seqs));
  console.log('  说明文字: ' + small.note);
  // 大 job
  // ⚠️ 旧格式 ?job= 链接在 9fa3c21+ 失效（applyRoute 清空 selected）——修复落地前此 URL 会得到 selected=null（见 docs/client/09 §5）
  await page.goto(`${process.env.B}/?t=${process.env.T}&job=job_MI1vNUWaaYp2`, { timeout: 20000 });
  await page.waitForTimeout(1000);
  await page.click('.tabs button:has-text("诊断")');
  let last = -1, stable = 0, rows = -1; const t0 = Date.now();
  while (Date.now() - t0 < 40000) {
    const n = await Promise.race([
      page.$$eval('table.raw tbody tr', els => els.length).catch(() => -1),
      new Promise(res => setTimeout(() => res(-2), 8000)),
    ]);
    if (n === last && n > 0) { stable++; if (stable >= 2) break; } else if (n !== last) stable = 0;
    last = n; await page.waitForTimeout(1500);
  }
  rows = last;
  const dupsBig = await page.$$eval('table.raw tr.dup', els => els.length).catch(() => '?');
  console.log(`大 job 诊断: rows=${rows}（${((Date.now()-t0)/1000).toFixed(1)}s 稳定） dup标记=${dupsBig}`);
  console.log('pageerror: ' + (errs.length ? errs.join('|') : '无'));
  await page.screenshot({ path: '/tmp/forge-qa-local-ui/evidence-final/PW-08-diag-big.png' });
  await browser.close(); process.exit(0);
})().catch(e => { console.log('❌ ' + e.message.split('\n')[0]); process.exit(1); });
