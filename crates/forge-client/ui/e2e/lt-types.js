const { chromium } = require('playwright-core');
const os = require('os'); const path = require('path');
(async () => {
  const exe = path.join(os.homedir(), 'Library/Caches/ms-playwright/chromium-1234/chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing');
  const browser = await chromium.launch({ executablePath: exe, headless: false });
  const page = await (await browser.newContext()).newPage();
  await page.goto(`${process.env.B}/?t=${process.env.T}`, { timeout: 20000 });
  console.log('supportedEntryTypes: ' + JSON.stringify(await page.evaluate(() => PerformanceObserver.supportedEntryTypes)));
  // 用 performance.getEntriesByType 直接查（buffered）
  const busy = await page.evaluate(() => { const s = Date.now(); while (Date.now() - s < 400) {} return Date.now() - s; });
  await page.waitForTimeout(500);
  console.log('busy 实测 ' + busy + 'ms; getEntriesByType(longtask)=' + JSON.stringify(await page.evaluate(() => performance.getEntriesByType('longtask').map(e => e.duration))));
  // 试 eventTiming / measure 方式
  console.log('visibility: ' + await page.evaluate(() => document.visibilityState));
  await browser.close(); process.exit(0);
})().catch(e => { console.log('❌ ' + e.message.split('\n')[0]); process.exit(1); });
