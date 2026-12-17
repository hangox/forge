// 跨行 ANSI 状态探针：行 A 设色无 reset、经一次 flush 后行 B 应继承（增量解析的经典坑）
const { chromium } = require('playwright-core');
const os = require('os'); const path = require('path');
setTimeout(() => { console.log('❌ 超时'); process.exit(3); }, 45000);
(async () => {
  const exe = path.join(os.homedir(), 'Library/Caches/ms-playwright/chromium-1234/chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing');
  const browser = await chromium.launch({ executablePath: exe, headless: true });
  const page = await browser.newPage();
  await page.goto(`${process.env.B}/?t=${process.env.T}`, { timeout: 20000 });
  await page.waitForURL(u => !u.searchParams.get('t'), { timeout: 10000 });
  await page.waitForSelector('.job', { timeout: 10000 });
  // 深链选中 ci-smoke job 打开日志流
  // ⚠️ 旧格式 ?job= 链接在 9fa3c21+ 失效（applyRoute 清空 selected）——修复落地前此 URL 会得到 selected=null（见 docs/client/09 §5）
  await page.evaluate(() => { location.search = '?t=' + new URLSearchParams(location.search).get('t') + '&job=job_HVUULBYUbKiH'; });
  await page.waitForTimeout(2000);
  // 通过页面自己的处理路径灌两行：A 设色无 reset → 等 flush → B 无色
  const r = await page.evaluate(async () => {
    const sleep = (ms) => new Promise(res => setTimeout(res, ms));
    pendingNew.push('\x1b[31mRED-NO-RESET-A'); scheduleLogFlush();
    await sleep(600);                      // 等 A 单独走完一次 flush
    pendingNew.push('PLAIN-AFTER-B'); scheduleLogFlush();
    await sleep(600);
    const html = document.getElementById('log-box').innerHTML;
    const iA = html.indexOf('RED-NO-RESET-A'), iB = html.indexOf('PLAIN-AFTER-B');
    // 行 B 是否被包在继承颜色的 span 里（红色 class/style）——检查 B 前最近的 span 上下文
    const before = html.slice(Math.max(0, iB - 220), iB + 30);
    return { iA, iB, before };
  });
  console.log('RED 行位置:', r.iA, '| B 行位置:', r.iB);
  console.log('B 行前文 HTML（看是否有未闭合的颜色 span 包住 B）:');
  console.log(r.before);
  await browser.close(); process.exit(0);
})().catch(e => { console.log('❌ ' + e.message.split('\n')[0]); process.exit(1); });
