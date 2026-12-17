// 观测器自证：故意制造 400ms 主线程忙，看 longtask 是否被记录
const { chromium } = require('playwright-core');
const os = require('os'); const path = require('path');
setTimeout(() => { console.log('❌ 超时'); process.exit(3); }, 30000);
(async () => {
  const exe = path.join(os.homedir(), 'Library/Caches/ms-playwright/chromium-1234/chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing');
  const browser = await chromium.launch({ executablePath: exe, headless: false });
  const ctx = await browser.newContext();
  await ctx.addInitScript(() => {
    window.__perf = { longtasks: [] };
    try { new PerformanceObserver((l) => { for (const e of l.getEntries()) window.__perf.longtasks.push({ start: Math.round(e.startTime), dur: Math.round(e.duration) }); }).observe({ entryTypes: ['longtask'] }); } catch (e) { window.__perf.err = String(e); }
  });
  const page = await ctx.newPage();
  await page.goto(`${process.env.B}/?t=${process.env.T}`, { timeout: 20000 });
  await page.waitForTimeout(1000);
  await page.evaluate(() => { const s = Date.now(); while (Date.now() - s < 400) {} });   // 400ms 忙
  await page.waitForTimeout(800);
  console.log('观测器错误: ' + JSON.stringify(await page.evaluate(() => window.__perf.err || null)));
  console.log('longtask 记录: ' + JSON.stringify(await page.evaluate(() => window.__perf.longtasks)));
  await browser.close(); process.exit(0);
})().catch(e => { console.log('❌ ' + e.message.split('\n')[0]); process.exit(1); });
