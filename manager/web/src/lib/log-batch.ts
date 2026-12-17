// manager/web/src/lib/log-batch.ts
//
// 浏览器端批次边界。runner 已按同样的上限发送 batch，但 Web 不能把“当前收到多少
// 事件”当作 React 提交次数；这里把 100ms 内积累的行再按 256 行/64 KiB 切块，
// reducer 只接收有界提交。

import { utf8ByteLength, type LogRowInput } from './log-window'

export const LOG_BATCH_LIMITS = {
  maxLines: 256,
  maxBytes: 64 * 1024,
  delayMs: 100,
} as const

function rowBytes(row: LogRowInput): number {
  return utf8ByteLength(row.line) + 1
}

export function splitLogBatch(
  rows: readonly LogRowInput[],
  maxLines = LOG_BATCH_LIMITS.maxLines,
  maxBytes = LOG_BATCH_LIMITS.maxBytes,
): LogRowInput[][] {
  const batches: LogRowInput[][] = []
  let current: LogRowInput[] = []
  let currentBytes = 0

  for (const row of rows) {
    const bytes = rowBytes(row)
    const wouldOverflow = current.length > 0 && (current.length >= maxLines || currentBytes + bytes > maxBytes)
    if (wouldOverflow) {
      batches.push(current)
      current = []
      currentBytes = 0
    }
    current.push(row)
    currentBytes += bytes
  }
  if (current.length > 0) batches.push(current)
  return batches
}
