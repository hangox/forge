const { chromium } = require('playwright-core');
const os = require('os'); const path = require('path');
setTimeout(() => { console.log('❌ 超时'); process.exit(3); }, 120000);
(async () => {
  const exe = path.join(os.homedir(), 'Library/Caches/ms-playwright/chromium-1234/chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing');
  const browser = await chromium.launch({ executablePath: exe, headless: true });
  const page = await browser.newPage();
  // ⚠️ 旧格式 ?job= 链接在 9fa3c21+ 失效（applyRoute 清空 selected）——修复落地前此 URL 会得到 selected=null（见 docs/client/09 §5）
  await page.goto(`${process.env.B}/?t=${process.env.T}&job=job_HVUULBYUbKiH`, { timeout: 20000 });
  await page.waitForURL(u => !u.searchParams.get('t'), { timeout: 10000 });
  await page.waitForSelector('.job.active', { timeout: 15000 });
  await page.waitForTimeout(1500);

  // a. 跨 flush 继承 + reset 后不泄漏
  const a = await page.evaluate(async () => {
    const sleep = ms => new Promise(r => setTimeout(r, ms));
    const colorOf = (txt) => {
      const w = document.createTreeWalker(document.getElementById('log-box'), NodeFilter.SHOW_TEXT);
      let n; while ((n = w.nextNode())) if (n.textContent.includes(txt)) {
        const el = n.parentElement; return getComputedStyle(el).color + ' | html=' + el.outerHTML.slice(0, 90);
      }
      return '(文本未找到)';
    };
    pendingNew.push('\x1b[31mQA-RED-A'); scheduleLogFlush(); await sleep(600);
    pendingNew.push('QA-PLAIN-B'); scheduleLogFlush(); await sleep(600);
    const b = colorOf('QA-PLAIN-B');
    pendingNew.push('\x1b[0mQA-RESET-C'); scheduleLogFlush(); await sleep(600);
    pendingNew.push('QA-PLAIN-D'); scheduleLogFlush(); await sleep(600);
    const d = colorOf('QA-PLAIN-D');
    return { b, d };
  });
  console.log('【a1 跨 flush 继承】QA-PLAIN-B → ' + a.b);
  console.log('【a2 reset 后不泄漏】QA-PLAIN-D → ' + a.d);
  console.log(/ef4444|rgb\(239, 68, 68\)/.test(a.b) ? '✅ a1 B 继承红色（跨 flush 状态携带生效）' : '❌ a1 B 未继承（跨 flush 仍丢状态）');
  console.log(!/ef4444|rgb\(239, 68, 68\)/.test(a.d) ? '✅ a2 reset 后 D 不红（无泄漏）' : '❌ a2 D 仍红（reset 泄漏）');

  // b. 5000 行裁剪点的状态延续
  const b = await page.evaluate(async () => {
    const sleep = ms => new Promise(r => setTimeout(r, ms));
    pendingNew.push('\x1b[35mQA-PURPLE-TRIM-START'); scheduleLogFlush(); await sleep(500);
    for (let i = 0; i < 5150; i++) pendingNew.push('QA-FILLER-' + i); scheduleLogFlush();
    await sleep(1500);
    const colorOf = (txt) => {
      const w = document.createTreeWalker(document.getElementById('log-box'), NodeFilter.SHOW_TEXT);
      let n; while ((n = w.nextNode())) if (n.textContent.includes(txt)) return getComputedStyle(n.parentElement).color;
      return '(已被裁剪出窗口)';
    };
    return { tail: colorOf('QA-FILLER-5149'), mid: colorOf('QA-FILLER-3000') };
  });
  console.log('【b1 裁剪后深部行颜色】QA-FILLER-5149 → ' + b.tail);
  console.log(/101074|rgb\(16, 16, 116\)|#6464|purple/i.test(b.tail) ? '✅ b 裁剪后状态回写生效（仍紫）' : '⚠ b 颜色形态: ' + b.tail + '（人工判读）');
  console.log('【b2 中段行】QA-FILLER-3000 → ' + b.mid);

  // c. 概览尾部 vs 日志 tab 颜色一致性
  const c = await page.evaluate(() => {
    const ov = document.querySelector('#pane-overview .log, #pane-overview pre, #overview-log');
    const lg = document.getElementById('log-box');
    return { ovExists: !!ov, ovLen: ov ? ov.textContent.length : 0, ovHtml: ov ? ov.innerHTML.slice(0, 200) : '', lgLen: lg ? lg.textContent.length : 0 };
  });
  console.log('【c 概览尾部元素】存在=' + c.ovExists + ' 长度=' + c.ovLen + ' 日志tab长度=' + c.lgLen);
  console.log('概览尾部 HTML 前200: ' + c.ovHtml);
  await page.screenshot({ path: '/tmp/forge-qa-local-ui/evidence-final/PW-07-color-probe.png', fullPage: true });
  await browser.close(); process.exit(0);
})().catch(e => { console.log('❌ ' + e.message.split('\n')[0]); process.exit(1); });
