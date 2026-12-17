// 诊断页验证 v2 —— 虚拟滚动结构（#diag-spacer .drow）+ 对照断言（.dhead 恒 1）
// 判读规则：目标(.drow)=0 且 对照(.dhead)=1 ⇒ 真的没渲染；目标=0 且 对照=0 ⇒ 选择器坏，数字无效
const { chromium } = require('playwright-core');
const os = require('os'); const path = require('path');
const fs = require('fs');
setTimeout(() => { console.log('❌ 超时'); process.exit(3); }, 200000);
const OUT = process.env.OUT; const B = process.env.B, T = process.env.T;
(async () => {
  const exe = path.join(os.homedir(), 'Library/Caches/ms-playwright/chromium-1234/chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing');
  const browser = await chromium.launch({ executablePath: exe, headless: false });
  const page = await browser.newPage({ viewport: { width: 1280, height: 800 } });
  const R = [];
  async function diagCheck(label) {
    await page.click('.tabs button:has-text("诊断")');
    // 等待稳定：.dhead 存在且 .drow 数稳定
    let last = -1, stable = 0; const t0 = Date.now();
    while (Date.now() - t0 < 40000) {
      const n = await Promise.race([
        page.$$eval('#diag-spacer .drow', els => els.length).catch(() => 'SEL_ERR'),
        new Promise(res => setTimeout(() => res(-2), 8000)),
      ]);
      if (n === last && typeof n === 'number' && n >= 0) { stable++; if (stable >= 2) break; } else if (n !== last) stable = 0;
      last = n; await page.waitForTimeout(1000);
    }
    const s = await page.evaluate(() => ({
      dhead: document.querySelectorAll('.dhead').length,
      drow: document.querySelectorAll('#diag-spacer .drow').length,
      diagState: window.diagState, diagRawLen: (window.diagRaw || []).length,
      diagHead: document.getElementById('diag-head')?.textContent.replace(/\s+/g, ' ').trim().slice(0, 80) || '(无 diag-head)',
      spacerH: document.getElementById('diag-spacer')?.style.height,
    }));
    const selectorValid = s.dhead >= 1;   // 对照断言
    const verdict = !selectorValid ? '⚠ 选择器无效（对照也是 0），数字不作数'
      : s.drow > 0 ? `✅ 渲染正常（可视区 ${s.drow} 行 / 全量 ${s.diagRawLen} / ${s.diagState}）`
      : '🔴 对照=1 而目标=0——真的没渲染';
    console.log(`【${label}】对照.dhead=${s.dhead} .drow=${s.drow} diagRaw=${s.diagRawLen} diagState=${s.diagState}`);
    console.log(`  diag-head: ${s.diagHead}`);
    console.log(`  spacer高度: ${s.spacerH}`);
    console.log(`  → ${verdict}`);
    R.push({ label, ...s, selectorValid, verdict });
    await page.screenshot({ path: path.join(OUT, `diag2-${label}.png`) });
  }
  // 路径 1：深链直达大 job
  // ⚠️ 旧格式 ?job= 链接在 9fa3c21+ 失效（applyRoute 清空 selected）——修复落地前此 URL 会得到 selected=null（见 docs/client/09 §5）
  await page.goto(`${B}/?t=${T}&job=job_MI1vNUWaaYp2`, { timeout: 20000 });
  await page.waitForTimeout(2000);
  await diagCheck('深链大job');
  // 路径 2：点击路径小 job（先回全部再点小 job）
  await page.goto(`${B}/?t=${T}`, { timeout: 20000 });
  await page.waitForTimeout(1200);
  await page.click('.job:has-text("job_qafake1")');
  await page.waitForTimeout(1200);
  await diagCheck('点击小job');
  // 路径 3：点击路径大 job（小 → 大，即用户自然序列）
  await page.click('.job:has-text("overflow-test-line-aaaaaaaaaa")');
  await page.waitForTimeout(1500);
  await diagCheck('点击大job');
  // 路径 4：大 job 诊断页滚动（虚拟滚动的滚动跟随）
  await page.evaluate(() => { const sp = document.getElementById('diag-spacer'); const w = sp.closest('.pane') || sp.parentElement; if (w) w.scrollTop = 200000; });
  await page.waitForTimeout(1200);
  const scrolled = await page.evaluate(() => ({ drow: document.querySelectorAll('#diag-spacer .drow').length, firstRow: document.querySelector('#diag-spacer .drow')?.textContent.replace(/\s+/g,' ').slice(0, 60) }));
  console.log(`【滚动后】.drow=${scrolled.drow} 首行内容: ${scrolled.firstRow}`);
  R.push({ label: '滚动后', ...scrolled });
  fs.writeFileSync(path.join(OUT, 'diag2-results.json'), JSON.stringify(R, null, 2));
  await browser.close(); process.exit(0);
})().catch(e => { console.log('❌ ' + e.message.split('\n')[0]); process.exit(1); });
