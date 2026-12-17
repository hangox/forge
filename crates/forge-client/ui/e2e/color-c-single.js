const { chromium } = require('playwright-core');
const os = require('os'); const path = require('path');
setTimeout(() => { console.log('❌ 超时'); process.exit(3); }, 120000);
(async () => {
  const exe = path.join(os.homedir(), 'Library/Caches/ms-playwright/chromium-1234/chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing');
  const browser = await chromium.launch({ executablePath: exe, headless: true });
  const page = await browser.newPage();
  // ⚠️ 旧格式 ?job= 链接在 9fa3c21+ 失效（applyRoute 清空 selected）——修复落地前此 URL 会得到 selected=null（见 docs/client/09 §5）
  await page.goto(`${process.env.B}/?t=${process.env.T}&job=job_HVUULBYUbKiH`, { timeout: 20000 });
  await page.waitForURL(u => !u.searchParams.get('t'), { timeout: 10000 });
  await page.waitForSelector('.job.active', { timeout: 15000 });
  await page.waitForTimeout(1500);
  // 单会话：灌未闭合紫色 + 5200 行，等 flush+裁剪，然后在同一页面里比对同一行
  const r = await page.evaluate(async () => {
    const sleep = ms => new Promise(res => setTimeout(res, ms));
    pendingNew.push('\x1b[35mQA-C-START'); scheduleLogFlush(); await sleep(500);
    for (let i = 0; i < 5200; i++) pendingNew.push('QA-C-FILLER-' + i); scheduleLogFlush();
    await sleep(2000);
    const findColor = (root, txt) => {
      const w = document.createTreeWalker(root, NodeFilter.SHOW_TEXT);
      let n; while ((n = w.nextNode())) if (n.textContent.includes(txt)) return getComputedStyle(n.parentElement).color;
      return '(未找到)';
    };
    return {
      overview: findColor(document.querySelector('#pane-overview'), 'QA-C-FILLER-5100'),
      logTab: findColor(document.getElementById('log-box'), 'QA-C-FILLER-5100'),
      ovHtml: (document.querySelector('#pane-overview').innerHTML.match(/QA-C-FILLER-5100[\s\S]{0,0}/) ? '有' : '无'),
    };
  });
  console.log('同一行 QA-C-FILLER-5100（未闭合紫内）：');
  console.log('  概览页: ' + r.overview);
  console.log('  日志tab: ' + r.logTab);
  if (r.overview === '(未找到)' || r.logTab === '(未找到)') { console.log('⚠ 有容器未含该行，无法比对'); process.exit(1); }
  console.log(r.overview === r.logTab ? '✅ 两处颜色一致（:313 疑点排除）' : '🔴 两处不一致——概览尾部渲染漏传 SGR 状态（实锤）');
  process.exit(r.overview === r.logTab ? 0 : 2);
})().catch(e => { console.log('❌ ' + e.message.split('\n')[0]); process.exit(1); });
