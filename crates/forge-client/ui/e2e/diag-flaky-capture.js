// 间歇空表抓捕探针 v2（leader 规格）：selectJob 后【立刻】50ms 高频采样 40 帧，
// 判据：任何一帧 st=ready && raw>0 && rows=0 ⇒ 命中（亚帧级窗口，最终状态多半正常）。
// 另记 top/h 的交叉：top 仍是旧巨大值而 h 已是新小值 = clamp 未发生的窗口。
// 用法: B= T= FROM=<A的jobId> TO=<B的jobId> OUT=<目录> node diag-flaky-capture.js
const { chromium } = require('playwright-core');
const os = require('os'); const path = require('path');
const fs = require('fs');
setTimeout(() => { console.log('❌ 超时'); process.exit(3); }, 120000);
const B = process.env.B, T = process.env.T, OUT = process.env.OUT || '/tmp/forge-qa-local-ui/evidence-perf';
const FROM = process.env.FROM, TO = process.env.TO;
(async () => {
  const exe = path.join(os.homedir(), 'Library/Caches/ms-playwright/chromium-1234/chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing');
  const browser = await chromium.launch({ executablePath: exe, headless: false });
  const page = await browser.newPage();
  await page.goto(`${B}/?t=${T}`, { timeout: 20000 });
  await page.waitForURL(u => !u.searchParams.get('t'), { timeout: 10000 });
  await page.waitForSelector('.job', { timeout: 15000 });
  if (!FROM || !TO) { console.log('⚠ 未给 FROM/TO——仅校准模式（对当前选中 job 采样一次）'); }
  // 预热：选中 FROM（若有），开诊断页
  if (FROM) { await page.click(`.job:has-text("${FROM}")`, { timeout: 8000 }).catch(e => console.log('  (点击 FROM 失败，继续: ' + e.message.split('\n')[0].slice(0, 50) + ')')); await page.waitForTimeout(2500); }
  await page.click('.tabs button:has-text("诊断")');
  await page.waitForTimeout(1000);
  const targetId = TO || await page.evaluate(() => selected);
  console.log(`抓捕: ${FROM || '(当前)'} → ${targetId}`);
  // 🔴 切换后立刻高频采样——不要 waitForTimeout
  const trace = await page.evaluate(async (tid) => {
    selectJob(tid, true);
    const trace = [];
    for (let i = 0; i < 40; i++) {
      trace.push({
        t: Math.round(performance.now()),
        st: diagState, raw: diagRaw.length,
        rows: document.querySelectorAll('#diag-spacer .drow').length,
        top: Math.round(document.getElementById('diag-scroll')?.scrollTop ?? -1),
        h: document.getElementById('diag-spacer')?.style.height,
      });
      await new Promise(r => setTimeout(r, 50));
    }
    return trace;
  }, targetId);
  const hit = trace.filter(f => f.st === 'ready' && f.raw > 0 && f.rows === 0);
  const clampWindow = [];
  for (let i = 1; i < trace.length; i++) {
    const p = trace[i - 1], c = trace[i];
    if (parseInt(p.top) > 100000 && parseInt(c.h) < parseInt(p.h || '0') && !isNaN(parseInt(c.h))) clampWindow.push({ at: c.t, topWas: p.top, hNow: c.h });
  }
  console.log(`采样 40 帧（${((trace[trace.length-1].t - trace[0].t)/1000).toFixed(1)}s）`);
  console.log(`命中帧（ready && raw>0 && rows=0）: ${hit.length} ${hit.length ? '🔴 ' + JSON.stringify(hit) : '（未复现）'}`);
  console.log(`clamp 窗口帧: ${JSON.stringify(clampWindow.slice(0, 3))}`);
  console.log(`末帧: ${JSON.stringify(trace[trace.length - 1])}`);
  fs.writeFileSync(path.join(OUT, `flaky-trace-${Date.now()}.json`), JSON.stringify({ from: FROM, to: targetId, hit: hit.length, trace }, null, 2));
  console.log('轨迹已存 ' + OUT);
  await browser.close(); process.exit(0);
})().catch(e => { console.log('❌ ' + e.message.split('\n')[0]); process.exit(1); });
