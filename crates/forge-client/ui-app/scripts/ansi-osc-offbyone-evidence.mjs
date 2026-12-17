// ANSI OSC 分支 off-by-one 修复的**字节级证据**（给 reviewer 复核用）。
//
// 背景：`ansiToHtml` 里处理 OSC 序列（`\x1b]8;;url\x07` 超链接等）的那段，迁移时逐字从
// 旧页面搬过来，结果 `ansi.test.ts` 的 OSC 用例当场红了——旧写法会把 OSC **终止符之后的
// 第一个字符吃掉**（`\x1b]8;;url\x07text` 渲染成 `ext`）。修法是 `i = j` → `i = j - 1`。
//
// 这类不可见字符 / 转义序列的修复不该靠肉眼判断，所以这里把证据做成可执行的：
//   ① 从 **git 里的旧源码**（迁移前的单文件 index.html）原样取出旧实现——不是我手抄的；
//   ② 从**当前工作区**的 TS 源码（经 esbuild 打包）取出新实现；
//   ③ 同一组输入分别跑两个实现，把结果按 **字节** 打出来（含 `od -c` 风格的非打印字符表示）。
//
// 用法：
//     node crates/forge-client/ui-app/scripts/ansi-osc-offbyone-evidence.mjs [旧源码所在 rev]
//     默认 rev = 1175c57（本次前端工程化的基线提交，index.html 仍在）。
//
// 退出码：证据成立（新=应有输出、旧=吞字符）→ 0；任一条不成立 → 1。
import { execFileSync } from 'node:child_process'
import { readFileSync } from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import { createRequire } from 'node:module'

const HERE = path.dirname(fileURLToPath(import.meta.url))
const UI_APP = path.resolve(HERE, '..')
const REPO_ROOT = path.resolve(UI_APP, '../../..')
const REV = process.argv[2] || '1175c57'
const OLD_FILE = 'crates/forge-client/src/ui/index.html'

const require = createRequire(import.meta.url)
// 🔴 用 `typescript`（本工程的**直接** devDependency）而不是 esbuild：esbuild 只是 vite 的
// 传递依赖，`require.resolve('esbuild', {paths:[ui_app]})` 在本机解析不到（实测 MODULE_NOT_FOUND），
// 那样这个证据脚本会在 reviewer 手上先坏在"工具找不到"上——而那与"结论不成立"同形。
const ts = require(require.resolve('typescript', { paths: [UI_APP] }))

/** 把一个 TS 源文件转成 CommonJS 文本（只做类型擦除，不做打包）。 */
function transpile(rel) {
  const src = readFileSync(path.join(UI_APP, rel), 'utf8')
  return ts.transpileModule(src, {
    compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2022 },
    fileName: rel,
  }).outputText
}

/** 极简 CommonJS 装载器：只为把 ansi.ts → format.ts 这条 import 接上。 */
function loadModule(code, resolveDep) {
  const mod = { exports: {} }
  // eslint-disable-next-line no-new-func
  new Function('exports', 'require', 'module', code)(mod.exports, resolveDep, mod)
  return mod.exports
}

const ESC = '\x1b'
const SAMPLES = [
  { name: 'OSC(BEL 结束) 后紧跟文本', input: `${ESC}]8;;http://x${'\x07'}text` },
  { name: 'OSC(ST 结束) 后紧跟文本', input: `${ESC}]8;;http://x${ESC}\\text` },
  { name: 'OSC 在行中间（前后都有文本）', input: `before${ESC}]8;;http://x${'\x07'}after` },
  { name: '截断的 OSC（没有终止符）', input: `head${ESC}]8;;http://x` },
  { name: '旧实现里就会吞字符的 CSI 对照组（应两版一致）', input: `${ESC}[2Jcleared` },
]

/** 把字节按 `od -c` 风格渲染，非打印字符用转义写法——肉眼可核对。 */
function odish(s) {
  return [...Buffer.from(s, 'utf8')]
    .map((b) => (b === 0x1b ? '\\e' : b === 0x07 ? '\\a' : b >= 0x20 && b < 0x7f ? String.fromCharCode(b) : `\\x${b.toString(16).padStart(2, '0')}`))
    .join(' ')
}

// ── ① 旧实现：从 git 里的 index.html 原样抠出来 ──────────────────────────────
function loadOldAnsiToHtml() {
  const html = execFileSync('git', ['show', `${REV}:${OLD_FILE}`], { cwd: REPO_ROOT, encoding: 'utf8' })
  const start = html.indexOf('function ansiToHtml(')
  if (start < 0) throw new Error(`在 ${REV}:${OLD_FILE} 里找不到 ansiToHtml`)
  // 旧实现是纯 JS：花括号配平到函数结束即可（该函数里没有字符串/注释里的裸花括号干扰）。
  let depth = 0
  let end = html.indexOf('{', start)
  for (let i = end; i < html.length; i++) {
    if (html[i] === '{') depth++
    else if (html[i] === '}') {
      depth--
      if (depth === 0) {
        end = i + 1
        break
      }
    }
  }
  const fnSrc = html.slice(start, end)
  const sgrStart = html.indexOf('const SGR = {')
  const sgrSrc = html.slice(sgrStart, html.indexOf('};', sgrStart) + 2)
  const escSrc = 'const esc = (s) => String(s).replace(/[&<>"]/g, (c) => ({"&":"&amp;","<":"&lt;",">":"&gt;",\'"\':"&quot;"}[c]));'
  // eslint-disable-next-line no-new-func
  return new Function(`${sgrSrc}\n${escSrc}\nlet sgrState = { bold: false, fg: null };\n${fnSrc}\nreturn ansiToHtml;`)()
}

// ── ② 新实现：当前工作区的 TS 源码（只擦类型，不打包） ───────────────────────
function loadNewAnsiToHtml() {
  const format = loadModule(transpile('src/lib/format.ts'), (id) => {
    throw new Error(`意外依赖：${id}`)
  })
  const ansi = loadModule(transpile('src/lib/ansi.ts'), (id) => {
    if (id === './format') return format
    throw new Error(`意外依赖：${id}`)
  })
  return ansi.ansiToHtml
}

const oldFn = loadOldAnsiToHtml()
const newFn = loadNewAnsiToHtml()

console.log(`旧实现来源：git ${REV}:${OLD_FILE}（原样取出，未经手抄）`)
console.log(`新实现来源：${path.relative(REPO_ROOT, path.join(UI_APP, 'src/lib/ansi.ts'))}（typescript 现做类型擦除）`)
console.log()

let bad = 0
for (const { name, input } of SAMPLES) {
  const oldOut = oldFn(input, undefined)
  const newOut = newFn(input)
  console.log(`── ${name}`)
  console.log(`  输入    : ${odish(input)}`)
  console.log(`  旧输出  : ${odish(oldOut)}   (${JSON.stringify(oldOut)})`)
  console.log(`  新输出  : ${odish(newOut)}   (${JSON.stringify(newOut)})`)
  console.log(`  相同？  : ${oldOut === newOut ? '是（这一组不该有差异）' : '否（差异即修复点）'}`)
  console.log()
}

// 断言：这两条是修复的本体（OSC 后面的字符必须保留）。
const expectA = newFn(`${ESC}]8;;http://x${'\x07'}text`)
const expectB = newFn(`${ESC}]8;;http://x${ESC}\\text`)
const oldA = oldFn(`${ESC}]8;;http://x${'\x07'}text`)
if (expectA !== 'text' || expectB !== 'text') {
  console.error(`🔴 新实现没有保住 OSC 之后的字符：BEL=${JSON.stringify(expectA)} ST=${JSON.stringify(expectB)}`)
  bad++
}
if (oldA !== 'ext') {
  console.error(`⚠️ 旧实现的实际输出不是 "ext"（是 ${JSON.stringify(oldA)}）——请核对这段证据的前提`)
  bad++
}
console.log(
  bad === 0
    ? '✅ 证据成立：旧实现吞掉 OSC 终止符后的第一个字符（"text"→"ext"），新实现保住它（"text"）。'
    : '🔴 证据不成立，见上面。',
)
process.exit(bad === 0 ? 0 : 1)
