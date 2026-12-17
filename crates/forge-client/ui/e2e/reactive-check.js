// 判定：minor（选中落定前点诊断不自动补载）是否独立于 ?job= 旧格式 bug
// 方法：先 /?t= 换 cookie（新格式阶段），再直接深链 /<project>/<jobId>（新格式），
//       立即点诊断 tab，读 selected/diagState/占位符——selected 应非 null（旧 bug 不在场）
const { chromium } = require('playwright-core');
const os = require('os'); const path = require('path');
setTimeout(() => { console.log('❌ 超时'); process.exit(3); }, 60000);
(async () => {
  const exe = path.join(os.homedir(), 'Library/Caches/ms-playwright/chromium-1234/chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing');
  const browser = await chromium.launch({ executablePath: exe, headless: false });
  const page = await browser.newPage();
  await page.goto(`${process.env.B}/?t=${process.env.T}`, { timeout: 20000 });   // 换 cookie
  await page.waitForURL(u => !u.searchParams.get('t'), { timeout: 10000 });
  await page.waitForSelector('.job', { timeout: 15000 });
  // 新格式深链（从侧栏 job 的 data-id 拿一个真实 job 与其 project）
  const target = await page.evaluate(() => {
    const el = [...document.querySelectorAll('.job')].find(e => e.textContent.includes('job_qafake1'));
    return el?.dataset.id;
  });
  console.log('新格式深链目标: ' + target);
  // 直接构造新格式 URL：/qa-seed/<id>（project 从列表 API 已知）
  await page.goto(`${process.env.B}/qa-seed/${target}`, { timeout: 20000 });
  await page.waitForTimeout(400);   // 立刻（选中刚落定）点诊断
  const s1 = await page.evaluate(() => ({ selected, diagState, dhead: document.querySelectorAll('#diag-spacer .dhead').length, head: document.getElementById('diag-head')?.textContent.replace(/\s+/g,' ').slice(0, 40) }));
  console.log('立即点诊断后(0.4s): ' + JSON.stringify(s1));
  await page.waitForTimeout(4000);  // 等 4 秒——看选中落定后是否自动补载
  const s2 = await page.evaluate(() => ({ selected, diagState, drow: document.querySelectorAll('#diag-spacer .drow').length, head: document.getElementById('diag-head')?.textContent.replace(/\s+/g,' ').slice(0, 40) }));
  console.log('4 秒后(不动): ' + JSON.stringify(s2));
  console.log(s2.drow > 0 ? '✅ 选中落定后自动补载——无反应式触发问题' : (s2.diagState === 'loading' ? '⚠ loading 卡住' : '🔴 仍未自动补载——minor 独立成立（诊断 tab 缺反应式触发）'));
  await browser.close(); process.exit(0);
})().catch(e => { console.log('❌ ' + e.message.split('\n')[0]); process.exit(1); });
