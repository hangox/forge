const { chromium } = require('playwright-core');
const os = require('os'); const path = require('path');
setTimeout(() => { console.log('❌ 超时'); process.exit(3); }, 90000);
(async () => {
  const exe = path.join(os.homedir(), 'Library/Caches/ms-playwright/chromium-1234/chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing');
  const browser = await chromium.launch({ executablePath: exe, headless: false });
  const page = await browser.newPage({ viewport: { width: 1280, height: 800 } });
  const errs = []; page.on('pageerror', e => errs.push(e.message.split('\n')[0]));
  await page.goto(`${process.env.B}/?t=${process.env.T}`, { timeout: 20000 });
  await page.waitForURL(u => !u.searchParams.get('t'), { timeout: 10000 });
  await page.waitForSelector('.job', { timeout: 15000 });
  await page.screenshot({ path: '/tmp/forge-qa-local-ui/evidence-perf/demo-0b2a815.png' });
  // 新按钮在真实数据下的表现：hover 命令 vs meta
  const btns = await page.$$eval('.op-mini[data-gb]', els => els.map(e => ({ cwd: e.dataset.cwd?.slice(0, 40), title: (e.getAttribute('title') || '').slice(0, 80) })));
  console.log('↻ 按钮数: ' + btns.length);
  btns.forEach(b => console.log('  cwd=' + b.cwd + ' | title=' + b.title));
  // 抽一个分组：title 里的命令与该组最新带 command 的 meta 对账
  const m = await page.evaluate(async () => {
    const r = await fetch('/api/jobs'); const js = (await r.json()).jobs;
    const g = {};
    for (const j of js) {
      if (!j.command || !j.command.length) continue;
      const k = (j.cwd || '');
      if (!g[k] || (j.startedAt || 0) > (g[k].startedAt || 0)) g[k] = j;
    }
    return Object.entries(g).map(([k, j]) => ({ cwd: k.slice(0, 40), cmd: j.command.join(' ').slice(0, 80), job: j.jobId }));
  });
  console.log('服务端对账（各组最新带 command）: ' + JSON.stringify(m, null, 1));
  console.log('pageerror: ' + (errs.length ? errs.join('|') : '无'));
  await browser.close(); process.exit(0);
})().catch(e => { console.log('❌ ' + e.message.split('\n')[0]); process.exit(1); });
