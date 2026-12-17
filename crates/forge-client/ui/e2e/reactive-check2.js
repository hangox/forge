// 正确形态：先开诊断 tab（未选中）→ 再选 job → 诊断是否反应式加载
const { chromium } = require('playwright-core');
const os = require('os'); const path = require('path');
setTimeout(() => { console.log('❌ 超时'); process.exit(3); }, 60000);
(async () => {
  const exe = path.join(os.homedir(), 'Library/Caches/ms-playwright/chromium-1234/chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing');
  const browser = await chromium.launch({ executablePath: exe, headless: false });
  const page = await browser.newPage();
  await page.goto(`${process.env.B}/?t=${process.env.T}`, { timeout: 20000 });
  await page.waitForURL(u => !u.searchParams.get('t'), { timeout: 10000 });
  await page.waitForSelector('.job', { timeout: 15000 });
  await page.click('.tabs button:has-text("诊断")');           // 先开诊断 tab（未选中）
  await page.waitForTimeout(500);
  const s1 = await page.evaluate(() => ({ selected, diagState, dhead: document.querySelectorAll('#diag-spacer .dhead').length, head: document.getElementById('diag-head')?.textContent.replace(/\s+/g,' ').slice(0, 36) }));
  console.log('开诊断tab(未选中): ' + JSON.stringify(s1));
  await page.click('.job:has-text("job_qafake1")');            // 再选中
  await page.waitForTimeout(4000);                             // 4 秒不动——看是否反应式补载
  const s2 = await page.evaluate(() => ({ selected, diagState, drow: document.querySelectorAll('#diag-spacer .drow').length, dhead: document.querySelectorAll('#diag-spacer .dhead').length, head: document.getElementById('diag-head')?.textContent.replace(/\s+/g,' ').slice(0, 40) }));
  console.log('选中后4s(不动): ' + JSON.stringify(s2));
  console.log(s2.dhead === 1 && s2.drow > 0 ? '✅ 反应式加载生效（选中即补载）' : '🔴 诊断 tab 已开但不反应式加载——minor 独立成立');
  await browser.close(); process.exit(0);
})().catch(e => { console.log('❌ ' + e.message.split('\n')[0]); process.exit(1); });
