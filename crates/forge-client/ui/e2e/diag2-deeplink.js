const { chromium } = require('playwright-core');
const os = require('os'); const path = require('path');
setTimeout(() => { console.log('❌ 超时'); process.exit(3); }, 120000);
(async () => {
  const exe = path.join(os.homedir(), 'Library/Caches/ms-playwright/chromium-1234/chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing');
  const browser = await chromium.launch({ executablePath: exe, headless: false });
  const page = await browser.newPage();
  for (let round = 1; round <= 2; round++) {
  // ⚠️ 旧格式 ?job= 链接在 9fa3c21+ 失效（applyRoute 清空 selected）——修复落地前此 URL 会得到 selected=null（见 docs/client/09 §5）
    await page.goto(`${process.env.B}/?t=${process.env.T}&job=job_MI1vNUWaaYp2`, { timeout: 20000 });
    await page.waitForTimeout(2000);
    await page.click('.tabs button:has-text("诊断")');
    await page.waitForTimeout(1200);
    const s1 = await page.evaluate(() => ({ diagState, diagGen, selected, rawLen: diagRaw.length, head: document.getElementById('diag-head')?.textContent.replace(/\s+/g,' ').slice(0,60) }));
    console.log(`第${round}轮 点诊断后1.2s: ` + JSON.stringify(s1));
    await page.waitForTimeout(5000);
    const s2 = await page.evaluate(() => ({ diagState, rawLen: diagRaw.length, drow: document.querySelectorAll('#diag-spacer .drow').length, head: document.getElementById('diag-head')?.textContent.replace(/\s+/g,' ').slice(0,60) }));
    console.log(`第${round}轮 再等5s: ` + JSON.stringify(s2));
    // 再点一次别的 tab 再回诊断（模拟用户重试）
    await page.click('.tabs button:has-text("概览")');
    await page.click('.tabs button:has-text("诊断")');
    await page.waitForTimeout(3000);
    const s3 = await page.evaluate(() => ({ diagState, rawLen: diagRaw.length, drow: document.querySelectorAll('#diag-spacer .drow').length, head: document.getElementById('diag-head')?.textContent.replace(/\s+/g,' ').slice(0,60) }));
    console.log(`第${round}轮 切走再切回: ` + JSON.stringify(s3));
  }
  await browser.close(); process.exit(0);
})().catch(e => { console.log('❌ ' + e.message.split('\n')[0]); process.exit(1); });
