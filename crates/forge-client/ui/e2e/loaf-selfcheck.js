const { chromium } = require('playwright-core');
const os = require('os'); const path = require('path');
(async () => {
  const exe = path.join(os.homedir(), 'Library/Caches/ms-playwright/chromium-1234/chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing');
  const browser = await chromium.launch({ executablePath: exe, headless: false });
  const ctx = await browser.newContext();
  await ctx.addInitScript(() => {
    window.__perf = { loaf: [], lt: [] };
    try { new PerformanceObserver(l => { for (const e of l.getEntries()) window.__perf.loaf.push(Math.round(e.duration)); }).observe({ entryTypes: ['long-animation-frame'] }); } catch (e) { window.__perf.e1 = String(e); }
    try { new PerformanceObserver(l => { for (const e of l.getEntries()) window.__perf.lt.push(Math.round(e.duration)); }).observe({ entryTypes: ['longtask'] }); } catch (e) { window.__perf.e2 = String(e); }
  });
  const page = await ctx.newPage();
  await page.goto(`${process.env.B}/?t=${process.env.T}`, { timeout: 20000 });
  await page.waitForTimeout(800);
  await page.evaluate(() => { const s = Date.now(); while (Date.now() - s < 400) {} });
  await page.waitForTimeout(1000);
  const r = await page.evaluate(() => ({ loaf: window.__perf.loaf, lt: window.__perf.lt, e1: window.__perf.e1 || null, e2: window.__perf.e2 || null }));
  console.log('busy=400ms 后 → LoAF: ' + JSON.stringify(r.loaf) + ' | longtask: ' + JSON.stringify(r.lt) + ' | err: ' + r.e1 + '/' + r.e2);
  await browser.close(); process.exit(0);
})().catch(e => { console.log('❌ ' + e.message.split('\n')[0]); process.exit(1); });
