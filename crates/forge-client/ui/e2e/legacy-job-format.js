// 🔴 旧格式 ?job= 兼容金丝雀（e2e 中唯一走旧格式的用例）
// 9fa3c21+ 旧格式失效（applyRoute 把 selectJob 的结果清掉，selected=null）——developer 修复中。
// 修复判据：本脚本从 ❌ 转 ✅；修复前它就是「旧格式零覆盖」的补位哨兵。
// 见 docs/client/09-本机构建观察台-测试手册.md §5
const { chromium } = require('playwright-core');
const os = require('os'); const path = require('path');
(async () => {
  const exe = path.join(os.homedir(), 'Library/Caches/ms-playwright/chromium-1234/chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing');
  const browser = await chromium.launch({ executablePath: exe, headless: false });
  const page = await browser.newPage();
  const job = process.env.JOB || 'job_qafake1';
  await page.goto(`${process.env.B}/?t=${process.env.T}&job=${job}`, { timeout: 20000 });   // 旧格式
  await page.waitForTimeout(2500);   // 等 boot + applyRoute + 刷新周期
  const s = await page.evaluate((j) => ({ selected, match: selected === j, dhead: document.querySelectorAll('#diag-spacer .dhead').length }), job);
  console.log(JSON.stringify(s));
  console.log(s.match ? '✅ 旧格式兼容已修复（selected 正确）' : '❌ 旧格式仍失效（selected=null/不匹配）——已知 bug 未落地');
  await browser.close(); process.exit(s.match ? 0 : 1);
})().catch(e => { console.log('❌ ' + e.message.split('\n')[0]); process.exit(1); });
