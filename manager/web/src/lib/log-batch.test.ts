// manager/web/src/lib/log-batch.test.ts

import { describe, expect, test } from 'vitest'
import { LOG_BATCH_LIMITS, splitLogBatch } from './log-batch.ts'

const row = (seq: number, line = `line-${seq}`) => ({ id: `g:${seq}`, seq, line })

describe('splitLogBatch', () => {
  test('按最多 256 行分批且不丢顺序', () => {
    const batches = splitLogBatch(Array.from({ length: 257 }, (_, index) => row(index + 1)))
    expect(batches.map((batch) => batch.length)).toEqual([256, 1])
    expect(batches.flat().map((item) => item.seq)).toEqual(Array.from({ length: 257 }, (_, index) => index + 1))
  })

  test('按 UTF-8 正文字节预算分批，边界行不被丢弃', () => {
    const batches = splitLogBatch(
      [row(1, 'a'.repeat(39)), row(2, 'b'.repeat(29)), row(3, 'three')],
      256,
      64,
    )
    expect(batches.map((batch) => batch.map((item) => item.seq))).toEqual([[1], [2, 3]])
  })

  test('单行超过批次字节预算仍独立成批，不能为凑预算静默丢行', () => {
    const batches = splitLogBatch([row(1, 'x'.repeat(LOG_BATCH_LIMITS.maxBytes + 1)), row(2)])
    expect(batches).toHaveLength(2)
    expect(batches[0].map((item) => item.seq)).toEqual([1])
    expect(batches[1].map((item) => item.seq)).toEqual([2])
  })
})
