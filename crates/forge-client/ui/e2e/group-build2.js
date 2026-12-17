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
  page.on('request', r => { if (r.method() === 'POST' && r.url().includes('/rerun')) posts.push(r.url()); });
  // 单一 dialog 控制器：mode 决定 accept/dismiss，每个 dialog 处理一次
  let dialogMode = 'accept';          // 'accept' | 'dismiss'
  let dialogCount = 0;
  page.on('dialog', async d => {
    dialogCount++;
    try { if (dialogMode === 'accept') await d.accept(); else await d.dismiss(); } catch (e) {}
  });
  const R = [];
  await page.goto(`${B}/?t=${T}`, { timeout: 20000 });
  await page.waitForURL(u => !u.searchParams.get('t'), { timeout: 10000 });
  await page.waitForSelector('.op-mini[data-gb]', { timeout: 15000 });
  await page.screenshot({ path: OUT + '/gb-overview.png' });

  // ══ ② 双击防重（两个 confirm 都接受，判据 POST ≤1）
  console.log('═══ ② 快速双击（双 confirm 都接受）═══');
  let dc = dialogCount; const p0 = posts.length;
  await page.locator('.op-mini[data-gb]').first().dblclick();
  await page.waitForTimeout(2500);
  const dAdded = dialogCount - dc, pAdded = posts.length - p0;
  console.log(`confirm 弹出 ${dAdded} 次，POST ${pAdded} 次 ⇒ ${pAdded <= 1 ? '✅ 无重复构建' : '🔴 双击=两台 runner'}`);
  R.push({ op: '双击', confirms: dAdded, posts: pAdded });

  // ══ ③ 取消 → 无 POST
  console.log('═══ ③ 取消 confirm ═══');
  dc = dialogCount; const p1 = posts.length; dialogMode = 'dismiss';
  await page.locator('.op-mini[data-gb]').first().click();
  await page.waitForTimeout(2000);
  dialogMode = 'accept';
  const cPosts = posts.length - p1, cConf = dialogCount - dc;
  console.log(`confirm ${cConf} 次（dismiss），POST ${cPosts} 次 ⇒ ${cPosts === 0 ? '✅ 取消后未发出' : '🔴 取消了仍发出'}`);
  // 成对判据补充（leader）：取消后按钮必须仍可用——「发起中」标志位若忘复位，按钮永久废掉
  const p1b = posts.length; let usable = false;
  await page.locator('.op-mini[data-gb]').first().click();
  await page.waitForTimeout(2000);
  usable = posts.length - p1b === 1;   // 取消后再点：confirm→accept→恰好 1 个 POST = 按钮活着
  console.log(`取消后按钮可用性: 取消后再点 POST ${posts.length - p1b} 次（期望 1）⇒ ${usable ? '✅ 按钮仍可用' : '🔴 按钮被废掉（修复把缺陷换成了另一个）'}`);
  R.push({ op: '取消后可用性', usable, postsAfter: posts.length - p1b });

  // ══ ④a daemon 不可达
  console.log('═══ ④a daemon 不可达 ═══');
  const { execSync } = require('child_process');
  let unreachable = null;
  try {
    const pid = execSync("lsof -nP -iTCP:7999 -sTCP:LISTEN -t").toString().trim();
    execSync(`kill ${pid}`);
    await page.waitForTimeout(600);
    let msg = null;
    page.once('dialog', async d => { msg = d.message(); try { await d.accept(); } catch (e) {} });
    await page.locator('.op-mini[data-gb]').first().click({ timeout: 8000 }).catch(() => {});
    await page.waitForTimeout(3000);
    unreachable = msg;
  } catch (e) { unreachable = '(探针异常: ' + e.message.split('\n')[0] + ')'; }
  console.log(`4a alert: ${unreachable ? unreachable.slice(0, 70) : '(无弹窗)'}`);
  R.push({ op: 'daemon不可达', text: unreachable });
  // 恢复 daemon
  const home = '/tmp/forge-qa-local-ui/home-fmt';
  require('child_process').spawn('/tmp/forge-qa-local-ui/forge-579368a', ['ui'], { cwd: '/tmp/forge-qa-local-ui/proj-missing-config', env: { ...process.env, HOME: home }, detached: true, stdio: 'ignore' }).unref();
  await page.waitForTimeout(1500);
  fs.writeFileSync(OUT + '/group-build2-results.json', JSON.stringify(R, null, 2));
  console.log('═══ ④b 409/403 文案（API 层对账，见后续 curl）═══');
  process.exit(0);
})().catch(e => { console.log('❌ ' + e.message.split('\n')[0]); process.exit(1); });
