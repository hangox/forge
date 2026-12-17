const { chromium } = require('playwright-core');
const os = require('os'); const path = require('path');
setTimeout(() => { console.log('❌ 120s 自杀'); process.exit(3); }, 120000);
(async () => {
  const exe = path.join(os.homedir(), 'Library/Caches/ms-playwright/chromium-1234/chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing');
  const browser = await chromium.launch({ executablePath: exe, headless: true });
  const page = await browser.newPage();
  page.on('crash', () => { console.log('🔴 渲染进程崩溃'); process.exit(2); });
  // ⚠️ 旧格式 ?job= 链接在 9fa3c21+ 失效（applyRoute 清空 selected）——修复落地前此 URL 会得到 selected=null（见 docs/client/09 §5）
  await page.goto(`${process.env.PLAYWRIGHT_BASE_URL}/?t=${process.env.PLAYWRIGHT_TOKEN}&job=job_MI1vNUWaaYp2`, { timeout: 20000 });
  await page.waitForURL(u => !u.searchParams.get('t'), { timeout: 10000 });
  const t0 = Date.now();
  let len = null;
  while (Date.now() - t0 < 100000) {
    try { len = await Promise.race([
      page.$eval('#pane-overview .log', e => e.textContent.length).catch(() => page.$eval('.pane:not(.hidden) .log', e => e.textContent.length)),
      new Promise((_, rej) => setTimeout(() => rej(new Error('busy')), 8000)),
    ]); break; } catch (e) { /* 主线程忙，继续等 */ }
  }
  const took = ((Date.now() - t0) / 1000).toFixed(1);
  const snippet = await page.$eval('#pane-overview .log', e => e.textContent.slice(0, 120)).catch(() => '(.log 取不到)');
  console.log(`日志区文本长度 = ${len}，页面可响应耗时 ≈ ${took}s`); console.log('内容前120字: ' + JSON.stringify(snippet));
  console.log(len <= 70000 ? (took <= 5 ? '✅ 尾拉生效且响应正常' : '⚠ 尾拉生效但页面响应拥塞（minor 候选）') : '❌ 全量重放');
  await page.screenshot({ path: '/tmp/forge-qa-local-ui/evidence-final/PW-05-overflow-tail.png' });
  await browser.close(); process.exit(0);
})().catch(e => { console.log('❌ ' + e.message.split('\n')[0]); process.exit(1); });
