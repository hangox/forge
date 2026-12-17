const { chromium } = require('playwright-core');
const os = require('os'); const path = require('path');
const fs = require('fs');
setTimeout(() => { console.log('❌ 超时'); process.exit(3); }, 120000);
const OUT = process.env.OUT;
(async () => {
  const exe = path.join(os.homedir(), 'Library/Caches/ms-playwright/chromium-1234/chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing');
  const browser = await chromium.launch({ executablePath: exe, headless: false });
  const page = await browser.newPage({ viewport: { width: 1280, height: 800 } });
  await page.goto(`${process.env.B}/?t=${process.env.T}`, { timeout: 20000 });
  await page.waitForURL(u => !u.searchParams.get('t'), { timeout: 10000 });
  await page.waitForSelector('.job', { timeout: 15000 });
  await page.screenshot({ path: OUT + '/fmt-sidebar-all.png' });
  const out = [];
  for (const j of ['job-fmt-59s','job-fmt-60s','job-fmt-59min','job-fmt-1h','job-fmt-23h','job-fmt-25h']) {
    await page.click(`.job:has-text("${j}")`);
    await page.waitForTimeout(1200);
    const badge = await page.$eval('#last-event', e => e.textContent.trim());
    const timeline = await page.$$eval('.timeline li', els => els.map(e => e.textContent.replace(/\s+/g, ' ').trim()));
    const arts = await page.evaluate(() => { document.querySelector('.tabs button[data-tab="artifacts"]').click(); return document.querySelector('#pane-artifacts').textContent.replace(/\s+/g, ' ').slice(0, 150); });
    out.push({ job: j, badge, sync: timeline.find(t => t.includes('同步')), done: timeline.find(t => t.includes('完成')), artifacts: arts });
    await page.screenshot({ path: `${OUT}/${j}.png` });
    console.log(`${j}\n  徽标: ${badge}\n  同步行: ${(timeline.find(t => t.includes('同步')) || '').slice(0, 80)}\n  完成行: ${(timeline.find(t => t.includes('完成')) || '').slice(0, 80)}\n  产物: ${arts.slice(0, 100)}`);
  }
  fs.writeFileSync(OUT + '/fmt-results.json', JSON.stringify(out, null, 2));
  await browser.close(); process.exit(0);
})().catch(e => { console.log('❌ ' + e.message.split('\n')[0]); process.exit(1); });
