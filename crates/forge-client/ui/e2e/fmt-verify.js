const { chromium } = require('playwright-core');
const os = require('os'); const path = require('path');
const fs = require('fs');
setTimeout(() => { console.log('❌ 超时'); process.exit(3); }, 180000);
const OUT = process.env.OUT;
(async () => {
  const exe = path.join(os.homedir(), 'Library/Caches/ms-playwright/chromium-1234/chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing');
  const browser = await chromium.launch({ executablePath: exe, headless: false });
  const page = await browser.newPage({ viewport: { width: 1280, height: 800 } });
  await page.goto(`${process.env.B}/?t=${process.env.T}`, { timeout: 20000 });
  await page.waitForURL(u => !u.searchParams.get('t'), { timeout: 10000 });
  await page.waitForSelector('.job', { timeout: 15000 });
  await page.screenshot({ path: OUT + '/fmt-after-sidebar.png' });
  const out = [];
  for (const j of ['job-fmt-59s','job-fmt-59999','job-fmt-60s','job-fmt-59min','job-fmt-1h','job-fmt-25h','job-fmt-8d']) {
    await page.click(`.job:has-text("${j}")`);
    await page.waitForTimeout(1500);
    const b1 = await page.$eval('#last-event', e => e.textContent.trim());
    await page.waitForTimeout(3000);
    const b2 = await page.$eval('#last-event', e => e.textContent.trim());
    const tl = await page.$$eval('.timeline li', els => els.map(e => e.textContent.replace(/\s+/g, ' ').trim()));
    const arts = await page.evaluate(() => { document.querySelector('.tabs button[data-tab="artifacts"]').click(); return document.querySelector('#pane-artifacts').textContent.replace(/\s+/g, ' ').slice(0, 120); });
    const rec = { job: j, badge1: b1, badge2: b2, sync: (tl.find(t => t.includes('同步')) || '').slice(0, 90), done: (tl.find(t => t.includes('完成')) || '').slice(0, 60), artifacts: arts };
    out.push(rec);
    await page.screenshot({ path: `${OUT}/${j}.png` });
    console.log(`${j}\n  徽标@t0: ${b1} | @t0+3s: ${b2}\n  同步: ${rec.sync}\n  完成: ${rec.done}\n  产物: ${arts.slice(0, 90)}`);
  }
  fs.writeFileSync(OUT + '/fmt-after-results.json', JSON.stringify(out, null, 2));
  await browser.close(); process.exit(0);
})().catch(e => { console.log('❌ ' + e.message.split('\n')[0]); process.exit(1); });
