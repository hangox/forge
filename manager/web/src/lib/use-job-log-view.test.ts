// manager/web/src/lib/use-job-log-view.test.ts
//
// reducer 测试冻结 Web 端的关键语义；Fake EventSource 覆盖本 hook 共用的事件绑定生命周期，
// 浏览器真实布局、React effect 与网络重连仍由 QA 的 E2E 验收。

import { describe, expect, test } from 'vitest'
import {
  bindLogViewEventSource,
  getNotStartedRetryDelay,
  getResetRetryDelay,
  initialState,
  parsePayload,
  reduceLogView,
  type LogViewEventSourceLike,
  type LogViewState,
} from './use-job-log-view.ts'

const latestSnapshot = {
  jobId: 'job_123',
  generation: 'gen-1',
  lines: [
    { key: 'gen-1:1', text: 'one', omitted: false },
    { key: 'gen-1:2', text: 'two', omitted: false },
  ],
  beforeCursor: 'before-0',
  hasMoreBefore: true,
  lastSeq: 2,
  liveCursor: 'live-2',
}

const historySnapshot = {
  jobId: 'job_123',
  generation: 'gen-1',
  lines: [{ key: 'gen-1:0', text: 'zero', omitted: false }],
  beforeCursor: null,
  hasMoreBefore: false,
  lastSeq: 0,
  liveCursor: null,
}

const latestBatch = {
  jobId: 'job_123',
  generation: 'gen-1',
  fromSeq: 3,
  toSeq: 3,
  lines: [{ key: 'gen-1:3', seq: 3, text: 'three', omitted: false }],
  cursor: 'live-3',
}

class FakeEventSource implements LogViewEventSourceLike {
  static instances: FakeEventSource[] = []
  static readonly CLOSED = 2
  readonly url: string
  readyState = 1
  closed = false
  private readonly listeners = new Map<string, Array<(event: Event) => void>>()

  constructor(url = '') {
    this.url = url
    FakeEventSource.instances.push(this)
  }

  addEventListener(type: string, listener: (event: Event) => void): void {
    const current = this.listeners.get(type) ?? []
    current.push(listener)
    this.listeners.set(type, current)
  }

  close(): void {
    this.closed = true
    this.readyState = 2
  }

  emit(type: string, data: unknown = {}): void {
    const event = type === 'error'
      ? ({} as Event)
      : ({ data: JSON.stringify(data) } as MessageEvent)
    for (const listener of this.listeners.get(type) ?? []) listener(event)
  }
}

describe('有限重连退避', () => {
  test('not_started 退避有界且非法/超出范围返回 null', () => {
    expect(getNotStartedRetryDelay(0)).toBe(1_000)
    expect(getNotStartedRetryDelay(7)).toBe(10_000)
    expect(getNotStartedRetryDelay(8)).toBeNull()
    expect(getNotStartedRetryDelay(-1)).toBeNull()
    expect(getNotStartedRetryDelay(1.5)).toBeNull()
  })

  test('reset 恢复有界，不能因连续 reset 无限重开流', () => {
    expect(getResetRetryDelay(0)).toBe(0)
    expect(getResetRetryDelay(4)).toBe(2_000)
    expect(getResetRetryDelay(5)).toBeNull()
  })
})

describe('parsePayload', () => {
  test('按独立 schema 校验 cursor 等新增字段，缺字段不能静默接收', () => {
    const parsed = parsePayload('batch', JSON.stringify({ ...latestBatch, cursor: undefined }))
    expect(parsed).toEqual({ type: 'streamError', message: 'log-view batch 事件不符合协议' })
  })

  test('未知事件不阻断已知事件流', () => {
    expect(parsePayload('future-event', '{}')).toBeNull()
  })

  test('done 事件保留 liveCursor，便于生命周期端主动关闭 follow 流', () => {
    expect(parsePayload('done', JSON.stringify({ jobId: 'job_123', generation: 'gen-1', reason: 'terminal', liveCursor: 'live-3' }))).toMatchObject({
      type: 'done',
      payload: { liveCursor: 'live-3', reason: 'terminal' },
    })
  })
})

describe('bindLogViewEventSource（真实 EventSource 事件生命周期）', () => {
  test('按 SSE 事件顺序解析 meta→snapshot→batch→done，并在 close 后停止回调', () => {
    const source = new FakeEventSource()
    const received: string[] = []
    const errors: string[] = []
    const cleanup = bindLogViewEventSource(
      source,
      (name, action) => received.push(`${name}:${action?.type ?? 'ignored'}`),
      () => errors.push('error'),
    )

    source.emit('meta', {
      jobId: 'job_123', protocolVersion: 1, generation: 'gen-1',
      history: { beforeCursor: 'before-0', hasMore: true },
      live: { lastSeq: 2, cursor: 'live-2' }, retention: { available: true, truncated: false },
    })
    source.emit('snapshot', latestSnapshot)
    source.emit('batch', latestBatch)
    source.emit('done', { jobId: 'job_123', generation: 'gen-1', reason: 'terminal', liveCursor: 'live-3' })
    expect(received).toEqual(['meta:meta', 'snapshot:snapshot', 'batch:batchReceived', 'done:done'])

    cleanup()
    expect(source.closed).toBe(true)
    source.emit('unavailable', { jobId: 'job_123', runnerId: 'run_1', reason: 'gone', retryable: false, message: 'gone' })
    source.emit('error')
    expect(received).toHaveLength(4)
    expect(errors).toEqual([])
  })

  test('错误事件在连接仍活跃时交给上层，cleanup 后不再转交', () => {
    const source = new FakeEventSource()
    let errors = 0
    const cleanup = bindLogViewEventSource(source, () => undefined, () => { errors += 1 })
    source.emit('error')
    expect(errors).toBe(1)
    cleanup()
    source.emit('error')
    expect(errors).toBe(1)
  })
})

describe('reduceLogView', () => {
  test('最新快照后追加批次，同一 key 重放不会重复', () => {
    let state: LogViewState = reduceLogView(initialState, { type: 'snapshot', payload: latestSnapshot, source: 'latest' })
    state = reduceLogView(state, { type: 'batchReceived', payload: latestBatch })
    state = reduceLogView(state, { type: 'batchReceived', payload: latestBatch })

    expect(state.window.rows.map((row) => row.id)).toEqual(['gen-1:1', 'gen-1:2', 'gen-1:3'])
    expect(state.beforeCursor).toBe('before-0')
    expect(state.hasMoreBefore).toBe(true)
  })

  test('旧 generation 的重放 batch 被丢弃，不混进当前窗口', () => {
    let state: LogViewState = reduceLogView(initialState, { type: 'snapshot', payload: latestSnapshot, source: 'latest' })
    const oldBatch = { ...latestBatch, generation: 'gen-old', lines: [{ ...latestBatch.lines[0], key: 'gen-old:3' }] }
    state = reduceLogView(state, { type: 'batchReceived', payload: oldBatch })
    expect(state.window.rows.map((row) => row.id)).toEqual(['gen-1:1', 'gen-1:2'])
  })

  test('最新快照即使异常超出协议也仍被 Web 限制在 1000 行/512 KiB', () => {
    const oversizedSnapshot = {
      ...latestSnapshot,
      lines: Array.from({ length: 1_001 }, (_, index) => ({ key: `gen-1:${index}`, text: 'x', omitted: false })),
    }
    const state = reduceLogView(initialState, { type: 'snapshot', payload: oversizedSnapshot, source: 'latest' })
    expect(state.window.rows).toHaveLength(1_000)
    expect(state.window.windowTruncated).toBe(true)
  })

  test('历史页只向前 prepend，同代际不改变实时尾部身份', () => {
    let state: LogViewState = reduceLogView(initialState, { type: 'snapshot', payload: latestSnapshot, source: 'latest' })
    state = reduceLogView(state, { type: 'snapshot', payload: historySnapshot, source: 'history' })

    expect(state.window.rows.map((row) => row.id)).toEqual(['gen-1:0', 'gen-1:1', 'gen-1:2'])
    expect(state.beforeCursor).toBeNull()
    expect(state.hasMoreBefore).toBe(false)
  })

  test('generation 变化的历史快照重置窗口，不把两代日志拼在一起', () => {
    let state: LogViewState = reduceLogView(initialState, { type: 'snapshot', payload: latestSnapshot, source: 'latest' })
    const nextGeneration = { ...historySnapshot, generation: 'gen-2', lines: [{ key: 'gen-2:1', text: 'new', omitted: false }] }
    state = reduceLogView(state, { type: 'snapshot', payload: nextGeneration, source: 'history' })

    expect(state.generation).toBe('gen-2')
    expect(state.window.rows.map((row) => row.id)).toEqual(['gen-2:1'])
  })

  test('gap 与 reset 都是可见状态，reset 清掉旧窗口等待重新取尾部', () => {
    let state: LogViewState = reduceLogView(initialState, { type: 'snapshot', payload: latestSnapshot, source: 'latest' })
    const gap = { jobId: 'job_123', generation: 'gen-1', fromSeq: 3, toSeq: 5, reason: 'broadcast_lag' as const }
    state = reduceLogView(state, { type: 'gap', payload: gap })
    expect(state.gap).toEqual(gap)

    const reset = {
      jobId: 'job_123',
      generation: 'gen-2',
      reason: 'file_replaced' as const,
      beforeCursor: null,
      liveCursor: null,
    }
    state = reduceLogView(state, { type: 'reset', payload: reset })
    expect(state.window.rows).toEqual([])
    expect(state.resetReason).toBe('file_replaced')
    expect(state.gap).toBeNull()
  })

  test('not_started→running 的首个 meta/snapshot 清除等待态，终态 never_produced 映射为 neverRan', () => {
    let state: LogViewState = reduceLogView(initialState, {
      type: 'unavailable',
      payload: { jobId: 'job_123', runnerId: 'run_1', reason: 'not_started', retryable: true, message: 'waiting' },
    })
    expect(state.unavailable?.kind).toBe('notStartedYet')
    state = reduceLogView(state, {
      type: 'meta',
      payload: {
        jobId: 'job_123', protocolVersion: 1, generation: 'gen-1',
        history: { beforeCursor: null, hasMore: false },
        live: { lastSeq: 0, cursor: null }, retention: { available: true, truncated: false },
      },
    })
    expect(state.unavailable).toBeNull()
    state = reduceLogView(state, { type: 'snapshot', payload: latestSnapshot, source: 'latest' })
    expect(state.window.rows).toHaveLength(2)
    state = reduceLogView(state, {
      type: 'unavailable',
      payload: { jobId: 'job_123', runnerId: 'run_1', reason: 'never_produced', retryable: false, message: 'never' },
    })
    expect(state.unavailable?.kind).toBe('neverRan')
  })

  test('windowTruncated 与 retentionTruncated 是两个独立事实', () => {
    const state = reduceLogView(initialState, {
      type: 'meta',
      payload: {
        jobId: 'job_123', protocolVersion: 1, generation: 'gen-1',
        history: { beforeCursor: 'before-0', hasMore: true },
        live: { lastSeq: 0, cursor: null }, retention: { available: true, truncated: true },
      },
    })
    expect(state.window.windowTruncated).toBe(false)
    expect(state.retentionTruncated).toBe(true)
  })

  test('旧 runner 的升级提示不是日志丢失，状态映射为 unsupported', () => {
    const state = reduceLogView(initialState, {
      type: 'unavailable',
      payload: {
        jobId: 'job_123',
        runnerId: 'run_1',
        reason: 'upgrade_required',
        retryable: false,
        message: 'runner 不支持 log-view',
      },
    })
    expect(state.unavailable).toEqual({ kind: 'unsupported', message: 'runner 不支持 log-view' })
  })
})
