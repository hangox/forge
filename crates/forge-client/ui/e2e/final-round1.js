const { chromium } = require('playwright-core');
const os = require('os'); const path = require('path');
const fs = require('fs');
setTimeout(() => { console.log('❌ 超时'); process.exit(3); }, 200000);
const OUT = process.env.OUT; const B = process.env.B, T = process.env.T;
(async () => {
  const exe = path.join(os.homedir(), 'Library/Caches/ms-playwright/chromium-1234/chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing');
  const browser = await chromium.launch({ executablePath: exe, headless: false });
  const page = await browser.newPage({ viewport: { width: 1280, height: 800 } });
  const errs = []; page.on('pageerror', e => errs.push(e.message.split('\n')[0]));
  const R = [];
  await page.goto(`${B}/?t=${T}`, { timeout: 20000 });
  await page.waitForURL(u => !u.searchParams.get('t'), { timeout: 10000 });
  await page.waitForSelector('.job', { timeout: 15000 });

  // ── deselect 三件套复验：选 job → 开诊断（有数据）→ 点标题回全部项目 → 看诊断页残留
  await page.click('.job:has-text("ci-smoke-ok")');
  await page.waitForTimeout(1500);
  await page.click('.tabs button:has-text("诊断")');
  await page.waitForTimeout(3500);
  const before = await page.evaluate(() => ({ drow: document.querySelectorAll('#diag-spacer .drow').length, dhead: document.querySelectorAll('#diag-spacer .dhead').length, head: document.getElementById('diag-head')?.textContent.replace(/\s+/g,' ').slice(0,50), state: diagState }));
  console.log(`选中态诊断: drow=${before.drow} 对照=${before.dhead} state=${before.state}`);
  await page.click('header h1');   // 点标题回「全部项目」
  await page.waitForTimeout(1500);
  await page.click('.tabs button:has-text("诊断")');
  await page.waitForTimeout(2500);
  const after = await page.evaluate(() => ({ drow: document.querySelectorAll('#diag-spacer .drow').length, dhead: document.querySelectorAll('#diag-spacer .dhead').length, head: document.getElementById('diag-head')?.textContent.replace(/\s+/g,' ').slice(0,60), rawLen: diagRaw.length, state: diagState, selected }));
  const clean = after.drow === 0 && after.rawLen === 0 && (after.selected === null || after.selected === undefined);
  console.log(`回全部项目后诊断: drow=${after.drow} 对照=${after.dhead} rawLen=${after.rawLen} state=${after.state} selected=${after.selected}`);
  console.log(clean ? '✅ deselect 三件套生效：无上一构建残留' : '🔴 有残留——minor ③ 现象仍在');
  R.push({ check: 'deselect三件套', before, after, clean });
  await page.screenshot({ path: OUT + '/deselect-after.png' });

  // ── 诊断三路径（对照断言）
  async function diagCheck(label, select) {
    if (select) { await page.click(select); await page.waitForTimeout(1500); }
    await page.click('.tabs button:has-text("诊断")');
    let last = -1, stable = 0; const t0 = Date.now();
    while (Date.now() - t0 < 40000) {
      const n = await Promise.race([page.$$eval('#diag-spacer .drow', els => els.length).catch(() => 'SEL'), new Promise(res => setTimeout(() => res(-2), 8000))]);
      if (n === last && typeof n === 'number') { stable++; if (stable >= 2) break; } else if (n !== last) stable = 0;
      last = n; await page.waitForTimeout(1000);
    }
    const s = await page.evaluate(() => ({ dhead: document.querySelectorAll('#diag-spacer .dhead').length, drow: document.querySelectorAll('#diag-spacer .drow').length, state: diagState, rawLen: diagRaw.length, head: document.getElementById('diag-head')?.textContent.replace(/\s+/g,' ').slice(0,55) }));
    const ok = s.dhead === 1 && s.drow > 0;
    console.log(`【${label}】对照=${s.dhead} drow=${s.drow} rawLen=${s.rawLen} state=${s.state} 耗时=${((Date.now()-t0)/1000).toFixed(1)}s → ${ok ? '✅' : '🔴'}`);
    R.push({ check: '诊断 ' + label, ...s, ok, sec: +((Date.now()-t0)/1000).toFixed(1) });
    await page.screenshot({ path: `${OUT}/diag-${label}.png` });
  }
  await diagCheck('点击小job', '.job:has-text("job_qafake1")');
  await diagCheck('点击大job', '.job:has-text("overflow-test-line-aaaaaaaaaa")');
  await page.goto(`${B}/?t=${T}&job=job_MI1vNUWaaYp2`, { timeout: 20000 });   // 旧格式（已修复，金丝雀已绿）
  await page.waitForTimeout(1500);
  await diagCheck('旧格式深链大job', null);

  console.log('pageerror: ' + (errs.length ? errs.join('|') : '无'));
  R.push({ pageerror: errs });
  fs.writeFileSync(path.join(OUT, 'final-round1.json'), JSON.stringify(R, null, 2));
  await browser.close(); process.exit(0);
})().catch(e => { console.log('❌ ' + e.message.split('\n')[0]); process.exit(1); });
