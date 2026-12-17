const { chromium } = require('playwright-core');
const os = require('os'); const path = require('path');
setTimeout(() => { console.log('❌ 140s 自杀'); process.exit(3); }, 140000);
(async () => {
  const exe = path.join(os.homedir(), 'Library/Caches/ms-playwright/chromium-1234/chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing');
  const browser = await chromium.launch({ executablePath: exe, headless: true });
  const page = await browser.newPage();
  // 外部正在跑洪峰构建：轮询 /api/jobs 直到 flood job 出现（running 状态时抓）
  let jid = null;
  for (let i = 0; i < 30 && !jid; i++) {
    try {
      const r = await page.request.get(`${process.env.B}/api/jobs`);
      const js = (await r.json()).jobs || [];
      const f = js.find(j => (j.command || []).join(' ').includes('flood') && !['succeeded','failed'].includes(j.status));
      if (f) jid = f.jobId || f.id;
    } catch (e) {}
    if (!jid) await page.waitForTimeout(1000);
  }
  console.log('抓到运行中的 flood job: ' + jid);
  if (!jid) { console.log('❌ 没抓到运行中的 flood job'); process.exit(1); }
  // ⚠️ 旧格式 ?job= 链接在 9fa3c21+ 失效（applyRoute 清空 selected）——修复落地前此 URL 会得到 selected=null（见 docs/client/09 §5）
  await page.goto(`${process.env.B}/?t=${process.env.T}&job=${jid}`, { timeout: 20000 });
  await page.waitForURL(u => !u.searchParams.get('t'), { timeout: 10000 });
  await page.waitForTimeout(2000);
  console.log('── 洪峰进行中，每 4 秒采样徽标（期望：秒数小且不断变小/跳动=新鲜；单调增长到很大=回归误判）──');
  for (let i = 0; i < 9; i++) {
    const t = await Promise.race([
      page.$eval('#last-event', e => e.textContent.trim()),
      new Promise(res => setTimeout(() => res('(eval>4s 无响应)'), 4000)),
    ]);
    console.log(`采样${i + 1}: ${t}`);
    await page.waitForTimeout(1000);
  }
  await browser.close(); process.exit(0);
})().catch(e => { console.log('❌ ' + e.message.split('\n')[0]); process.exit(1); });
