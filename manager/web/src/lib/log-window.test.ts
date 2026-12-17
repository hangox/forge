// manager/web/src/lib/log-window.test.ts
//
// 日志窗口只测可判定的不变量：预算、稳定身份、去重、双向裁剪和尾行变化。
// React 渲染次数不作为证据；窗口状态是网络与视图之间的唯一边界。

import { describe, expect, test } from 'vitest'
import {
  LOG_VIEW_LIMITS,
  appendLogRows,
  emptyLogWindow,
  logWindowBytes,
  prependLogRows,
  resetLogWindow,
  tailChanged,
  takeBoundedRows,
  truncateUtf8,
  utf8ByteLength,
} from './log-window.ts'

const row = (seq: number, line = `line-${seq}`, id = `g1:${seq}`) => ({ id, seq, line })

const smallLimits = { maxLines: 3, maxBytes: 32 }

describe('takeBoundedRows', () => {
  test('尾部窗口同时守住行数与 UTF-8 正文预算', () => {
    const result = takeBoundedRows(
      [row(1, '一'), row(2, 'two'), row(3, '三三'), row(4, 'four')],
      smallLimits,
      'tail',
    )

    expect(result.rows.map((item) => item.seq)).toEqual([2, 3, 4])
    expect(result.rows.length).toBeLessThanOrEqual(smallLimits.maxLines)
    expect(result.bytes).toBe(logWindowBytes(result.rows))
    expect(result.bytes).toBeLessThanOrEqual(smallLimits.maxBytes)
  })

  test('头部窗口按输入顺序保留更早的行', () => {
    const result = takeBoundedRows([row(1), row(2), row(3), row(4)], smallLimits, 'head')
    expect(result.rows.map((item) => item.seq)).toEqual([1, 2, 3])
    expect(result.windowTruncated).toBe(true)
  })

  test('单条超预算行也留下 UTF-8 安全的显示片段，而不是空窗口', () => {
    const [text, clipped] = truncateUtf8('😀😀😀', 5)
    expect(clipped).toBe(true)
    expect(utf8ByteLength(text)).toBe(4)

    const result = takeBoundedRows([row(1, '😀😀😀')], { maxLines: 10, maxBytes: 5 })
    expect(result.rows).toHaveLength(1)
    expect(result.rows[0].line).toBe('😀')
    expect(result.rows[0].omitted).toBe(true)
    expect(result.bytes).toBeLessThanOrEqual(5)
  })

  test('512 KiB 合法单行与 4 MiB 聚合窗口都使用单次编码', () => {
    const legalInput = 'x'.repeat(512 * 1024 + 1)
    const legalLimit = 512 * 1024 - 1
    const legalStartedAt = performance.now()
    const [legalText, legalClipped] = truncateUtf8(legalInput, legalLimit)
    const legalElapsedMs = performance.now() - legalStartedAt
    expect(legalClipped).toBe(true)
    expect(utf8ByteLength(legalText)).toBe(legalLimit)
    // schema 允许的 history line 上限为 512 KiB；这里给足机器负载余量。
    expect(legalElapsedMs).toBeLessThan(100)

    const input = 'x'.repeat(4 * 1024 * 1024 + 1)
    const limit = 4 * 1024 * 1024 - 1
    const startedAt = performance.now()
    const [text, clipped] = truncateUtf8(input, limit)
    const elapsedMs = performance.now() - startedAt

    expect(clipped).toBe(true)
    expect(utf8ByteLength(text)).toBe(limit)
    // 旧逐字符实现实测约 840ms；宽松阈值只用来挡住该数量级回归，避免把机器负载
    // 当作产品 SLA。真实主线程长任务仍由浏览器验收记录。
    expect(elapsedMs).toBeLessThan(500)
  })
})

describe('appendLogRows / prependLogRows', () => {
  test('同一稳定身份的批次重放幂等，generation 变化后相同 seq 不被误去重', () => {
    const initial = resetLogWindow([row(1), row(2)], LOG_VIEW_LIMITS.window, 'g1')
    const replayed = appendLogRows(initial, [row(2), row(3)], LOG_VIEW_LIMITS.window, 'g1')
    expect(replayed.rows.map((item) => item.id)).toEqual(['g1:1', 'g1:2', 'g1:3'])

    const newGeneration = appendLogRows(replayed, [row(1, 'new-line-1', 'g2:1')], LOG_VIEW_LIMITS.window, 'g2')
    expect(newGeneration.rows.map((item) => item.id)).toContain('g2:1')
  })

  test('append 超过窗口从头部裁剪，prepend 超过窗口从尾部裁剪', () => {
    const appended = appendLogRows(emptyLogWindow(), [row(1), row(2), row(3), row(4)], smallLimits)
    expect(appended.rows.map((item) => item.seq)).toEqual([2, 3, 4])
    expect(appended.windowTruncated).toBe(true)

    const prepended = prependLogRows(appended, [row(0, 'older')], smallLimits)
    expect(prepended.rows.map((item) => item.seq)).toEqual([0, 2, 3])
    expect(prepended.rows.at(-1)?.seq).toBe(3)
  })

  test('同一输入批次内的重复 id 也只保留一行', () => {
    const result = appendLogRows(emptyLogWindow(), [row(1, 'first'), row(1, 'second')])
    expect(result.rows).toHaveLength(1)
    expect(result.rows[0].line).toBe('second')
  })

  test('相同 id 的修正行替换旧正文并重新计算字节数', () => {
    const initial = resetLogWindow([row(1, 'old')])
    const updated = appendLogRows(initial, [row(1, 'a much longer replacement')])
    expect(updated.rows).toEqual([{ id: 'g1:1', seq: 1, line: 'a much longer replacement', omitted: false }])
    expect(updated.bytes).toBe(logWindowBytes(updated.rows))
  })
  test('真实 5000 行上限保持尾部窗口，达到上限后尾 id 仍可变化', () => {
    const rows = Array.from({ length: 5_001 }, (_, index) => row(index + 1))
    const state = resetLogWindow(rows, LOG_VIEW_LIMITS.window)
    expect(state.rows).toHaveLength(5_000)
    expect(state.rows[0].seq).toBe(2)
    expect(state.rows.at(-1)?.seq).toBe(5_001)
    expect(state.windowTruncated).toBe(true)
  })
})

describe('tailChanged', () => {
  test('窗口满后 length 不变仍能由尾行身份识别新日志', () => {
    const before = resetLogWindow([row(1), row(2), row(3)], { maxLines: 3, maxBytes: 1024 })
    const after = appendLogRows(before, [row(4)], { maxLines: 3, maxBytes: 1024 })
    expect(after.rows).toHaveLength(before.rows.length)
    expect(tailChanged('g1:3', after)).toBe(true)
    expect(tailChanged('g1:4', after)).toBe(false)
  })
})
