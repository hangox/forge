const { chromium } = require('playwright-core');
const os = require('os'); const path = require('path');
setTimeout(() => { console.log('⏱ 采样窗口结束'); process.exit(0); }, 20000);
(async () => {
  const exe = path.join(os.homedir(), 'Library/Caches/ms-playwright/chromium-1234/chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing');
  const browser = await chromium.launch({ executablePath: exe, headless: true });
  const page = await browser.newPage();
  page.on('request', r => { if (r.url().includes('/log') || r.url().includes('/events')) console.log('[req] ' + r.url()); });
  page.on('requestfailed', r => { if (r.url().includes('/log')) console.log('[fail] ' + r.url().slice(0, 120)); });
  // ⚠️ 旧格式 ?job= 链接在 9fa3c21+ 失效（applyRoute 清空 selected）——修复落地前此 URL 会得到 selected=null（见 docs/client/09 §5）
  await page.goto(`${process.env.PLAYWRIGHT_BASE_URL}/?t=${process.env.PLAYWRIGHT_TOKEN}&job=job_MI1vNUWaaYp2`, { timeout: 20000 });
  await page.waitForTimeout(15000);
  await browser.close();
})().catch(e => { console.log('❌ ' + e.message.split('\n')[0]); process.exit(1); });
