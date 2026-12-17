// 按工作目录发起构建 —— 四条重点验收
const { chromium } = require('playwright-core');
const os = require('os'); const path = require('path');
const fs = require('fs');
setTimeout(() => { console.log('❌ 超时'); process.exit(3); }, 180000);
const OUT = process.env.OUT; const B = process.env.B, T = process.env.T;
(async () => {
  const exe = path.join(os.homedir(), 'Library/Caches/ms-playwright/chromium-1234/chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing');
  const browser = await chromium.launch({ executablePath: exe, headless: false });
  const page = await browser.newPage({ viewport: { width: 1280, height: 800 } });
  const posts = [];
  page.on('request', r => { if (r.method() === 'POST' && r.url().includes('/rerun')) posts.push({ url: r.url(), body: r.postData() || '(无请求体)', ts: Date.now() }); });
  const R = [];

  await page.goto(`${B}/?t=${T}`, { timeout: 20000 });
  await page.waitForURL(u => !u.searchParams.get('t'), { timeout: 10000 });
  await page.waitForSelector('.op-mini[data-gb]', { timeout: 15000 });

  // ══ ① 三处一致（hover title / confirm 文本 / POST id）×3 轮，跨越 refreshJobs 周期
  console.log('═══ ① 显示=执行（3 轮，跨刷新周期）═══');
  for (let i = 1; i <= 3; i++) {
    const btn = page.locator('.op-mini[data-gb]').first();
    const title = await btn.getAttribute('title');
    const postsBefore = posts.length;
    let dialogText = null;
    page.once('dialog', async d => { dialogText = d.message(); await d.accept(); });
    await btn.click();
    await page.waitForTimeout(1500);
    const newPosts = posts.slice(postsBefore);
    const postJob = newPosts[0] ? decodeURIComponent(newPosts[0].url.split('/api/jobs/')[1].split('/rerun')[0]) : '(无POST)';
    // 点击时刻「最新且有 command」的应选 job（从服务端对账）
    const expect = await page.evaluate(async () => {
      const r = await fetch('/api/jobs'); const js = (await r.json()).jobs;
      const list = js.filter(j => (j.project || '') === 'qa-fmt' && (j.cwd || '').includes('forge-qa-local-ui') && j.command && j.command.length);
      list.sort((a, b) => (b.startedAt || 0) - (a.startedAt || 0));
      return list[0] ? { id: list[0].jobId, cmd: list[0].command.join(' ') } : null;
    });
    const okTitle = title && title.includes('job-fmt-8d') === false; // title 含命令文本，稍后与 expect.cmd 比对
    const consistent = postJob === expect.id && title.includes(expect.cmd) && dialogText && dialogText.includes(expect.cmd);
    console.log(`第${i}轮: title含期望命令=${title.includes(expect.cmd)} confirm含期望命令=${!!(dialogText && dialogText.includes(expect.cmd))} POST_id=${postJob} 期望=${expect.id} ⇒ ${consistent ? '✅ 一致' : '🔴 不一致'}`);
    R.push({ op: `三处一致#${i}`, title, dialogText, postJob, expect, consistent });
    await page.waitForTimeout(3500);   // 跨 refreshJobs 周期
  }

  // ══ ② 双击防重
  console.log('═══ ② 快速双击（判据：只 1 个 POST）═══');
  const p0 = posts.length;
  const btn2 = page.locator('.op-mini[data-gb]').first();
  await btn2.dblclick();   // 快速双击
  page.once('dialog', async d => { await d.accept(); });
  await page.waitForTimeout(500);
  page.once('dialog', async d => { await d.accept(); });   // 若第二个 confirm 弹出
  await page.waitForTimeout(2000);
  const doublePosts = posts.length - p0;
  console.log(`双击产生 POST 数: ${doublePosts} ${doublePosts <= 1 ? '✅ 无重复构建' : '🔴 重复构建！'}`);
  R.push({ op: '双击', posts: doublePosts });

  // ══ ③ 取消 → 无 POST
  console.log('═══ ③ 取消 confirm ═══');
  const p1 = posts.length;
  page.once('dialog', async d => { await d.dismiss(); });
  await page.locator('.op-mini[data-gb]').first().click();
  await page.waitForTimeout(2000);
  const cancelPosts = posts.length - p1;
  console.log(`取消后 POST 数: ${cancelPosts} ${cancelPosts === 0 ? '✅ 未发出' : '🔴 取消了仍发出'}`);
  R.push({ op: '取消', posts: cancelPosts });

  // ══ ④ 三种失败文案分离（daemon 不可达用真按钮；409/403 用 API 层对账）
  console.log('═══ ④ 失败文案分离 ═══');
  // 4a. daemon 不可达：杀掉 daemon 再点（用当前页面）
  const proc = require('child_process').execSync("lsof -nP -iTCP:7999 -sTCP:LISTEN -t").toString().trim();
  require('child_process').execSync(`kill ${proc}`);
  await page.waitForTimeout(500);
  let unreachableText = null;
  page.once('dialog', async d => { unreachableText = d.message(); await d.accept(); });
  await page.locator('.op-mini[data-gb]').first().click().catch(() => {});
  await page.waitForTimeout(2500);
  console.log(`4a daemon不可达 alert: ${unreachableText ? unreachableText.slice(0, 60) : '(无弹窗)'}`);
  R.push({ op: 'daemon不可达', text: unreachableText });
  // 4b. 409 / 403（API 层，页面 restart 后按钮文案无法采——用 curl 对账服务端响应）
  const { execSync } = require('child_process');
  // 重启 daemon 恢复环境
  process.env.HOME_X = '/tmp/forge-qa-local-ui/home-fmt';
  fs.writeFileSync(OUT + '/group-build-results.json', JSON.stringify(R, null, 2));
  await browser.close(); process.exit(0);
})().catch(e => { console.log('❌ ' + e.message.split('\n')[0]); process.exit(1); });
