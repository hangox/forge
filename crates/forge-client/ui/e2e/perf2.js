// 性能探针 v2 —— 判据：主线程阻塞段（外部往返 gaps + 页内 timer 漂移），阈值 200ms
const { chromium } = require('playwright-core');
const os = require('os'); const path = require('path');
const fs = require('fs');
setTimeout(() => { console.log('❌ 240s 自杀'); process.exit(3); }, 240000);
const B = process.env.B, T = process.env.T, OUT = process.env.OUT;
(async () => {
  const exe = path.join(os.homedir(), 'Library/Caches/ms-playwright/chromium-1234/chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing');
  const browser = await chromium.launch({ executablePath: exe, headless: false });
  const ctx = await browser.newContext({ viewport: { width: 1280, height: 800 } });
  // 页内漂移记录器：前台页面 setInterval(100ms)，漂移>200ms 记一段
  await ctx.addInitScript(() => {
    window.__drift = [];
    let last = performance.now();
    setInterval(() => { const now = performance.now(); const d = now - last - 100; if (d > 200) window.__drift.push(Math.round(d)); last = now; }, 100);
  });
  const page = await ctx.newPage();
  const R = [];
  const shot = n => page.screenshot({ path: path.join(OUT, n + '.png'), timeout: 10000 }).then(() => console.log('  📸 ' + n)).catch(e => console.log('  📸❌ ' + n + ': ' + e.message.split('\n')[0]));
  async function resp(label, sec) {
    const t0 = Date.now(); let last = await page.evaluate('performance.now()'); let maxG = 0; const gaps = [];
    while (Date.now() - t0 < sec * 1000) {
      const now = await Promise.race([page.evaluate('performance.now()'), new Promise(res => setTimeout(() => res(-1), 12000))]);
      if (now === -1) { gaps.push(12000); maxG = 12000; break; }
      const g = now - last; if (g > 200) gaps.push(Math.round(g)); if (g > maxG) maxG = g; last = now;
      await page.waitForTimeout(120);
    }
    const drift = await page.evaluate(() => window.__drift.splice(0));
    console.log(`  [${label}] 采样${sec}s 最大阻塞=${Math.round(maxG)}ms 外部gaps=${JSON.stringify(gaps.slice(0, 5))} 页内漂移=${JSON.stringify(drift.slice(0, 5))}`);
    R.push({ label, sec, maxBlock: Math.round(maxG), gaps: gaps.slice(0, 8), drift: drift.slice(0, 8) });
    return maxG;
  }
  console.log('【操作1 首次加载】');
  let t0 = Date.now();
  await page.goto(`${B}/?t=${T}`, { timeout: 30000 });
  await page.waitForURL(u => !u.searchParams.get('t'), { timeout: 15000 });
  await page.waitForSelector('.job', { timeout: 30000 });
  console.log(`  可交互(侧栏出现): ${Date.now()-t0}ms`);
  await shot('op1-load');
  await resp('加载后', 2);

  console.log('【操作2 选中普通 job】');
  t0 = Date.now();
  await page.click('.job:has-text("ci-smoke-ok")');
  await page.waitForSelector('.timeline li', { timeout: 30000 });
  console.log(`  时间线出现: ${Date.now()-t0}ms`);
  await shot('op2-normal-after');
  await resp('普通job后', 2);

  console.log('【操作3 选中最大 job（78k 事件 / 9.1MB）——用户撞上的场景】');
  await shot('op3-big-before');
  t0 = Date.now();
  await page.click('.job:has-text("overflow-test-line-aaaaaaaaaa")');
  // 数据等待期（约 13s）：页面应可响应——期间点 tab 测响应延迟
  await page.waitForTimeout(500);
  const c0 = Date.now();
  await page.click('.tabs button:has-text("产物")', { timeout: 15000 });
  console.log(`  [数据等待期点tab] 响应耗时 ${Date.now()-c0}ms`);
  await page.click('.job:has-text("overflow-test-line-aaaaaaaaaa")');  // 回到最大 job
  await page.waitForSelector('.timeline li', { timeout: 60000 });
  const bigT = Date.now() - t0;
  console.log(`  时间线出现: ${bigT}ms`);
  await shot('op3-big-after');
  await resp('最大job时间线后', 3);

  console.log('【操作4 切诊断页（大 job，78k 行渲染）】');
  t0 = Date.now();
  await page.click('.tabs button:has-text("诊断")');
  const clickRet = Date.now() - t0;
  let last = -1, stable = 0; const d0 = Date.now();
  while (Date.now() - d0 < 45000) {
    const n = await Promise.race([page.$$eval('table.raw tbody tr', els => els.length).catch(() => -1), new Promise(res => setTimeout(() => res(-2), 8000))]);
    if (n === last && n > 0) { stable++; if (stable >= 2) break; } else if (n !== last) stable = 0;
    last = n; await page.waitForTimeout(1500);
  }
  console.log(`  click返回=${clickRet}ms 行数稳定=${last} 总耗时=${((Date.now()-d0)/1000).toFixed(1)}s`);
  await shot('op4-diag-big-after');
  await resp('诊断渲染后', 3);

  console.log('【操作5 切回日志页（大 job，尾部 64KB）】');
  t0 = Date.now();
  await page.click('.tabs button:has-text("日志")');
  await page.waitForTimeout(2500);
  console.log(`  ${Date.now()-t0}ms`);
  await shot('op5-log-big-after');
  await resp('日志页后', 2);

  fs.writeFileSync(path.join(OUT, 'perf2-results.json'), JSON.stringify(R, null, 2));
  const worst = Math.max(...R.map(r => r.maxBlock));
  console.log(`\n══ 汇总：全程最大主线程阻塞 = ${Math.round(worst)}ms（阈值 200ms；「卡不卡」判据） ══`);
  await browser.close(); process.exit(0);
})().catch(e => { console.log('❌ ' + e.message.split('\n')[0]); process.exit(1); });
