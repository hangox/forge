const { chromium } = require('playwright-core');
const os = require('os'); const path = require('path');
const fs = require('fs');
setTimeout(() => { console.log('❌ 超时'); process.exit(3); }, 150000);
const OUT = process.env.OUT; const B = process.env.B, T = process.env.T;
(async () => {
  const exe = path.join(os.homedir(), 'Library/Caches/ms-playwright/chromium-1234/chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing');
  const browser = await chromium.launch({ executablePath: exe, headless: false });
  const page = await browser.newPage({ viewport: { width: 1280, height: 800 } });
  const posts = []; const dialogs = [];
  page.on('request', r => { if (r.method() === 'POST' && r.url().includes('/rerun')) posts.push(r.url()); });
  page.on('dialog', async d => { dialogs.push(d.message().replace(/\n/g, ' | ').slice(0, 70)); try { await d.accept(); } catch (e) {} });
  const R = [];
  await page.goto(`${B}/?t=${T}`, { timeout: 20000 });
  await page.waitForURL(u => !u.searchParams.get('t'), { timeout: 10000 });
  await page.waitForSelector('.op-mini[data-gb]', { timeout: 15000 });

  // ②-b 单击 POST 恰好 = 1
  const p0 = posts.length;
  await page.locator('.op-mini[data-gb]').first().click();
  await page.waitForTimeout(2000);
  console.log(`②-b 单击 POST = ${posts.length - p0}（期望恰好 1）${posts.length - p0 === 1 ? ' ✅' : ' 🔴'}`);
  R.push({ check: '单击=1', posts: posts.length - p0 });

  // ②-c 挂起期按钮禁用：点一下后立刻读 disabled
  const dis = await page.evaluate(() => { const b = document.querySelector('.op-mini[data-gb]'); return b ? { tag: b.tagName, disabled: b.disabled || b.getAttribute('disabled') !== null || b.classList.contains('disabled') || b.hasAttribute('aria-disabled') } : null; });
  console.log(`②-c 挂起期按钮状态: ${JSON.stringify(dis)}（真 button 且 disabled=true 或等价 ⇒ ✅）`);
  R.push({ check: '挂起期禁用', ...dis });
  await page.waitForTimeout(3000);   // 等恢复

  // ②-d 三处一致复验
  const btn = page.locator('.op-mini[data-gb]').first();
  const title = await btn.getAttribute('title');
  const pd = posts.length;
  await btn.click();
  await page.waitForTimeout(1500);
  const postJob = posts[pd] ? decodeURIComponent(posts[pd].split('/api/jobs/')[1].split('/rerun')[0]) : '(无)';
  const expect = await page.evaluate(async () => {
    const r = await fetch('/api/jobs'); const js = (await r.json()).jobs;
    const list = js.filter(j => (j.project || '') === 'qa-fmt' && j.command && j.command.length);
    list.sort((a, b) => (b.startedAt || 0) - (a.startedAt || 0));
    return list[0] ? { id: list[0].jobId, cmd: list[0].command.join(' ') } : null;
  });
  const consistent = postJob === expect.id && title.includes(expect.cmd) && dialogs.some(d => d.includes(expect.cmd));
  console.log(`②-d 三处一致: title含期望=${title.includes(expect.cmd)} POST=${postJob} 期望=${expect.id} ⇒ ${consistent ? '✅' : '🔴'}`);
  R.push({ check: '三处一致', postJob, expect, consistent });

  // ④a 错误弹窗确认（读之前 dialog 记录里 daemon 不可达那条——由 group-build2 的 kill 产生，本脚本重跑一次）
  const { execSync } = require('child_process');
  const pid = execSync("lsof -nP -iTCP:7999 -sTCP:LISTEN -t").toString().trim();
  execSync(`kill ${pid}`);
  await page.waitForTimeout(600);
  const dBefore = dialogs.length;
  await page.locator('.op-mini[data-gb]').first().click({ timeout: 8000 }).catch(() => {});
  await page.waitForTimeout(3000);
  const errTexts = dialogs.slice(dBefore);
  console.log(`④a 弹窗序列: ${JSON.stringify(errTexts)}`);
  console.log(errTexts.length >= 2 && errTexts[1].includes('不可达') ? '✅ ④a 错误弹窗含「不可达」，与 confirm 分离' : '⚠ ④a 序列: ' + JSON.stringify(errTexts));
  R.push({ check: '④a 不可达', texts: errTexts });
  // 恢复 daemon
  const home = '/tmp/forge-qa-local-ui/home-fmt';
  require('child_process').spawn('/tmp/forge-qa-local-ui/forge-0b6bd48', ['ui'], { cwd: '/tmp/forge-qa-local-ui/proj-missing-config', env: { ...process.env, HOME: home }, detached: true, stdio: 'ignore' }).unref();
  await page.waitForTimeout(1500);
  fs.writeFileSync(OUT + '/gb-final.json', JSON.stringify(R, null, 2));
  await browser.close(); process.exit(0);
})().catch(e => { console.log('❌ ' + e.message.split('\n')[0]); process.exit(1); });
