const { chromium } = require('playwright-core');
const os = require('os'); const path = require('path');
setTimeout(() => { console.log('❌ 超时'); process.exit(3); }, 90000);
(async () => {
  const exe = path.join(os.homedir(), 'Library/Caches/ms-playwright/chromium-1234/chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing');
  const browser = await chromium.launch({ executablePath: exe, headless: true });
  const page = await browser.newPage();
  // ⚠️ 旧格式 ?job= 链接在 9fa3c21+ 失效（applyRoute 清空 selected）——修复落地前此 URL 会得到 selected=null（见 docs/client/09 §5）
  await page.goto(`${process.env.B}/?t=${process.env.T}&job=job_MI1vNUWaaYp2`, { timeout: 20000 });
  await page.waitForURL(u => !u.searchParams.get('t'), { timeout: 10000 });
  const t0 = Date.now();
  await page.waitForSelector('.timeline li', { timeout: 40000 });
  const wait = ((Date.now()-t0)/1000).toFixed(1);
  const phases = await page.$$eval('.timeline .phase', els => els.map(e => e.textContent.trim()));
  console.log(`时间线出现于 ${wait}s，阶段: ${JSON.stringify(phases.slice(0,4))} 共${phases.length}格`);
  console.log(phases[0] === '提交' ? '✅ 首格=提交（session_started 在）' : '⚠ 首格=' + phases[0]);
  const t1 = Date.now();
  await page.evaluate('1+1');
  console.log(`选中后交互往返: ${Date.now()-t1}ms（<500ms = 不卡死）`);
  await browser.close(); process.exit(0);
})().catch(e => { console.log('❌ ' + e.message.split('\n')[0]); process.exit(1); });
