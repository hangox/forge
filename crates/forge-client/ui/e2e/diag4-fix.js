const { chromium } = require('playwright-core');
const os = require('os'); const path = require('path');
const fs = require('fs');
setTimeout(() => { console.log('❌ 超时'); process.exit(3); }, 90000);
const OUT = process.env.OUT; const B = process.env.B, T = process.env.T;
(async () => {
  const exe = path.join(os.homedir(), 'Library/Caches/ms-playwright/chromium-1234/chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing');
  const browser = await chromium.launch({ executablePath: exe, headless: false });
  const page = await browser.newPage();
  const texts = [];
  page.on('dialog', async d => { texts.push(d.message().replace(/\n/g, ' | ').slice(0, 90)); try { await d.accept(); } catch (e) {} });
  await page.goto(`${B}/?t=${T}`, { timeout: 15000 });
  await page.waitForSelector('.op-mini[data-gb]', { timeout: 15000 });
  // 杀 daemon
  const { execSync } = require('child_process');
  const pid = execSync("lsof -nP -iTCP:7999 -sTCP:LISTEN -t").toString().trim();
  execSync(`kill ${pid}`);
  await page.waitForTimeout(600);
  await page.locator('.op-mini[data-gb]').first().click({ timeout: 8000 }).catch(() => {});
  await page.waitForTimeout(3000);
  console.log('弹窗序列: ' + JSON.stringify(texts, null, 1));
  const errText = texts.length >= 2 ? texts[texts.length - 1] : null;
  console.log(errText && errText.includes('不可达') ? '✅ ④a 错误文案与 confirm 分离且含「不可达」' : '🔴 ④a 文案判定：' + (errText || '未捕获到错误弹窗'));
  fs.writeFileSync(OUT + '/unreachable.json', JSON.stringify({ texts }, null, 2));
  await browser.close(); process.exit(0);
})().catch(e => { console.log('❌ ' + e.message.split('\n')[0]); process.exit(1); });
