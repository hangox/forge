const { chromium } = require('playwright-core');
const os = require('os'); const path = require('path');
(async () => {
  const exe = path.join(os.homedir(), 'Library/Caches/ms-playwright/chromium-1234/chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing');
  const browser = await chromium.launch({ executablePath: exe, headless: false });
  const page = await browser.newPage();
  await page.goto(`${process.env.B}/?t=${process.env.T}`, { timeout: 20000 });
  await page.waitForURL(u => !u.searchParams.get('t'), { timeout: 10000 });
  await page.waitForSelector('.op-mini[data-gb]', { timeout: 15000 });
  const r = await page.evaluate(() => {
    const all = [...document.querySelectorAll('.op-mini')];
    return {
      total: all.length,
      tags: all.map(e => e.tagName + (e.hasAttribute('data-gb') ? '[gb]' : '')),
      gbBtn: (() => { const b = document.querySelector('.op-mini[data-gb]'); return b ? { tag: b.tagName, type: b.getAttribute('type'), disabled: b.disabled } : null; })(),
    };
  });
  console.log(JSON.stringify(r, null, 1));
  await browser.close(); process.exit(0);
})().catch(e => { console.log('❌ ' + e.message.split('\n')[0]); process.exit(1); });
