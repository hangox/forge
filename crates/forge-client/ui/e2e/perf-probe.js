// 性能探针：longtask 观测 + 点击响应 + 每操作前后截图
// 用法: B=... T=... OUT=/tmp/.../evidence-perf/<label> [ONLY_BASELINE=1] node perf-probe.js
const { chromium } = require('playwright-core');
const os = require('os'); const path = require('path');
const fs = require('fs');
setTimeout(() => { console.log('❌ 240s 自杀'); process.exit(3); }, 240000);
const B = process.env.B, T = process.env.T, OUT = process.env.OUT;
(async () => {
  const exe = path.join(os.homedir(), 'Library/Caches/ms-playwright/chromium-1234/chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing');
  const browser = await chromium.launch({ executablePath: exe, headless: true });
  const ctx = await browser.newContext({ viewport: { width: 1280, height: 800 } });
  // 注入 longtask 观测器（页面加载前生效）
  await ctx.addInitScript(() => {
    window.__perf = { longtasks: [], clicks: [] };
    try {
      new PerformanceObserver((l) => {
        for (const e of l.getEntries()) window.__perf.longtasks.push({ start: Math.round(e.startTime), dur: Math.round(e.duration) });
      }).observe({ entryTypes: ['longtask'] });
    } catch (e) {}
  });
  const page = await ctx.newPage();
  const results = [];
  const shot = (name) => page.screenshot({ path: path.join(OUT, name + '.png'), timeout: 8000 })
    .then(() => console.log('  📸 ' + name)).catch(e => console.log('  📸❌ ' + name + ' 截图失败(页面无响应?): ' + e.message.split('\n')[0]));

  // 交互性探针：连续 evaluate 'Date.now()'，返回间隔>300ms 记为主线程阻塞
  async function responsiveness(label, seconds) {
    const t0 = Date.now(); let last = await page.evaluate('Date.now()'); let maxGap = 0, gaps = [];
    while (Date.now() - t0 < seconds * 1000) {
      const now = await Promise.race([
        page.evaluate('Date.now()'),
        new Promise(res => setTimeout(() => res(-1), 15000)),
      ]);
      if (now === -1) { gaps.push(15000); maxGap = 15000; break; }
      const gap = now - last; if (gap > 300) gaps.push(gap);
      if (gap > maxGap) maxGap = gap; last = now;
      await page.waitForTimeout(150);
    }
    console.log(`  [响应性:${label}] 采样${Math.round((Date.now()-t0)/1000)}s 最大主线程阻塞=${maxGap}ms 阻塞片段=${JSON.stringify(gaps.slice(0,6))}`);
    return { label, maxGap, gaps: gaps.slice(0, 10) };
  }
  const perf = async (label) => (await page.evaluate(() => JSON.stringify(window.__perf.longtasks)));

  // 操作 1：首次加载
  let t0 = Date.now();
  // ⚠️ 旧格式 ?job= 链接在 9fa3c21+ 失效（applyRoute 清空 selected）——修复落地前此 URL 会得到 selected=null（见 docs/client/09 §5）
  await page.goto(`${B}/?t=${T}&job=` , { timeout: 30000 });
  await page.waitForURL(u => !u.searchParams.get('t'), { timeout: 15000 });
  await page.waitForSelector('.job', { timeout: 30000 }).catch(() => console.log('  ⚠ 30s 未见 job 列表'));
  const loadMs = Date.now() - t0;
  console.log(`【操作1 首次加载】${loadMs}ms`);
  await shot('op1-load-after');
  results.push({ op: '首次加载', wallMs: loadMs, ...(await responsiveness('加载后', 3)) });

  // 操作 2：选中普通 job（ci-smoke）
  await shot('op2-select-normal-before');
  t0 = Date.now();
  await page.click('.job:has-text("ci-smoke-ok")');
  await page.waitForSelector('.timeline li', { timeout: 30000 }).catch(() => {});
  console.log(`【操作2 选中普通 job】时间线出现 ${Date.now()-t0}ms`);
  await page.waitForTimeout(800);
  await shot('op2-select-normal-after');
  results.push({ op: '选中普通job', wallMs: Date.now()-t0, ...(await responsiveness('普通job后', 2)) });

  // 操作 3：切日志/产物 tab（普通 job）
  for (const tab of ['日志', '产物']) {
    t0 = Date.now();
    await page.click(`.tabs button:has-text("${tab}")`);
    await page.waitForTimeout(600);
    console.log(`【操作3 切${tab}tab(普通)】${Date.now()-t0}ms`);
    await shot('op3-tab-' + tab + '-after');
    results.push({ op: '切' + tab + '(普通job)', wallMs: Date.now()-t0 });
  }

  // 操作 4：选中最大 job（78k 事件 / 9.1MB 日志）——用户撞上的场景
  await shot('op4-select-big-before');
  t0 = Date.now();
  await page.click('.job:has-text("overflow-test-line-aaaaaaaaaa | head -n 3000000; mkdir")').catch(async e => {
    console.log('  (精确选择器失败，改用文本匹配)');
    await page.click('.job:has-text("overflow-test-line-aaaaaaaaaa")').catch(e2 => console.log('  ❌ 点击失败: ' + e2.message.split('\n')[0]));
  });
  // 点击后立即测「点侧栏另一条多久有反应」——用户视角的卡死判据
  const clickStart = Date.now();
  await page.click('.job:has-text("ci-smoke-ok")', { timeout: 0, force: true }).then(() => {
    console.log(`  [点击响应] 卡住期间点侧栏另一条: ${(Date.now()-clickStart)}ms 后被处理`);
    results.push({ op: '卡住期间点击侧栏', wallMs: Date.now()-clickStart });
  }).catch(e => console.log('  [点击响应] 点击未被处理: ' + e.message.split('\n')[0]));
  const bigWait = Date.now() - t0;
  console.log(`【操作4 选中最大 job】含卡住的整段耗时 ${bigWait}ms`);
  await shot('op4-select-big-after');
  results.push({ op: '选中最大job', wallMs: bigWait, ...(await responsiveness('最大job后', 5)) });

  // 操作 5：切诊断页（大 job，78k 行渲染）
  t0 = Date.now();
  await page.click('.tabs button:has-text("诊断")');
  await page.waitForTimeout(3000);
  console.log(`【操作5 切诊断tab(大job)】click 返回 ${Date.now()-t0}ms（渲染可能仍在后台）`);
  await shot('op5-diag-big-after');
  results.push({ op: '切诊断(大job)', wallMs: Date.now()-t0, ...(await responsiveness('诊断渲染期', 8)) });

  // 汇总 longtask
  const lt = JSON.parse(await perf());
  const big = lt.filter(e => e.dur > 200);
  console.log(`\n══ longtask 汇总：共 ${lt.length} 个 >50ms 任务，其中 >200ms 的 ${big.length} 个 ══`);
  big.slice(0, 12).forEach(e => console.log(`  longtask: ${e.dur}ms @页面加载后${e.start}ms`));
  if (!big.length) console.log('  （无 >200ms 任务）');
  fs.writeFileSync(path.join(OUT, 'perf-results.json'), JSON.stringify({ results, longtasks: lt }, null, 2));
  await browser.close(); process.exit(0);
})().catch(e => { console.log('❌ ' + e.message.split('\n')[0]); process.exit(1); });
