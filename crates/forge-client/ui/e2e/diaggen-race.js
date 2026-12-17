// diagGen 竞态探针（reviewer 提供形态）：A 诊断流进行中切到 B，B 的 diagRaw 里不得出现 A 的 invocationId
const { chromium } = require('playwright-core');
const os = require('os'); const path = require('path');
const fs = require('fs');
setTimeout(() => { console.log('❌ 超时'); process.exit(3); }, 240000);
const B = process.env.B, T = process.env.T, OUT = process.env.OUT;
const A_ID = 'sess_1788285617760_72024';   // 大 job 的 invocationId（9.1MB 诊断流，慢=竞态窗口大）
(async () => {
  const exe = path.join(os.homedir(), 'Library/Caches/ms-playwright/chromium-1234/chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing');
  const browser = await chromium.launch({ executablePath: exe, headless: false });
  const page = await browser.newPage();
  await page.goto(`${B}/?t=${T}`, { timeout: 20000 });
  await page.waitForURL(u => !u.searchParams.get('t'), { timeout: 10000 });
  await page.waitForSelector('.job', { timeout: 15000 });
  const results = [];
  const clickRetry = async (sel, tag) => {
    for (let k = 1; k <= 2; k++) {
      try { await page.click(sel, { timeout: 12000 }); console.log(`  [${tag}] ok`); return; }
      catch (e) { console.log(`  [${tag}] 第${k}次失败: ${e.message.split('\n')[0].slice(0, 60)}`); if (k === 2) throw e; }
    }
  };
  for (let i = 1; i <= 6; i++) {
    console.log(`── 第 ${i} 轮 ──`);
    // 1. 选 A（大 job）
    await clickRetry('.job:has-text("overflow-test-line-aaaaaaaaaa")', '选A');
    await page.waitForTimeout(300);
    // 2. 开诊断页（raw fetch 9.1MB 开始）
    await clickRetry('.tabs button:has-text("诊断")', '开诊断');
    await page.waitForTimeout(1200);   // 停在 A 的流中间
    // 3. 立刻切到 B（小 job）
    await clickRetry('.job:has-text("job_qafake1")', '切B');
    await page.waitForTimeout(6000);   // 等 B 的诊断渲染 + A 的迟到回调如果有的话
    // 4. 检查 B 的 diagRaw 与 DOM
    const r = await page.evaluate((AID) => {
      const raw = diagRaw;
      const contaminated = raw.filter(l => l.includes(AID));
      const domHit = document.querySelector('#pane-diag')?.innerHTML.includes(AID);
      const dstate = diagState, dgen = diagGen;
      const rows = document.querySelectorAll('table.raw tbody tr').length;
      const bCount = raw.filter(l => l.includes('"s0"')).length;
      return { rawLen: raw.length, contaminated: contaminated.length, sample: contaminated[0]?.slice(0, 80) || null, domHit: !!domHit, rows, bCount, dstate, dgen };
    }, A_ID);
    const hit = r.contaminated > 0 || r.domHit;
    results.push({ iter: i, ...r, hit });
    console.log(`第${i}轮: diagRaw=${r.rawLen}行 B(s0)行=${r.bCount} A的invocationId混入=${r.contaminated} DOM混入=${r.domHit} ${hit ? '🔴 命中' : '未复现'}`);
  }
  const hits = results.filter(r => r.hit);
  console.log(hits.length ? `🔴 ${hits.length}/6 轮命中——世代守卫未挡住，报 blocker` : '✅ 6 轮全部未复现（注意：未复现 ≠ 不存在，竞态结论如实表述）');
  fs.writeFileSync(OUT + '/diaggen-race-results.json', JSON.stringify(results, null, 2));
  await browser.close(); process.exit(0);
})().catch(e => { console.log('❌ ' + e.message.split('\n')[0]); process.exit(1); });
