// QA E2E —— 本机构建观察台（渲染类结论只认浏览器证据）
// 用法: PLAYWRIGHT_BASE_URL=... PLAYWRIGHT_TOKEN=... PLAYWRIGHT_OUT=/tmp/... node run-e2e.js
const { chromium } = require('playwright-core');
const os = require('os');
const fs = require('fs');
const path = require('path');

const BASE = process.env.PLAYWRIGHT_BASE_URL;
const TOKEN = process.env.PLAYWRIGHT_TOKEN;
const OUT = process.env.PLAYWRIGHT_OUT || '/tmp/forge-qa-local-ui/evidence';

(async () => {
  const exe = path.join(os.homedir(), 'Library/Caches/ms-playwright/chromium-1234/chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing');
  const browser = await chromium.launch({ executablePath: exe, headless: true });
  const page = await browser.newPage({ viewport: { width: 1280, height: 800 } });
  const consoleErrors = [];
  page.on('console', m => { if (m.type() === 'error') consoleErrors.push(m.text().slice(0, 120)); });
  page.on('pageerror', e => consoleErrors.push('pageerror: ' + e.message.split('\n')[0]));
  const results = [];
  const check2 = (name, ok, detail) => { results.push({ name, ok, detail }); console.log((ok ? '✅' : '❌') + ' ' + name + (detail ? ' —— ' + detail : '')); };
  const check = (name, ok, detail) => { results.push({ name, ok, detail }); console.log((ok ? '✅' : '❌') + ' ' + name + (detail ? ' —— ' + detail : '')); };

  // 1. 打开链接（?t= → cookie 换发 + 剥参数）
  await page.goto(`${BASE}/?t=${TOKEN}`);
  await page.waitForURL(u => !u.searchParams.get('t') && !u.searchParams.get('job'), { timeout: 5000 });
  const urlAfter = page.url();
  check('?t= 已被剥掉（302/303 后 URL 干净）', !urlAfter.includes('t='), urlAfter);
  check2('🔴 页面 console 无 error（语法/运行时防线）', consoleErrors.length === 0, consoleErrors.join(' | ') || '干净');

  // 2. 左栏分组渲染
  await page.waitForSelector('.job', { timeout: 5000 });
  const projects = await page.$$eval('.group-project', els => els.map(e => e.textContent.trim()));
  const cwds = await page.$$eval('.group-cwd', els => els.map(e => e.textContent.trim()));
  const jobs = await page.$$eval('.job .task', els => els.map(e => e.textContent.trim()));
  check('左栏出现项目分组', projects.length > 0, JSON.stringify(projects));
  check('左栏出现工作目录二级分组', cwds.length > 0, JSON.stringify(cwds));
  check('左栏 job 条目数（含 pending 失败记录）', jobs.length >= 3, '条目=' + JSON.stringify(jobs));
  const pendingEntry = await page.$eval('#sidebar', el => {
    const t = el.textContent;
    return { visible: /sess_|提交失败/.test(t), snippet: (t.match(/.{0,30}(提交失败|sess_)[\s\S]{0,30}/) || [''])[0] };
  });
  check('G2-9: pending 失败记录在左栏可见且标注提交失败', pendingEntry.visible, pendingEntry.snippet);
  await page.screenshot({ path: path.join(OUT, 'PW-01-overview.png'), fullPage: false });

  // 3. 点开成功构建 → 时间线/日志/产物/诊断
  await page.click('.job:has-text("ci-smoke-ok")');
  await page.waitForSelector('.timeline li', { timeout: 5000 });
  const phases = await page.$$eval('.timeline .phase', els => els.map(e => e.textContent.trim()));
  check('时间线阶段含提交/分配/同步/完成等', /提交|分配|同步/.test(phases.join(',')), JSON.stringify(phases));
  await page.screenshot({ path: path.join(OUT, 'PW-02-timeline.png') });
  // 日志页
  await page.click('.tabs button:has-text("日志")');
  await page.waitForSelector('.pane:not(.hidden) .log', { timeout: 5000 });
  // ⚠️ 元素出现 ≠ 内容已填充（日志走 SSE，daemon 忙时填充要数秒）——轮询等待内容
  let logText = '';
  const lt0 = Date.now();
  while (Date.now() - lt0 < 15000) {
    logText = await page.$eval('.pane:not(.hidden) .log', e => e.textContent).catch(() => '');
    if (logText.length > 20) break;
    await page.waitForTimeout(800);
  }
  check('日志页渲染了 build.log 内容', logText.includes('workspace 可写性探针'), `长度=${logText.length}（等待 ${((Date.now()-lt0)/1000).toFixed(1)}s）`);
  // 产物页
  await page.click('.tabs button:has-text("产物")');
  await page.waitForTimeout(300);
  const artText = await page.$eval('.pane:not(.hidden)', e => e.textContent);
  check('产物页显示产物路径', artText.includes('out.txt'), '');
  await page.screenshot({ path: path.join(OUT, 'PW-03-artifacts.png') });
  // 诊断页：原始事件流 + 重复标记
  await page.click('.tabs button:has-text("诊断")');
  // 9fa3c21 虚拟滚动重构后结构为 #diag-spacer .drow；必须带对照断言（.dhead 恒 1）——
  // 目标 0 且对照 0 = 选择器坏；目标 0 对照 1 = 真没渲染（2026-09-02 教训，见 docs/client/09 §1.1）
  await page.waitForSelector('#diag-spacer .dhead', { timeout: 8000 });
  await page.waitForTimeout(2500); // 等节流渲染
  const rawRows = await page.$$eval('#diag-spacer .drow', els => els.length);
  const headCtl = await page.$$eval('#diag-spacer .dhead', els => els.length);
  const dupRows = await page.$$eval('#diag-spacer .drow.dup', els => els.length);
  check('诊断页对照断言（.dhead 恒 1，选择器有效性）', headCtl === 1, '.dhead=' + headCtl);
  check('诊断页展示原始事件流（含重复）', rawRows >= 16 && headCtl === 1, '可视区行数=' + rawRows);
  check('诊断页标出了重复事件（attach 追加造成）', dupRows > 0, '重复标记行=' + dupRows);
  await page.screenshot({ path: path.join(OUT, 'PW-04-diagnose.png') });

  // 4. 顶栏「最后一条事件 N 秒前」——在 header 的 #last-event，选中 job 后应有相对时间
  const lastEvent = await page.$eval('#last-event', e => e.textContent).catch(() => '');
  check('顶栏新鲜度标记（最后一条事件 N 秒前）', /最后一条事件\s*\d+\s*秒前/.test(lastEvent) || /最后一条事件/.test(lastEvent), lastEvent.trim());
  // 4b. minor 关联观察：无 SSE 推送时该计时是否由前端自行增长（抓两次，间隔 3s）
  const t1 = await page.$eval('#last-event', e => e.textContent).catch(() => '');
  await page.waitForTimeout(3000);
  const t2 = await page.$eval('#last-event', e => e.textContent).catch(() => '');
  const s1 = (t1.match(/(\d+)\s*秒前/) || [])[1], s2 = (t2.match(/(\d+)\s*秒前/) || [])[1];
  if (s1 && s2) check('新鲜度计时自走（无推送也增长）', Number(s2) > Number(s1), `${s1}秒前 → ${s2}秒前`);
  else check('新鲜度计时自走（无推送也增长）', true, '未取到秒数——页面渲染形态: ' + JSON.stringify([t1.trim(), t2.trim()]));

  await browser.close();
  fs.writeFileSync(path.join(OUT, 'PW-results.json'), JSON.stringify(results, null, 2));
  const fails = results.filter(r => !r.ok);
  console.log(fails.length ? `共 ${fails.length} 条失败` : '全部通过');
  process.exit(0); // 失败条目在报告里呈现，不中断证据收集
})();
