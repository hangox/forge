const { chromium } = require('playwright-core');
const os = require('os'); const path = require('path');
setTimeout(() => { console.log('❌ 超时'); process.exit(3); }, 60000);
(async () => {
  const exe = path.join(os.homedir(), 'Library/Caches/ms-playwright/chromium-1234/chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing');
  const browser = await chromium.launch({ executablePath: exe, headless: true });
  const page = await browser.newPage();
  // ⚠️ 旧格式 ?job= 链接在 9fa3c21+ 失效（applyRoute 清空 selected）——修复落地前此 URL 会得到 selected=null（见 docs/client/09 §5）
  await page.goto(`${process.env.B}/?t=${process.env.T}&job=job_HVUULBYUbKiH`, { timeout: 20000 });
  await page.waitForURL(u => !u.searchParams.get('t'), { timeout: 10000 });
  await page.waitForSelector('.job.active', { timeout: 15000 });
  await page.waitForTimeout(1500);
  const r = await page.evaluate(() => {
    const findColor = (rootText, txt) => {
      const w = document.createTreeWalker(rootText, NodeFilter.SHOW_TEXT);
      let n; while ((n = w.nextNode())) if (n.textContent.includes(txt)) return getComputedStyle(n.parentElement).color;
      return '(未找到)';
    };
    return {
      overview: findColor(document.querySelector('#pane-overview'), 'QA-FILLER-4950'),
      logTab: findColor(document.getElementById('log-box'), 'QA-FILLER-4950'),
    };
  });
  console.log('同一行 QA-FILLER-4950（处于未闭合紫色内）：');
  console.log('  概览页颜色: ' + r.overview);
  console.log('  日志tab颜色: ' + r.logTab);
  console.log(r.overview === r.logTab ? '✅ 两处一致' : '🔴 两处不一致——:313 概览尾部独立渲染点漏传 SGR 状态（实锤）');
  await browser.close(); process.exit(0);
})().catch(e => { console.log('❌ ' + e.message.split('\n')[0]); process.exit(1); });
