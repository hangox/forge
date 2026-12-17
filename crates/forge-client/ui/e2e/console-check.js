const { chromium } = require('playwright-core');
const os = require('os'); const path = require('path');
setTimeout(() => { console.log('⏱ 20s 结束'); process.exit(0); }, 20000);
(async () => {
  const exe = path.join(os.homedir(), 'Library/Caches/ms-playwright/chromium-1234/chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing');
  const browser = await chromium.launch({ executablePath: exe, headless: true });
  const page = await browser.newPage();
  page.on('console', m => console.log('[console.' + m.type() + '] ' + m.text().slice(0, 150)));
  page.on('pageerror', e => console.log('[pageerror] ' + e.message.split('\n')[0]));
  // ⚠️ 旧格式 ?job= 链接在 9fa3c21+ 失效（applyRoute 清空 selected）——修复落地前此 URL 会得到 selected=null（见 docs/client/09 §5）
  await page.goto(`${process.env.B}/?t=${process.env.T}&job=job_HVUULBYUbKiH`, { timeout: 20000 });
  await page.waitForTimeout(12000);
  const has = await page.$eval('#sidebar', e => e.innerHTML.length).catch(e => 'sidebar 取不到: ' + e.message.split('\n')[0]);
  console.log('[sidebar innerHTML 长度] ' + has);
  await browser.close(); process.exit(0);
})().catch(e => { console.log('❌ ' + e.message.split('\n')[0]); process.exit(1); });
