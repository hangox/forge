const { chromium } = require('playwright-core');
const os = require('os'); const path = require('path');
setTimeout(() => { console.log('❌ 160s 自杀'); process.exit(3); }, 160000);
(async () => {
  const exe = path.join(os.homedir(), 'Library/Caches/ms-playwright/chromium-1234/chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing');
  const browser = await chromium.launch({ executablePath: exe, headless: true });
  const page = await browser.newPage();
  await page.goto(`${process.env.B}/?t=${process.env.T}`, { timeout: 20000 });
  await page.waitForURL(u => !u.searchParams.get('t'), { timeout: 10000 });
  let jid = null;
  for (let i = 0; i < 50 && !jid; i++) {
    try {
      const r = await page.request.get(`${process.env.B}/api/jobs`);
      const js = (await r.json()).jobs || [];
      if (i % 8 === 0) console.log('[raw] 条目数=' + js.length + ' 首2条: ' + JSON.stringify(js.slice(0, 2).map(j => ({ id: j.jobId, pending: j.pending, status: j.status, cmd: (j.command || []).join(' ').slice(0, 30) }))));
      const f = js.find(j => (j.command || []).join(' ').includes('badge-final') && !['succeeded'].includes(j.status));
      if (f) jid = f.jobId || f.id;
    } catch (e) { if (i % 8 === 0) console.log('[poll err] ' + e.message.split('\n')[0]); }
    if (!jid) await page.waitForTimeout(800);
  }
  console.log('监控目标: ' + (jid || '(仍未抓到)'));
  // ⚠️ 旧格式 ?job= 链接在 9fa3c21+ 失效（applyRoute 清空 selected）——修复落地前此 URL 会得到 selected=null（见 docs/client/09 §5）
  await page.goto(`${process.env.B}/?t=${process.env.T}&job=${jid}`, { timeout: 20000 });
  await page.waitForTimeout(4000);
  console.log('── 洪峰期间徽标采样 ──');
  for (let i = 0; i < 8; i++) {
    const t = await Promise.race([
      page.$eval('#last-event', e => e.textContent.trim()),
      new Promise(res => setTimeout(() => res('(busy)'), 5000)),
    ]);
    console.log(`采样${i + 1}: ${t}`);
  }
  await browser.close(); process.exit(0);
})().catch(e => { console.log('❌ ' + e.message.split('\n')[0]); process.exit(1); });
