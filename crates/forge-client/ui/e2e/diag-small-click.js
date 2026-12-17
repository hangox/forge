const { chromium } = require('playwright-core');
const os = require('os'); const path = require('path');
setTimeout(() => { console.log('❌ 超时'); process.exit(3); }, 80000);
(async () => {
  const exe = path.join(os.homedir(), 'Library/Caches/ms-playwright/chromium-1234/chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing');
  const browser = await chromium.launch({ executablePath: exe, headless: false });
  const page = await browser.newPage();
  await page.goto(`${process.env.B}/?t=${process.env.T}`, { timeout: 20000 });
  await page.waitForURL(u => !u.searchParams.get('t'), { timeout: 10000 });
  await page.waitForSelector('.job', { timeout: 15000 });
  await page.click('.job:has-text("ci-smoke-ok")');           // 点击路径选普通 job
  await page.waitForTimeout(1500);
  await page.click('.tabs button:has-text("诊断")');
  await page.waitForTimeout(5000);
  const rows = await page.$$eval('table.raw tbody tr', els => els.length).catch(() => -1);
  console.log(`小 job 点击路径诊断行数: ${rows}（16 预期——若 0 则点击路径诊断整体坏，与 job 大小无关）`);
  await browser.close(); process.exit(0);
})().catch(e => { console.log('❌ ' + e.message.split('\n')[0]); process.exit(1); });
