const { chromium } = require('playwright-core');
const os = require('os'); const path = require('path');
setTimeout(() => { console.log('❌ 100s 自杀'); process.exit(3); }, 100000);
(async () => {
  const exe = path.join(os.homedir(), 'Library/Caches/ms-playwright/chromium-1234/chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing');
  const browser = await chromium.launch({ executablePath: exe, headless: true });
  const page = await browser.newPage();
  // 先打开页面（空列表状态也行），等构建发起后由 refreshJobs 自动出现新 job
  await page.goto(`${process.env.B}/?t=${process.env.T}`, { timeout: 20000 });
  await page.waitForURL(u => !u.searchParams.get('t'), { timeout: 10000 });
  await page.waitForSelector('.job', { timeout: 20000 });
  // 等 3 秒让页面稳定，然后点开最新的 job（外部脚本此刻正在发起洪峰构建）
  await page.waitForTimeout(3000);
  const jobs = await page.$$eval('.job', els => els.map(e => e.textContent.trim().slice(0, 40)));
  console.log('当前条目: ' + JSON.stringify(jobs));
  await page.click('.job:has-text("flood")', { timeout: 8000 }).catch(() => console.log('(没有 flood job——外部构建可能未发起)'));
  // 每 4 秒采样一次徽标，共 8 次
  for (let i = 0; i < 8; i++) {
    await page.waitForTimeout(4000);
    const t = await page.$eval('#last-event', e => e.textContent.trim()).catch(() => '(取不到)');
    console.log(`采样${i + 1}: ${t}`);
  }
  await browser.close(); process.exit(0);
})().catch(e => { console.log('❌ ' + e.message.split('\n')[0]); process.exit(1); });
