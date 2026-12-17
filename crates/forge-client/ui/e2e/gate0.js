const { chromium } = require('playwright-core');
const os = require('os'); const path = require('path');
setTimeout(() => { console.log('❌ 超时'); process.exit(3); }, 45000);
(async () => {
  const exe = path.join(os.homedir(), 'Library/Caches/ms-playwright/chromium-1234/chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing');
  const browser = await chromium.launch({ executablePath: exe, headless: false });
  const page = await browser.newPage();
  await page.goto(`${process.env.B}/?t=${process.env.T}&selftest=perf`, { timeout: 20000 });
  await page.waitForSelector('#perf-result', { timeout: 20000 });
  await page.waitForTimeout(1500);
  const r = JSON.parse(await page.$eval('#perf-result', e => e.textContent));
  console.log(JSON.stringify(r, null, 2));
  if (!r.probe || !r.probe.ok) { console.log('🔴 闸门不过：探针失效——按约定后四项全部不跑'); process.exit(2); }
  console.log('✅ 闸门通过：400ms 忙循环被度量捕获（probe.ok=true）'); process.exit(0);
})().catch(e => { console.log('❌ ' + e.message.split('\n')[0]); process.exit(1); });
