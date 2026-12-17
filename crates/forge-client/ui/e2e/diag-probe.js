// ⚠️ 已废弃（2026-09-02）：本脚本数 table.raw tbody tr——9fa3c21 虚拟滚动重构后该元素不存在，恒返回 0。
// 用 diag2-verify.js（新选择器 + 对照断言）替代。保留仅作「选择器过时恒 0 与真空同形」的案例存档。
// 见 docs/client/09-本机构建观察台-测试手册.md §1.1
const { chromium } = require('playwright-core');
const os = require('os'); const path = require('path');
setTimeout(() => { console.log('❌ 超时'); process.exit(3); }, 100000);
(async () => {
  const exe = path.join(os.homedir(), 'Library/Caches/ms-playwright/chromium-1234/chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing');
  const browser = await chromium.launch({ executablePath: exe, headless: true });
  const page = await browser.newPage();
  const errs = []; page.on('pageerror', e => errs.push(e.message.split('\n')[0]));
  for (const job of ['job_HVUULBYUbKiH', 'job_MI1vNUWaaYp2']) {
  // ⚠️ 旧格式 ?job= 链接在 9fa3c21+ 失效（applyRoute 清空 selected）——修复落地前此 URL 会得到 selected=null（见 docs/client/09 §5）
    await page.goto(`${process.env.B}/?t=${process.env.T}&job=${job}`, { timeout: 20000 });
    await page.waitForURL(u => !u.searchParams.get('t'), { timeout: 10000 });
    await page.waitForTimeout(1000);
    await page.click('.tabs button:has-text("诊断")');
    // 懒加载+节流：轮询等行数稳定
    let rows = -1, stable = 0, last = -1;
    const t0 = Date.now();
    while (Date.now() - t0 < 25000) {
      const n = await Promise.race([
        page.$$eval('table.raw tbody tr', els => els.length).catch(() => -1),
        new Promise(res => setTimeout(() => res(-2), 6000)),
      ]);
      if (n === last) { stable++; if (stable >= 2 && n >= 0) break; } else { stable = 0; last = n; }
      rows = n; await page.waitForTimeout(1200);
    }
    const dups = await page.$$eval('table.raw tr.dup', els => els.length).catch(() => '?');
    console.log(`${job}: 诊断行数=${rows}（等待 ${( (Date.now()-t0)/1000 ).toFixed(1)}s） 重复标记行=${dups}`);
  }
  console.log('pageerror: ' + (errs.length ? errs.join('|') : '无'));
  await browser.close(); process.exit(0);
})().catch(e => { console.log('❌ ' + e.message.split('\n')[0]); process.exit(1); });
