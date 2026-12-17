const { chromium } = require('playwright-core');
const os = require('os'); const path = require('path');
setTimeout(() => { console.log('❌ 超时'); process.exit(3); }, 90000);
(async () => {
  const exe = path.join(os.homedir(), 'Library/Caches/ms-playwright/chromium-1234/chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing');
  const browser = await chromium.launch({ executablePath: exe, headless: true });
  const page = await browser.newPage();
  // ⚠️ 旧格式 ?job= 链接在 9fa3c21+ 失效（applyRoute 清空 selected）——修复落地前此 URL 会得到 selected=null（见 docs/client/09 §5）
  await page.goto(`${process.env.B}/?t=${process.env.T}&job=job_HVUULBYUbKiH`, { timeout: 20000 });
  await page.waitForURL(u => !u.searchParams.get('t'), { timeout: 10000 });
  await page.waitForSelector('.job.active', { timeout: 15000 });
  console.log('── job 已选中（detail 已冻结），外部开始每秒追加 events.ndjson ──');
  console.log('── 若徽标秒数持续增长 = 徽标没感知磁盘心跳（回归误判实锤）──');
  for (let i = 0; i < 8; i++) {
    await page.waitForTimeout(1000);
    const t = await page.$eval('#last-event', e => e.textContent.trim()).catch(() => '(取不到)');
    console.log(`采样${i + 1}: ${t}`);
  }
  await browser.close(); process.exit(0);
})().catch(e => { console.log('❌ ' + e.message.split('\n')[0]); process.exit(1); });
