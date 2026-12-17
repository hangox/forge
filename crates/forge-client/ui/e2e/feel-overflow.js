const { chromium } = require('playwright-core');
const os = require('os'); const path = require('path');
setTimeout(() => { console.log('❌ 90s 自杀'); process.exit(3); }, 90000);
(async () => {
  const exe = path.join(os.homedir(), 'Library/Caches/ms-playwright/chromium-1234/chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing');
  const browser = await chromium.launch({ executablePath: exe, headless: true });
  const page = await browser.newPage();
  page.on('crash', () => { console.log('🔴 渲染进程崩溃'); process.exit(2); });
  // ⚠️ 旧格式 ?job= 链接在 9fa3c21+ 失效（applyRoute 清空 selected）——修复落地前此 URL 会得到 selected=null（见 docs/client/09 §5）
  await page.goto(`${process.env.B}/?t=${process.env.T}&job=job_MI1vNUWaaYp2`, { timeout: 20000 });
  await page.waitForURL(u => !u.searchParams.get('t'), { timeout: 10000 });
  // 等日志区真正填充（轮询 #log-box 长度 >100）
  const t0 = Date.now(); let len = -1, filledAt = null;
  while (Date.now() - t0 < 60000) {
    try {
      len = await Promise.race([page.$eval('#log-box', e => e.textContent.length), new Promise((_,rej)=>setTimeout(()=>rej(new Error('busy')),5000))]);
      if (len > 100) { filledAt = (Date.now()-t0)/1000; break; }
    } catch (e) {}
    await page.waitForTimeout(500);
  }
  console.log(`日志区填充: ${filledAt ? filledAt.toFixed(1)+'s' : '60s 未填充'} 长度=${len}`);
  // 交互延迟：连测 5 次 eval 往返
  const lat = [];
  for (let i = 0; i < 5; i++) {
    const s = Date.now();
    await page.evaluate('1+1').catch(() => null);
    lat.push(Date.now() - s);
  }
  console.log('交互往返延迟(ms): ' + lat.join(', '));
  console.log('日志区最终长度 = ' + await page.$eval('#log-box', e => e.textContent.length).catch(() => '?'));
  await page.screenshot({ path: '/tmp/forge-qa-local-ui/evidence-final/PW-06-overflow-198a79d.png' });
  await browser.close(); process.exit(0);
})().catch(e => { console.log('❌ ' + e.message.split('\n')[0]); process.exit(1); });
