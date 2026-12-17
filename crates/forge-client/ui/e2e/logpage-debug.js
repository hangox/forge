const { chromium } = require('playwright-core');
const os = require('os'); const path = require('path');
setTimeout(() => { console.log('❌ 超时'); process.exit(3); }, 80000);
(async () => {
  const exe = path.join(os.homedir(), 'Library/Caches/ms-playwright/chromium-1234/chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing');
  const browser = await chromium.launch({ executablePath: exe, headless: false });
  const page = await browser.newPage();
  await page.goto(`${process.env.B}/?t=${process.env.T}`, { timeout: 20000 });
  await page.waitForURL(u => !u.searchParams.get('t'), { timeout: 10000 });
  await page.waitForSelector('.job', { timeout: 15000 });
  // 复现 run-e2e 的点击：第一个含 ci-smoke-ok 的条目
  await page.click('.job:has-text("ci-smoke-ok")');
  await page.waitForTimeout(2000);
  const picked = await page.evaluate(() => ({ selected, url: location.pathname, cmd: document.querySelector('.subhead .cmd')?.textContent.slice(0, 60) }));
  console.log('实际选中: ' + JSON.stringify(picked));
  // detail 的 buildLogBytes
  const detail = await page.evaluate(async () => { const r = await fetch(`/api/jobs/${encodeURIComponent(selected)}`); return await r.json(); });
  console.log('buildLogBytes=' + detail.buildLogBytes + ' eventsCount=' + detail.eventsCount);
  await page.click('.tabs button:has-text("日志")');
  await page.waitForTimeout(4000);
  const log = await page.evaluate(() => ({ len: document.getElementById('log-box').textContent.length, head: document.getElementById('log-box').textContent.slice(0, 60), hidden: document.getElementById('pane-log').classList.contains('hidden') }));
  console.log('日志页: ' + JSON.stringify(log));
  // 对照：真正的小 ci-smoke job（用更精确文本）
  await page.click('.job:has-text("mkdir -p build && echo ci-smoke-ok > build/out.txt"):not(:has-text("yes"))');
  await page.waitForTimeout(2500);
  const d2 = await page.evaluate(async () => { const r = await fetch(`/api/jobs/${encodeURIComponent(selected)}`); return await r.json(); });
  console.log('第二个 job buildLogBytes=' + d2.buildLogBytes);
  await page.click('.tabs button:has-text("日志")');
  await page.waitForTimeout(4000);
  const log2 = await page.evaluate(() => ({ len: document.getElementById('log-box').textContent.length, head: document.getElementById('log-box').textContent.slice(0, 60) }));
  console.log('日志页2: ' + JSON.stringify(log2));
  await browser.close(); process.exit(0);
})().catch(e => { console.log('❌ ' + e.message.split('\n')[0]); process.exit(1); });
