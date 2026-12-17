// manager/web/src/lib/log-line.test.ts —— 日志行时间戳前缀的拆分（2026-09-15）
//
// 【要钉住什么】三件事，缺一条都会以"看起来正常"的形态出错：
//   ① 有前缀时**正好**切在 `] ` 之后（多切/少切一个字符，正文开头就少/多一个字符，
//      而两种错法在页面上的差别小到看不出来）；
//   ② 没前缀时**原样返回整行**——2026-09-15 之前落盘的旧日志（含那批文件里 runner 自己写的
//      `[forge] …` 提示行）必须原封不动走老的渲染路径；
//   ③ 只有第一个前缀被拆（正文里再出现 `[12:34:56] ` 不归它管）。
// 与 runner 侧的 `format_timestamp_prefix` 是**跨端字面量耦合**：那边改格式，这边的用例
// 与实现要一起改（见 log-line.ts 文件头）。

import { describe, expect, test } from 'vitest'
import { logLineMatchesFilter, splitLogTimestamp } from './log-line'

describe('splitLogTimestamp', () => {
  test('带时间戳的行：拆成时间戳 + 正文', () => {
    expect(splitLogTimestamp('[14:32:08] hello world')).toEqual({
      timestamp: '14:32:08',
      body: 'hello world',
    })
  })

  test('🔴 边界：正文首字符是空格时不被吃掉（切点必须正好是 `] `）', () => {
    // 少切一个字符 ⇒ body 变成 " hello"（首空格保留，看起来只是缩进多了点）；
    // 多切一个字符 ⇒ body 变成 "ello"（**丢了正文第一个字符**，且不报错）。
    expect(splitLogTimestamp('[00:00:00]  indented')).toEqual({ timestamp: '00:00:00', body: ' indented' })
    expect(splitLogTimestamp('[00:00:00] x')).toEqual({ timestamp: '00:00:00', body: 'x' })
  })

  test('🔴 没有前缀（2026-09-15 之前落盘的旧日志）→ 整行原样返回，不猜、不报错', () => {
    expect(splitLogTimestamp('[stdout] To honour the JVM settings ...')).toEqual({
      timestamp: null,
      body: '[stdout] To honour the JVM settings ...',
    })
  })

  test('🔴 旧日志里的 `[forge] …` 提示行（2026-09-15 前落盘，没有时间戳）→ 同样整行原样返回', () => {
    // ⚠️ 新日志里 `[forge]` 行**是带时间戳的**（时间戳加在 runner 的唯一写入口 `JobLog::append`
    // 上），这条钉的是**旧文件**的退化路径，不是"今天还长这样"。
    expect(splitLogTimestamp('[forge] 计划全部 8 步成功，开始收集产物')).toEqual({
      timestamp: null,
      body: '[forge] 计划全部 8 步成功，开始收集产物',
    })
  })

  test('形似但不成形的不拆：缺空格、位数不对、时分为空', () => {
    const untouchable = [
      '[14:32:08]no-space', // 缺 `] ` 之后那个空格
      '[4:32:08] one-digit-hour',
      '[14:32] missing-seconds',
      '[14:32:08:99] extra-field',
      'prefix [14:32:08] not-at-line-start',
      '[] empty',
      '[]  ',
    ]
    for (const line of untouchable) {
      expect(splitLogTimestamp(line), line).toEqual({ timestamp: null, body: line })
    }
  })

  test('空行 / 纯空白行不炸', () => {
    expect(splitLogTimestamp('')).toEqual({ timestamp: null, body: '' })
    expect(splitLogTimestamp('   ')).toEqual({ timestamp: null, body: '   ' })
  })

  test('只有前缀、正文为空 → body 是空串（不是 undefined，调用方不需要判空）', () => {
    expect(splitLogTimestamp('[14:32:08] ')).toEqual({ timestamp: '14:32:08', body: '' })
  })

  test('只拆第一个：正文里再出现同样形状的文本不归它管', () => {
    expect(splitLogTimestamp('[14:32:08] [00:00:01] 内层看起来也像时间戳')).toEqual({
      timestamp: '14:32:08',
      body: '[00:00:01] 内层看起来也像时间戳',
    })
  })

  test('ANSI 转义序列在正文里被完整保留（不能被这层吃掉任何字符）', () => {
    const line = '[14:32:08] [32mBUILD SUCCESSFUL[0m in 42s'
    const parts = splitLogTimestamp(line)
    expect(parts.timestamp).toBe('14:32:08')
    expect(parts.body).toBe('[32mBUILD SUCCESSFUL[0m in 42s')
  })
})

describe('logLineMatchesFilter（过滤框判据：只看正文）', () => {
  test('正文命中 → true；大小写不敏感', () => {
    expect(logLineMatchesFilter('[14:32:08] BUILD FAILED in 42s', 'build failed')).toBe(true)
    expect(logLineMatchesFilter('[14:32:08] BUILD FAILED in 42s', 'BUILD')).toBe(true)
    expect(logLineMatchesFilter('BUILD FAILED in 42s', 'failed')).toBe(true) // 旧日志无前缀
  })

  test('🔴 只命中时间戳、正文不含 → false（这正是不对齐时那个假故障）', () => {
    // 过滤判整行的话这两条会命中，而高亮走的是 body ⇒ 选了行却一个黄标都没有。
    expect(logLineMatchesFilter('[14:32:08] BUILD SUCCESSFUL', '14:32')).toBe(false)
    expect(logLineMatchesFilter('[14:32:08] BUILD SUCCESSFUL', ':0')).toBe(false)
    // 正对照：同一个子串出现在正文里就该命中——否则上一条只是"什么都没匹配上"。
    expect(logLineMatchesFilter('[14:32:08] took 14:32', '14:32')).toBe(true)
  })

  test('空串过滤词命中一切（调用方在空串时本就走"不过滤"那条路，这里只是不炸）', () => {
    expect(logLineMatchesFilter('[14:32:08] anything', '')).toBe(true)
  })

  test('未命中 → false；空行不炸', () => {
    expect(logLineMatchesFilter('[14:32:08] BUILD SUCCESSFUL', 'error')).toBe(false)
    expect(logLineMatchesFilter('', 'x')).toBe(false)
    expect(logLineMatchesFilter('', '')).toBe(true)
  })
})
