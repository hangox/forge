const { chromium } = require('playwright-core');
const os = require('os'); const path = require('path');
setTimeout(() => { console.log('❌ 超时'); process.exit(3); }, 100000);
(async () => {
  const exe = path.join(os.homedir(), 'Library/Caches/ms-playwright/chromium-1234/chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing');
  const browser = await chromium.launch({ executablePath: exe, headless: false });
  const page = await browser.newPage();
  // ⚠️ 旧格式 ?job= 链接在 9fa3c21+ 失效（applyRoute 清空 selected）——修复落地前此 URL 会得到 selected=null（见 docs/client/09 §5）
  await page.goto(`${process.env.B}/?t=${process.env.T}&job=job_MI1vNUWaaYp2`, { timeout: 20000 });
  await page.waitForTimeout(2000);
  await page.click('.tabs button:has-text("诊断")');
  let last = -1, stable = 0; const t0 = Date.now();
  while (Date.now() - t0 < 60000) {
    const n = await Promise.race([page.$$eval('table.raw tbody tr', els => els.length).catch(() => -1), new Promise(res => setTimeout(() => res(-2), 10000))]);
    if (n === last && n > 0) { stable++; if (stable >= 2) break; } else if (n !== last) stable = 0;
    last = n; await page.waitForTimeout(2000);
  }
  console.log(`深链诊断（大 job）: 行数=${last} 耗时=${((Date.now()-t0)/1000).toFixed(1)}s`);
  await browser.close(); process.exit(0);
})().catch(e => { console.log('❌ ' + e.message.split('\n')[0]); process.exit(1); });
