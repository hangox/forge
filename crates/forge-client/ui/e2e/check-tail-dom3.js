const { chromium } = require('playwright-core');
const os = require('os'); const path = require('path');
setTimeout(() => { console.log('❌ 100s 自杀'); process.exit(3); }, 100000);
(async () => {
  const exe = path.join(os.homedir(), 'Library/Caches/ms-playwright/chromium-1234/chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing');
  const browser = await chromium.launch({ executablePath: exe, headless: true });
  const page = await browser.newPage();
  page.on('crash', () => { console.log('🔴 渲染进程崩溃'); process.exit(2); });
  // ⚠️ 旧格式 ?job= 链接在 9fa3c21+ 失效（applyRoute 清空 selected）——修复落地前此 URL 会得到 selected=null（见 docs/client/09 §5）
  await page.goto(`${process.env.PLAYWRIGHT_BASE_URL}/?t=${process.env.PLAYWRIGHT_TOKEN}&job=job_MI1vNUWaaYp2`, { timeout: 20000 });
  await page.waitForURL(u => !u.searchParams.get('t'), { timeout: 10000 });
  await page.waitForSelector('.job.active', { timeout: 15000 });   // 等 job 选中
  await page.click('.tabs button:has-text("日志")');
  // 轮询 #log-box 直到它包含 overflow 内容或 60s
  const t0 = Date.now(); let len = -1;
  while (Date.now() - t0 < 60000) {
    try {
      len = await Promise.race([
        page.$eval('#log-box', e => e.textContent.length),
        new Promise((_, rej) => setTimeout(() => rej(new Error('busy')), 6000)),
      ]);
      if (len > 100) break;
    } catch (e) {}
    await page.waitForTimeout(1000);
  }
  const txt = await page.$eval('#log-box', e => e.textContent.slice(0, 100)).catch(() => '(取不到)');
  console.log(`#log-box 长度 = ${len}，耗时 ≈ ${((Date.now()-t0)/1000).toFixed(1)}s`);
  console.log('内容开头: ' + JSON.stringify(txt));
  console.log(len > 100 && len <= 70000 ? '✅ 日志 tab 呈现尾部内容（≤64KB）' : (len > 70000 ? '❌ 疑似全量' : '⚠ 60s 内未填充——记录形态'));
  await page.screenshot({ path: '/tmp/forge-qa-local-ui/evidence-final/PW-05-overflow-tail.png' });
  await browser.close(); process.exit(0);
})().catch(e => { console.log('❌ ' + e.message.split('\n')[0]); process.exit(1); });
