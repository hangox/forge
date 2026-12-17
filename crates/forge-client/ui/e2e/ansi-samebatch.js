const { chromium } = require('playwright-core');
const os = require('os'); const path = require('path');
setTimeout(() => { console.log('❌ 超时'); process.exit(3); }, 45000);
(async () => {
  const exe = path.join(os.homedir(), 'Library/Caches/ms-playwright/chromium-1234/chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing');
  const browser = await chromium.launch({ executablePath: exe, headless: true });
  const page = await browser.newPage();
  // ⚠️ 旧格式 ?job= 链接在 9fa3c21+ 失效（applyRoute 清空 selected）——修复落地前此 URL 会得到 selected=null（见 docs/client/09 §5）
  await page.goto(`${process.env.B}/?t=${process.env.T}&job=job_HVUULBYUbKiH`, { timeout: 20000 });
  await page.waitForURL(u => !u.searchParams.get('t'), { timeout: 10000 });
  await page.waitForTimeout(2500);
  const r = await page.evaluate(async () => {
    const sleep = (ms) => new Promise(res => setTimeout(res, ms));
    // 同批：A、B 连续 push，同一批 flush
    pendingNew.push('\x1b[32mGREEN-NO-RESET-A'); pendingNew.push('PLAIN-SAME-BATCH-B'); scheduleLogFlush();
    await sleep(800);
    const html = document.getElementById('log-box').innerHTML;
    const iB = html.indexOf('PLAIN-SAME-BATCH-B');
    return { iB, before: html.slice(Math.max(0, iB - 200), iB + 40) };
  });
  console.log('同批 B 前文: ' + r.before);
  await browser.close(); process.exit(0);
})().catch(e => { console.log('❌ ' + e.message.split('\n')[0]); process.exit(1); });
