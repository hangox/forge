const { chromium } = require('playwright-core');
const os = require('os'); const path = require('path');
const step = m => console.log('[step] ' + m);
setTimeout(() => { console.log('❌ 整体超时自杀（90s）'); process.exit(3); }, 90000);
(async () => {
  const exe = path.join(os.homedir(), 'Library/Caches/ms-playwright/chromium-1234/chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing');
  const browser = await chromium.launch({ executablePath: exe, headless: true });
  const page = await browser.newPage();
  page.on('crash', () => { console.log('🔴 渲染进程崩溃！'); process.exit(2); });
  page.on('pageerror', e => console.log('[pageerror] ' + e.message.split('\n')[0]));
  step('深链打开溢出 job');
  // ⚠️ 旧格式 ?job= 链接在 9fa3c21+ 失效（applyRoute 清空 selected）——修复落地前此 URL 会得到 selected=null（见 docs/client/09 §5）
  await page.goto(`${process.env.PLAYWRIGHT_BASE_URL}/?t=${process.env.PLAYWRIGHT_TOKEN}&job=job_MI1vNUWaaYp2`, { timeout: 20000 });
  step('等 URL 剥参');
  await page.waitForURL(u => !u.searchParams.get('t'), { timeout: 10000 });
  step('等 15s（tail 拉取 + SSE 稳定）');
  await page.waitForTimeout(15000);
  step('取日志区文本长度');
  const len = await Promise.race([
    page.$eval('#pane-overview .log', e => e.textContent.length).catch(() => page.$eval('.pane:not(.hidden) .log', e => e.textContent.length)),
    new Promise((_, rej) => setTimeout(() => rej(new Error('eval 15s 无响应')), 15000)),
  ]);
  console.log(`溢出 job 日志区 DOM 文本长度 = ${len}（期望 ≤ 70000；≈9000000 = 全量重放）`);
  console.log(len <= 70000 ? '✅ 尾部拉取生效' : '❌ 疑似全量重放');
  await page.screenshot({ path: '/tmp/forge-qa-local-ui/evidence-final/PW-05-overflow-tail.png' });
  await browser.close(); process.exit(0);
})().catch(e => { console.log('❌ 异常: ' + e.message.split('\n')[0]); process.exit(1); });
