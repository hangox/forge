const { chromium } = require('playwright-core');
const os = require('os'); const path = require('path');
const fs = require('fs');
setTimeout(() => { console.log('❌ 200s 自杀'); process.exit(3); }, 200000);
const OUT = process.env.OUT;
(async () => {
  const exe = path.join(os.homedir(), 'Library/Caches/ms-playwright/chromium-1234/chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing');
  const browser = await chromium.launch({ executablePath: exe, headless: false });
  const ctx = await browser.newContext({ viewport: { width: 1280, height: 800 } });
  await ctx.addInitScript(() => {
    window.__drift = []; let last = performance.now();
    setInterval(() => { const now = performance.now(); const d = now - last - 100; if (d > 200) window.__drift.push(Math.round(d)); last = now; }, 100);
  });
  const page = await ctx.newPage();
  const R = [];
  const shot = n => page.screenshot({ path: path.join(OUT, n + '.png'), timeout: 10000 }).then(() => console.log('  📸 ' + n)).catch(e => console.log('  📸❌ ' + n));
  async function resp(label, sec) {
    const t0 = Date.now(); let last = await page.evaluate('performance.now()'); let maxG = 0; const gaps = [];
    while (Date.now() - t0 < sec * 1000) {
      const now = await Promise.race([page.evaluate('performance.now()'), new Promise(res => setTimeout(() => res(-1), 12000))]);
      if (now === -1) { gaps.push(12000); maxG = 12000; break; }
      const g = now - last; if (g > 200) gaps.push(Math.round(g)); if (g > maxG) maxG = g; last = now;
      await page.waitForTimeout(120);
    }
    const drift = await page.evaluate(() => window.__drift.splice(0));
    console.log(`  [${label}] 最大阻塞=${Math.round(maxG)}ms gaps=${JSON.stringify(gaps.slice(0,5))} 漂移=${JSON.stringify(drift.slice(0,5))}`);
    R.push({ label, maxBlock: Math.round(maxG), gaps: gaps.slice(0,8), drift: drift.slice(0,8) });
  }
  await page.goto(`${process.env.B}/?t=${process.env.T}`, { timeout: 20000 });
  await page.waitForURL(u => !u.searchParams.get('t'), { timeout: 10000 });
  await page.waitForSelector('.job', { timeout: 20000 });
  console.log('【选中最大 job】');
  let t0 = Date.now();
  await page.click('.job:has-text("overflow-test-line-aaaaaaaaaa")');
  // 数据等待期响应性（不切 tab，停留概览）
  await page.waitForTimeout(400);
  const c0 = Date.now();
  await page.click('.tabs button:has-text("产物")', { timeout: 15000 });
  console.log(`  [等待期点tab响应] ${Date.now()-c0}ms`);
  await page.click('.tabs button:has-text("概览")', { timeout: 15000 });   // 切回概览再等时间线
  await page.waitForSelector('.timeline li', { state: 'attached', timeout: 90000 });
  const bigT = Date.now() - t0;
  const phases = await page.$$eval('.timeline .phase', els => els.map(e => e.textContent.trim()));
  console.log(`  时间线出现: ${bigT}ms 首格=${phases[0]} 共${phases.length}格`);
  await shot('op3-big-after');
  await resp('最大job时间线后', 3);
  R.push({ op: '大job时间线', wallMs: bigT, firstPhase: phases[0] });

  console.log('【诊断页（大 job，78k 行）】');
  t0 = Date.now();
  await page.click('.tabs button:has-text("诊断")');
  const clickRet = Date.now() - t0;
  let last = -1, stable = 0; const d0 = Date.now();
  while (Date.now() - d0 < 90000) {
    const n = await Promise.race([page.$$eval('table.raw tbody tr', els => els.length).catch(() => -1), new Promise(res => setTimeout(() => res(-2), 10000))]);
    if (n === last && n > 0) { stable++; if (stable >= 2) break; } else if (n !== last) stable = 0;
    last = n; await page.waitForTimeout(2000);
  }
  const dups = await page.$$eval('table.raw tr.dup', els => els.length).catch(() => '?');
  console.log(`  click返回=${clickRet}ms 行数=${last} 稳定耗时=${((Date.now()-d0)/1000).toFixed(1)}s dup标记=${dups}`);
  await shot('op4-diag-big-after');
  await resp('诊断渲染后', 3);
  R.push({ op: '诊断大job', clickReturnMs: clickRet, rows: last, stableSec: +((Date.now()-d0)/1000).toFixed(1), dupMarked: dups });

  console.log('【日志页（大 job）】');
  t0 = Date.now();
  await page.click('.tabs button:has-text("日志")');
  await page.waitForTimeout(2500);
  console.log(`  ${Date.now()-t0}ms`);
  await shot('op5-log-big-after');
  await resp('日志页后', 2);

  fs.writeFileSync(path.join(OUT, 'big-flow-results.json'), JSON.stringify(R, null, 2));
  await browser.close(); process.exit(0);
})().catch(e => { console.log('❌ ' + e.message.split('\n')[0]); process.exit(1); });
