// manager/schema/__tests__/log-view.test.ts
//
// log-view 的预算测试刻意同时覆盖字符数、UTF-8 字节数、正文聚合预算与 JSON/SSE
// 封套膨胀；只测数组长度会放过 256 条超长实时记录，只测 `.max()` 会放过多字节中文。

import { describe, expect, test } from 'vitest'
import {
  LOG_VIEW_MAX_BATCH_BYTES,
  LOG_VIEW_MAX_BATCH_FRAME_BYTES,
  LOG_VIEW_MAX_BATCH_LINES,
  LOG_VIEW_MAX_BYTES,
  LOG_VIEW_MAX_LINES,
  LOG_VIEW_MAX_MESSAGE_BYTES,
  LOG_VIEW_MAX_SNAPSHOT_FRAME_BYTES,
  logViewBatchEvent,
  logViewMetaEvent,
  logViewQuery,
  logViewRunnerError,
  logViewSnapshotEvent,
} from '../log-view.ts'

const jobId = 'job_logview_test'
const generation = 'gen-1'

function historyLine(key: string, text: string) {
  return { key, text, omitted: false }
}

function liveLine(key: string, seq: number, text: string) {
  return { key, seq, text, omitted: false }
}

describe('log-view query contract', () => {
  test('预算由 schema 固定，Web 不能通过 query 放大', () => {
    expect(logViewQuery.parse({ limitLines: LOG_VIEW_MAX_LINES, maxBytes: LOG_VIEW_MAX_BYTES })).toEqual({
      follow: '1',
      limitLines: LOG_VIEW_MAX_LINES,
      maxBytes: LOG_VIEW_MAX_BYTES,
    })
    expect(logViewQuery.safeParse({ follow: '1', limitLines: LOG_VIEW_MAX_LINES, maxBytes: LOG_VIEW_MAX_BYTES }).success).toBe(true)
    expect(logViewQuery.safeParse({ follow: '1', limitLines: LOG_VIEW_MAX_LINES + 1, maxBytes: LOG_VIEW_MAX_BYTES }).success).toBe(false)
    expect(logViewQuery.safeParse({ follow: '1', limitLines: LOG_VIEW_MAX_LINES, maxBytes: LOG_VIEW_MAX_BYTES + 1 }).success).toBe(false)
    expect(logViewQuery.safeParse({ follow: '2' }).success).toBe(false)
  })

  test('runner 的日志缺失响应必须使用受治理的机器码', () => {
    expect(logViewRunnerError.safeParse({ code: 'LOGS_GONE', message: 'gone' }).success).toBe(true)
    expect(logViewRunnerError.safeParse({ code: 'HTML_404', message: 'not a contract' }).success).toBe(false)
    expect(logViewRunnerError.safeParse({ code: 'LOGS_GONE', message: 'x'.repeat(LOG_VIEW_MAX_MESSAGE_BYTES + 1) }).success).toBe(false)
  })

  test('hasMore 与历史游标必须成对出现，空页也必须能推进', () => {
    const meta = {
      jobId,
      protocolVersion: 1 as const,
      generation,
      history: { beforeCursor: null, hasMore: true },
      live: { lastSeq: 0, cursor: null },
      retention: { available: true, truncated: false },
    }
    expect(logViewMetaEvent.safeParse(meta).success).toBe(false)
    expect(logViewMetaEvent.safeParse({ ...meta, history: { beforeCursor: 'h-next', hasMore: true } }).success).toBe(true)
    expect(
      logViewSnapshotEvent.safeParse({
        jobId,
        generation,
        lines: [],
        beforeCursor: null,
        hasMoreBefore: true,
        lastSeq: 0,
        liveCursor: null,
      }).success,
    ).toBe(false)
    expect(
      logViewSnapshotEvent.safeParse({
        jobId,
        generation,
        lines: [],
        beforeCursor: 'h-next',
        hasMoreBefore: true,
        lastSeq: 0,
        liveCursor: null,
      }).success,
    ).toBe(true)
  })
})

describe('log-view UTF-8 与 frame budget', () => {
  test('单行中文按 UTF-8 bytes 限制，而不是按字符数放过', () => {
    const text = '中'.repeat(Math.ceil(LOG_VIEW_MAX_BYTES / 3))
    expect(text.length).toBeLessThan(LOG_VIEW_MAX_BYTES)
    expect(
      logViewSnapshotEvent.safeParse({
        jobId,
        generation,
        lines: [historyLine('h-1', text)],
        beforeCursor: null,
        hasMoreBefore: false,
        lastSeq: 0,
        liveCursor: null,
      }).success,
    ).toBe(false)
  })

  test('snapshot 聚合正文超过 512KiB 时拒绝，即使单行和行数都合规', () => {
    const lines = Array.from({ length: LOG_VIEW_MAX_LINES }, (_, i) => historyLine(`h-${i}`, 'x'.repeat(525)))
    expect(
      logViewSnapshotEvent.safeParse({
        jobId,
        generation,
        lines,
        beforeCursor: 'before-1',
        hasMoreBefore: true,
        lastSeq: 0,
        liveCursor: null,
      }).success,
    ).toBe(false)
  })

  test('snapshot 的控制字符 JSON 转义不能突破独立 frame 上限', () => {
    const lines = Array.from({ length: LOG_VIEW_MAX_LINES }, (_, i) => historyLine('x' + '\u0000'.repeat(508) + String(i).padStart(3, '0'), '\u0000'.repeat(512)))
    const parsed = logViewSnapshotEvent.safeParse({
      jobId,
      generation,
      lines,
      beforeCursor: null,
      hasMoreBefore: false,
      lastSeq: 0,
      liveCursor: null,
    })
    expect(LOG_VIEW_MAX_SNAPSHOT_FRAME_BYTES).toBe(4 * 1024 * 1024)
    expect(parsed.success).toBe(false)
  })

  test('batch 同时受行数、正文 bytes、seq 连续性与 frame bytes 限制', () => {
    const lines = Array.from({ length: LOG_VIEW_MAX_BATCH_LINES }, (_, i) => liveLine('x' + '\u0000'.repeat(508) + String(i).padStart(3, '0'), i + 1, '\u0000'.repeat(256)))
    expect(lines.length).toBe(LOG_VIEW_MAX_BATCH_LINES)
    expect(lines.reduce((n, line) => n + line.text.length, 0)).toBe(LOG_VIEW_MAX_BATCH_BYTES)
    expect(
      logViewBatchEvent.safeParse({
        jobId,
        generation,
        fromSeq: 1,
        toSeq: LOG_VIEW_MAX_BATCH_LINES,
        lines,
        cursor: 'cursor-gen-1-256',
      }).success,
    ).toBe(false)

    expect(
      logViewBatchEvent.safeParse({
        jobId,
        generation,
        fromSeq: 1,
        toSeq: 2,
        lines: [liveLine('l-1', 1, 'a'), liveLine('l-2', 3, 'b')],
        cursor: 'cursor-gen-1-3',
      }).success,
    ).toBe(false)
    expect(LOG_VIEW_MAX_BATCH_FRAME_BYTES).toBe(512 * 1024)
  })
})
