// `?selftest=render` 探针：打开页面、等自测结果节点、把它的 JSON 原样打印出来。
//
// 只用 playwright-core + 本机缓存的 chromium（不引 puppeteer/playwright 全家桶）。
// 依赖 locate：见下方 CANDIDATES——它按顺序找 playwright-core，允许用 PLAYWRIGHT_CORE 覆盖。
//
// 用法：node probe-selftest-render.cjs "http://127.0.0.1:8002/?t=<token>&selftest=render"
const path = require('path')
const os = require('os')

function locatePlaywrightCore() {
  // ⚠️ 不要写成"相对本文件往上 N 层"——在 **git worktree** 里跑时，相对路径会指向那个
  // worktree 自己的 manager/web/node_modules，而它通常**不存在**（node_modules 不入库、
  // worktree 里没装过）。playwright-core 装在**主工作区**，所以用 git 的 common-dir 定位它。
  const candidates = [process.env.PLAYWRIGHT_CORE]
  try {
    const commonDir = require('child_process')
      .execSync('git rev-parse --path-format=absolute --git-common-dir', { cwd: __dirname, stdio: ['ignore', 'pipe', 'ignore'] })
      .toString()
      .trim()
    if (commonDir) candidates.push(path.join(path.dirname(commonDir), 'manager/web/node_modules/playwright-core'))
  } catch {
    /* 不在 git 仓库里：落到下面的相对候选 */
  }
  candidates.push(
    path.resolve(__dirname, '../../../../manager/web/node_modules/playwright-core'),
    'playwright-core',
  )
  const errors = []
  for (const c of candidates.filter(Boolean)) {
    try {
      return require(c)
    } catch (e) {
      errors.push(`${c}: ${e.code || e.message}`)
    }
  }
  console.error('✕ 找不到 playwright-core。已尝试：\n  ' + errors.join('\n  '))
  console.error('  提示：可设 PLAYWRIGHT_CORE=<绝对路径> 指定（例如主工作区的 manager/web/node_modules/playwright-core）。')
  process.exit(2)
}

function locateChromium() {
  if (process.env.CHROME_PATH) return process.env.CHROME_PATH
  const root = path.join(os.homedir(), 'Library/Caches/ms-playwright')
  const fs = require('fs')
  let dirs = []
  try {
    dirs = fs.readdirSync(root).filter((d) => d.startsWith('chromium-'))
  } catch {
    /* 目录不存在，下面统一报错 */
  }
  // 版本号大的优先（本机通常同时装着几代）。
  dirs.sort((a, b) => Number(b.split('-')[1] || 0) - Number(a.split('-')[1] || 0))
  // 🔴 内部形状**逐个试**，不要写死一种：目录名与 app 名**跟着 playwright 版本变**
  //（2026-09-18 实测：本机 `chromium-1194` 是 `chrome-mac/Chromium.app/Contents/MacOS/Chromium`，
  //  而本函数原来只认 `chrome-mac-arm64/Google Chrome for Testing.app/...` ⇒ **一个都命中不了**）。
  // ⚠️ 写死一种的后果比"跑不动"更坏：报错文案是"找不到本机缓存的 chromium"，
  // **它看起来像"这台机器没装浏览器"**，于是下一个人会去 install 一遍而不是来改这里（§㊺）。
  const shapes = [
    'chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing',
    'chrome-mac/Chromium.app/Contents/MacOS/Chromium',
    'chrome-mac-arm64/Chromium.app/Contents/MacOS/Chromium',
    'chrome-mac/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing',
  ]
  for (const d of dirs) {
    for (const s of shapes) {
      const exe = path.join(root, d, s)
      if (fs.existsSync(exe)) return exe
    }
  }
  // 最后退到系统 Chrome（装了 Chrome 的机器上它一定在，且 CHROME_PATH 可覆盖）。
  const system = '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome'
  if (fs.existsSync(system)) return system
  // 报错要**交出搜索范围**，不能只说"找不到"——否则读者判断不了是"真没有"还是"我找错地方了"（§㉟）。
  console.error('✕ 找不到可用的 chromium（可用 CHROME_PATH 指定）。已找过：')
  console.error(
    '  · ' +
      (dirs.length
        ? dirs.flatMap((d) => shapes.map((s) => path.join(root, d, s))).join('\n  · ')
        : `${root}/chromium-*（目录不存在或没有 chromium-* 项）`),
  )
  console.error('  · ' + system)
  process.exit(2)
}

const target = process.argv[2]
if (!target) {
  console.error('用法：node probe-selftest-render.cjs "<url>?t=<token>&selftest=render"')
  process.exit(2)
}

const { chromium } = locatePlaywrightCore()
setTimeout(() => {
  console.log('❌ 超时')
  process.exit(3)
}, 60000)

;(async () => {
  const browser = await chromium.launch({ executablePath: locateChromium(), headless: true })
  const page = await browser.newPage()
  const logs = []
  page.on('console', (m) => logs.push(m.type() + ': ' + m.text()))
  page.on('pageerror', (e) => logs.push('pageerror: ' + e.message))
  await page.goto(target, { waitUntil: 'domcontentloaded', timeout: 20000 })
  await page.waitForSelector('#selftest-result', { timeout: 30000 })
  // 🔴 输出必须是**单行** JSON：`textContent` 里是带换行的 pretty-print，直接打印会让
  // `RAW = {` 与 JSON 正文分成多行，调用方 `sed -n 's/^RAW = //p'` 只拿到一个 `{`——
  // 于是断言永远不匹配，而现象是"判据没通过"（探针故障与结论故障同形，§㉺）。
  const text = await page.$eval('#selftest-result', (e) => e.textContent || '')
  let compact = text
  try {
    compact = JSON.stringify(JSON.parse(text))
  } catch {
    /* 不是合法 JSON 就原样打出来，让调用方看见 */
  }
  console.log('RAW = ' + compact)
  // 资源 404 的 console 文案里**不含 URL**（判断不了是不是 favicon），所以按这句文案整体滤掉。
  const noisy = logs.filter((l) => !l.includes('favicon') && !l.includes('Failed to load resource'))
  if (noisy.length) console.log('console = ' + JSON.stringify(noisy))
  await browser.close()
  process.exit(0)
})().catch((e) => {
  console.log('❌ ' + String(e.message || e).split('\n')[0])
  process.exit(1)
})
