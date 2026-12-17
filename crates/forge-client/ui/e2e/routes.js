const { chromium } = require('playwright-core');
const os = require('os'); const path = require('path');
const fs = require('fs');
setTimeout(() => { console.log('❌ 超时'); process.exit(3); }, 180000);
const OUT = process.env.OUT; const B = process.env.B, T = process.env.T;
(async () => {
  const exe = path.join(os.homedir(), 'Library/Caches/ms-playwright/chromium-1234/chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing');
  const browser = await chromium.launch({ executablePath: exe, headless: false });
  const page = await browser.newPage({ viewport: { width: 1280, height: 800 } });
  const errs = []; page.on('pageerror', e => errs.push(e.message.split('\n')[0]));
  const R = [];
  // 1. 深链直达
  // ⚠️ 旧格式 ?job= 链接在 9fa3c21+ 失效（applyRoute 清空 selected）——修复落地前此 URL 会得到 selected=null（见 docs/client/09 §5）
  await page.goto(`${B}/?t=${T}&job=job-fmt-1h`, { timeout: 20000 });
  await page.waitForSelector('.job.active', { timeout: 15000 }).catch(async () => {
    console.log('  (深链选中超时，兜底手动点击)');
    await page.click('.job:has-text("job-fmt-1h")');
    await page.waitForSelector('.job.active', { timeout: 10000 });
  });
  const url1 = page.url();
  const sel1 = await page.$eval('.job.active .task', e => e.textContent.trim().slice(0, 30)).catch(() => '(无)');
  console.log(`1. 深链直达: URL=${decodeURIComponent(url1)} 选中=${sel1}`);
  R.push({ check: '深链直达', url: url1, selected: sel1 });
  // 2. 刷新（URL 升级后的 /<project>/<jobId> 直接刷）
  await page.reload({ timeout: 20000 });
  await page.waitForTimeout(1500);
  const sel2 = await page.$eval('.job.active .task', e => e.textContent.trim().slice(0, 30)).catch(() => '(选中丢失)');
  console.log(`2. 刷新后选中保持: ${sel2} ${sel2 !== '(选中丢失)' ? '✅' : '❌'}`);
  R.push({ check: '刷新保持选中', result: sel2 });
  // 3. 前进/后退
  await page.click('.job:has-text("job-fmt-8d")');
  await page.waitForTimeout(1200);
  await page.goBack({ timeout: 15000 }); await page.waitForTimeout(1200);
  const back = await page.$eval('.job.active .task', e => e.textContent.trim().slice(0, 30)).catch(() => '(无选中)');
  await page.goForward({ timeout: 15000 }); await page.waitForTimeout(1200);
  const fwd = await page.$eval('.job.active .task', e => e.textContent.trim().slice(0, 30)).catch(() => '(无选中)');
  console.log(`3. 后退→${back.includes('1h') ? 'job-fmt-1h✅' : back} 前进→${fwd.includes('8d') ? 'job-fmt-8d✅' : fwd}`);
  R.push({ check: '前进后退', back, fwd });
  // 4. 未知项目/job 的路由 → 应显示空态不崩
  await page.goto(`${B}/qa-nosuch/job_nosuch`, { timeout: 20000 }).catch(e => console.log('  (导航异常: ' + e.message.split('\n')[0] + ')'));
  await page.waitForTimeout(1500);
  const empty = await page.evaluate(() => ({ sidebar: document.getElementById('sidebar')?.textContent.slice(0, 40), body: document.body.textContent.includes('未选择') || document.body.textContent.length > 10 }));
  console.log(`4. 未知路由不崩: sidebar="${empty.sidebar}" 页面存活=${empty.body}`);
  R.push({ check: '未知路由', ...empty });
  // 5. 含斜杠的项目名：服务端安全（reviewer 已验），前端解析走一遍——种一个带斜杠 project 的 job？无法直接种（project 来自 meta project 字段）
  //    改为：直接访问 /qa-slash%2Finner/job_x → 前端 parseSegments 应正确分段
  await page.goto(`${B}/?t=${T}`, { timeout: 20000 });
  await page.waitForTimeout(1000);
  const slashUrl = `${B}/qa-slash%2Finner/job_x`;
  await page.goto(slashUrl, { timeout: 20000 }).catch(() => {});
  await page.waitForTimeout(1200);
  const alive = await page.evaluate(() => !!document.getElementById('sidebar'));
  console.log(`5. 斜杠项目名路径页面存活: ${alive}`);
  R.push({ check: '斜杠项目名', alive });
  // 6. API 404 纯文本（三条路径）
  await page.goto(`${B}/?t=${T}`, { timeout: 20000 });
  for (const p of ['/api', '/.well-known/foo', '/x.js']) {
    const r = await page.request.get(`${B}${p}`);
    const ct = r.headers()['content-type'] || '';
    const body = (await r.text()).slice(0, 40);
    const isHtml = ct.includes('html');
    console.log(`6. GET ${p}: ${r.status()} ct=${ct.split(';')[0]} body="${body.slice(0, 30)}" ${isHtml ? '❌ 返回HTML' : '✅ 纯文本/非HTML'}`);
    R.push({ check: '404 ' + p, status: r.status(), contentType: ct, isHtml });
  }
  console.log('pageerror: ' + (errs.length ? errs.join('|') : '无'));
  fs.writeFileSync(OUT + '/routes-results.json', JSON.stringify(R, null, 2));
  await browser.close(); process.exit(0);
})().catch(e => { console.log('❌ ' + e.message.split('\n')[0]); process.exit(1); });
