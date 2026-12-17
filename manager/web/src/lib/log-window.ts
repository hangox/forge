// manager/web/src/lib/log-window.ts
//
// 日志浏览的有界状态模型：把网络收到的行先按稳定身份去重，再按行数和 UTF-8 正文
// 字节数裁剪到页面窗口。它不负责 React 或 SSE，便于用纯单测钉住「5000 行后仍按
// 尾行身份贴底」「重放不重复」「历史 prepend 不把新加载的历史立即裁掉」这些规则。

export const LOG_VIEW_LIMITS = {
  initial: { maxLines: 1_000, maxBytes: 512 * 1024 },
  page: { maxLines: 1_000, maxBytes: 512 * 1024 },
  window: { maxLines: 5_000, maxBytes: 4 * 1024 * 1024 },
} as const

const encoder = new TextEncoder()
const decoder = new TextDecoder()

export interface LogRow {
  /** 跨 SSE 重连仍稳定的身份；同一个 seq 在新 generation 中可以重新出现。 */
  id: string
  /** 旧 runner 只有数字 seq；新 wire 可以只提供 opaque id。 */
  seq: number | null
  line: string
  /** 显示片段不是完整行时为 true；完整原文仍由独立下载入口提供。 */
  omitted: boolean
}

export interface LogRowInput {
  id?: string
  seq?: number | null
  line: string
  omitted?: boolean
}

export interface LogWindowState {
  rows: readonly LogRow[]
  bytes: number
  /** 页面窗口因上限主动裁掉了行；不等同于 runner 落盘截断。 */
  windowTruncated: boolean
}

export interface LogWindowLimits {
  maxLines: number
  maxBytes: number
}

export type RowSelectionDirection = 'head' | 'tail'

export function utf8ByteLength(text: string): number {
  return encoder.encode(text).byteLength
}

/**
 * 按 UTF-8 字节上限截取字符串，不把 surrogate pair 拆开。
 * 返回值的第二项说明是否真的发生了省略。
 */
export function truncateUtf8(text: string, maxBytes: number): [string, boolean] {
  if (maxBytes <= 0) return ['', text.length > 0]

  // 一次编码后在字节数组上回退到 UTF-8 code point 边界；不要逐字符调用
  // TextEncoder（4 MiB ASCII 会退化成数百万次小分配，曾实测约 840 ms）。
  const encoded = encoder.encode(text)
  if (encoded.byteLength <= maxBytes) return [text, false]

  let end = Math.min(Math.floor(maxBytes), encoded.byteLength)
  while (end > 0 && (encoded[end] & 0xc0) === 0x80) end -= 1
  return [decoder.decode(encoded.subarray(0, end)), true]
}

function rowBytes(row: LogRow): number {
  // 日志正文按行计费，换行占一个预算字节；这样 4 MiB 上限不会因行分隔符
  // 额外越过边界。服务端若不保留末尾换行，也只会产生至多一行的保守差异。
  return utf8ByteLength(row.line) + 1
}

function normalizeInput(input: LogRowInput, fallbackId: string, maxBytes: number): LogRow {
  const [line, clipped] = truncateUtf8(input.line, Math.max(0, maxBytes - 1))
  return {
    id: input.id ?? fallbackId,
    seq: input.seq ?? null,
    line,
    omitted: Boolean(input.omitted) || clipped,
  }
}

function trimRows(
  rows: LogRow[],
  limits: LogWindowLimits,
  direction: RowSelectionDirection,
): { rows: LogRow[]; bytes: number; windowTruncated: boolean } {
  let bytes = rows.reduce((sum, row) => sum + rowBytes(row), 0)
  let windowTruncated = false

  if (direction === 'tail') {
    while (rows.length > limits.maxLines || bytes > limits.maxBytes) {
      const removed = rows.shift()
      if (!removed) break
      bytes -= rowBytes(removed)
      windowTruncated = true
    }
  } else {
    while (rows.length > limits.maxLines || bytes > limits.maxBytes) {
      const removed = rows.pop()
      if (!removed) break
      bytes -= rowBytes(removed)
      windowTruncated = true
    }
  }

  return { rows, bytes, windowTruncated }
}

/** 从一页输入中取尾部/头部窗口，输入不要求预先满足预算。 */
export function takeBoundedRows(
  inputs: readonly LogRowInput[],
  limits: LogWindowLimits,
  direction: RowSelectionDirection = 'tail',
  idPrefix = 'generation-0',
): LogWindowState {
  const rows: LogRow[] = []
  let bytes = 0
  let inputTruncated = false
  const indexes = direction === 'tail' ? [...inputs.keys()].reverse() : [...inputs.keys()]

  for (const index of indexes) {
    const input = inputs[index]
    const row = normalizeInput(input, `${idPrefix}:${input.seq ?? index}`, limits.maxBytes)
    const bytesForRow = rowBytes(row)
    const nextBytes = bytes + bytesForRow
    if (rows.length >= limits.maxLines || nextBytes > limits.maxBytes) {
      if (rows.length > 0) {
        inputTruncated = true
        break
      }
      // 一条超长行也要留下可见片段，而不是把空窗口误报成没有日志。
      rows.push(row)
      bytes += bytesForRow
      break
    }
    rows.push(row)
    bytes += bytesForRow
  }

  if (direction === 'tail') rows.reverse()
  const trimmed = trimRows(rows, limits, direction)
  return { ...trimmed, rows: trimmed.rows, windowTruncated: inputTruncated || trimmed.windowTruncated }
}

export function emptyLogWindow(): LogWindowState {
  return { rows: [], bytes: 0, windowTruncated: false }
}

function rowSame(a: LogRow, b: LogRow): boolean {
  return a.line === b.line && a.seq === b.seq && a.omitted === b.omitted
}

function mergeRows(
  state: LogWindowState,
  inputs: readonly LogRowInput[],
  mode: 'append' | 'prepend',
  limits: LogWindowLimits,
  generation = 'generation-0',
): LogWindowState {
  const incoming = inputs.map((input, index) => normalizeInput(input, `${generation}:${input.seq ?? index}`, limits.maxBytes))
  const rows = [...state.rows]
  const indexById = new Map(rows.map((row, index) => [row.id, index]))
  const fresh: LogRow[] = []

  for (const row of incoming) {
    const existingIndex = indexById.get(row.id)
    if (existingIndex !== undefined) {
      // 同一批重放必须是幂等的；若服务端用同一身份修正了显示片段，替换该行并重算预算。
      // fresh 尚未拼回 rows，索引落在 fresh 时要单独换算，不能访问 rows 的越界下标。
      if (existingIndex < rows.length) {
        if (!rowSame(rows[existingIndex], row)) rows[existingIndex] = row
      } else {
        const freshIndex = existingIndex - rows.length
        if (!rowSame(fresh[freshIndex], row)) fresh[freshIndex] = row
      }
      continue
    }
    indexById.set(row.id, rows.length + fresh.length)
    fresh.push(row)
  }

  if (mode === 'append') rows.push(...fresh)
  else rows.unshift(...fresh)

  const trimmed = trimRows(rows, limits, mode === 'append' ? 'tail' : 'head')
  // prepend 时新加载的是更早历史，所以从尾部裁剪；append 时裁剪头部。
  return {
    rows: trimmed.rows,
    bytes: trimmed.bytes,
    windowTruncated: state.windowTruncated || trimmed.windowTruncated,
  }
}

export function appendLogRows(
  state: LogWindowState,
  rows: readonly LogRowInput[],
  limits: LogWindowLimits = LOG_VIEW_LIMITS.window,
  generation = 'generation-0',
): LogWindowState {
  return mergeRows(state, rows, 'append', limits, generation)
}

export function prependLogRows(
  state: LogWindowState,
  rows: readonly LogRowInput[],
  limits: LogWindowLimits = LOG_VIEW_LIMITS.window,
  generation = 'generation-0',
): LogWindowState {
  return mergeRows(state, rows, 'prepend', limits, generation)
}

export function resetLogWindow(
  rows: readonly LogRowInput[] = [],
  limits: LogWindowLimits = LOG_VIEW_LIMITS.window,
  generation = 'generation-0',
): LogWindowState {
  return takeBoundedRows(rows, limits, 'tail', generation)
}

export function tailId(state: LogWindowState): string | null {
  return state.rows.at(-1)?.id ?? null
}

/**
 * 贴底判定只看尾行身份。窗口达到 5000 行后 length 恒定，不能把 length 当作新日志信号。
 */
export function tailChanged(previousTailId: string | null, next: LogWindowState): boolean {
  return previousTailId !== tailId(next)
}

export function logWindowBytes(rows: readonly LogRow[]): number {
  return rows.reduce((sum, row) => sum + rowBytes(row), 0)
}
