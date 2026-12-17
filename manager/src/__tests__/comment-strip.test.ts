// manager/src/__tests__/comment-strip.test.ts
//
// 对 check-semantics-coverage.ts 依赖的 stripLineComments 做两项常驻守卫：
//
// ① 【定向反证】块注释剥离分支（2026-08-30 修 semantics:check 误报的那一行）。
//   reviewer 指出我当时的变异（删 HeartbeatRequest 的 validate_percentage）走的是「直接
//   percentage 持有者 → addNumericKinds」这条线，根本不经过块注释剥离，所以那只证明了
//   baseline 数值检测线还活着，**没有证明我改的那一行没坏**。这里补定向版本：
//   如果将来有人删掉 `.replace(/\/\*[\s\S]*?\*\//g, '')` 这半句，下面的断言立刻红。
//
// ② 【已知局限守卫】naive 正则不看字面量上下文——若 schema/*.ts 里出现字符串/正则字面量
//   内含 `/*`（如 `/[/*]/` 或 `"a/*b"`），会被假开成块注释、吃掉到下一个 `*/` 为止的真代码，
//   是唯一的假阴性方向（漏报，比多报危险）。这里扫全仓 schema/*.ts，有字面量含 `/*` 就红。
//   触发时把 stripLineComments 换成状态机剥离即可（见 lib/comment-strip.ts 的局限说明）。

import { readFileSync, readdirSync } from 'node:fs'
import { join } from 'node:path'
import { describe, expect, it } from 'vitest'
import { stripLineComments } from '../../scripts/lib/comment-strip.ts'

const SCHEMA_DIR = join(__dirname, '..', '..', 'schema')

describe('① stripLineComments 块注释剥离（定向反证）', () => {
  it('块注释里的散文 schema 名被剥掉——删掉块注释分支此断言立刻红', () => {
    const src = [
      'export const allocationStats = z.object({',
      '  /** 当时的首选 runner 是谁（粘性想要的那台，没选中也记录） */',
      '  sticky: z.boolean(),',
      '})',
    ].join('\n')

    const stripped = stripLineComments(src)
    expect(stripped).not.toContain('首选 runner 是谁')
    expect(stripped).not.toMatch(/\brunner\b/) // 散文里的 runner 不得漏进扫描文本
    expect(stripped).toContain('sticky') // 真实代码原样保留
  })

  it('只剥行注释（旧行为）会漏出块注释散文名——记录这条测试为什么必须存在', () => {
    const src = 'export const x = 1 /* 首选 runner 是谁 */'
    const lineOnly = src.replace(/\/\/.*$/gm, '')
    // 旧行为只剥 //，块注释原样残留 → 散文名漏进扫描文本。
    expect(lineOnly).toContain('首选 runner 是谁')
    // 现实现连块注释一起剥，所以散文名消失、真实代码保留。
    expect(stripLineComments(src)).not.toContain('runner')
    expect(stripLineComments(src)).toContain('export const x = 1')
  })
})

// ── ② 局限守卫用的逐字符扫描器 ──
//
// 只做一件事：在「字符串/模板/正则字面量内部」找出块注释起始符 `/*`。不追求完美 TS 解析：
// - 模板字面量的 `${}` 插值不单独解析（当前 schema 文件的模板串无嵌套插值内含注释，够用；
//   若误报是假阳性方向，让人来看一眼即可，比漏报安全）；
// - 正则字面量靠「前一个非空白字符是 = ( , : [ ! & | ? ; { 或行首」的启发式进入——schema
//   文件里的 regex 都跟在 `.regex(` 或 `= ` 后面，启发式覆盖得住。
type Violation = { file: string; line: number; snippet: string }

function isRegexStart(src: string, i: number): boolean {
  let j = i - 1
  while (j >= 0) {
    const c = src[j]!
    if (c === '\n') return true // 行首的 / 视为 regex 开始
    if (!/\s/.test(c)) break
    j--
  }
  if (j < 0) return true
  return '=(,:[!&|?;{'.includes(src[j]!)
}

function findBlockCommentStartInLiterals(src: string): { line: number; snippet: string }[] {
  const violations: { line: number; snippet: string }[] = []
  let line = 1
  let i = 0
  let inLine = false // // 行注释
  let inBlock = false // /* */ 块注释
  let str: '"' | "'" | '`' | null = null // 字符串/模板字面量分隔符
  let inRegex = false
  let inRegexClass = false // regex 字符类 []
  const n = src.length

  while (i < n) {
    const c = src[i]!
    const c2 = src[i + 1]

    if (c === '\n') {
      line++
      inLine = false
      i++
      continue
    }
    if (inLine) {
      i++
      continue
    }
    if (inBlock) {
      if (c === '*' && c2 === '/') {
        inBlock = false
        i += 2
        continue
      }
      i++
      continue
    }
    if (str) {
      if (c === '\\') {
        i += 2
        continue
      }
      if (c === str) {
        str = null
        i++
        continue
      }
      if (c === '/' && c2 === '*') {
        violations.push({ line, snippet: src.slice(Math.max(0, i - 20), i + 22) })
      }
      i++
      continue
    }
    if (inRegex) {
      if (c === '\\') {
        i += 2
        continue
      }
      if (c === '[') {
        inRegexClass = true
        i++
        continue
      }
      if (c === ']') {
        inRegexClass = false
        i++
        continue
      }
      if (!inRegexClass && c === '/') {
        inRegex = false
        i++
        continue
      }
      if (c === '/' && c2 === '*') {
        violations.push({ line, snippet: src.slice(Math.max(0, i - 20), i + 22) })
      }
      i++
      continue
    }
    // 顶层
    if (c === '/' && c2 === '/') {
      inLine = true
      i += 2
      continue
    }
    if (c === '/' && c2 === '*') {
      inBlock = true
      i += 2
      continue
    }
    if (c === '"' || c === "'" || c === '`') {
      str = c
      i++
      continue
    }
    if (c === '/' && isRegexStart(src, i)) {
      inRegex = true
      i++
      continue
    }
    i++
  }
  return violations
}

describe('② 局限守卫：schema/*.ts 不得有字面量内含 /*', () => {
  it('全仓 schema/*.ts 无字符串/正则字面量含块注释起始符', () => {
    const files = readdirSync(SCHEMA_DIR).filter((f) => f.endsWith('.ts'))
    const violations: Violation[] = []
    for (const f of files) {
      const src = readFileSync(join(SCHEMA_DIR, f), 'utf8')
      for (const v of findBlockCommentStartInLiterals(src)) {
        violations.push({ file: f, ...v })
      }
    }
    expect(
      violations.map((v) => `${v.file}:${v.line} …${v.snippet.trim()}…`),
    ).toEqual([])
  })
})
