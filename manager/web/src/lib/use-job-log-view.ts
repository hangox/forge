// manager/web/src/lib/use-job-log-view.ts
//
// Web 按需日志浏览 hook。follow=1 时单条 SSE 先收 meta/snapshot，再收有界 batch；加载
// 更早日志会关闭实时流并用 follow=0&before=... 取页，避免历史阅读被新行挤走。manager
// 仍是纯代理；旧 runner 返回 upgrade_required 时只提示升级，不回退旧的全文 SSE。

import { useCallback, useEffect, useReducer, useRef, useState } from 'react'
import {
  logViewBatchEvent,
  logViewDoneEvent,
  logViewGapEvent,
  logViewMetaEvent,
  logViewResetEvent,
  logViewSnapshotEvent,
  logViewUnavailableEvent,
  type LogViewBatchEvent,
  type LogViewDoneEvent,
  type LogViewGapEvent,
  type LogViewMetaEvent,
  type LogViewResetEvent,
  type LogViewSnapshotEvent,
  type LogViewUnavailableEvent,
} from '@schema'
import { LOG_BATCH_LIMITS, splitLogBatch } from './log-batch'
import { utf8ByteLength } from './log-window'
import {
  appendLogRows,
  emptyLogWindow,
  prependLogRows,
  resetLogWindow,
  LOG_VIEW_LIMITS,
  type LogRowInput,
  type LogWindowState,
} from './log-window'
import { redirectIfSessionExpired, type LogUnavailable } from './use-job-events'

export interface LogViewState {
  window: LogWindowState
  generation: string | null
  beforeCursor: string | null
  hasMoreBefore: boolean
  retentionAvailable: boolean
  retentionTruncated: boolean
  gap: LogViewGapEvent | null
  resetReason: LogViewResetEvent['reason'] | null
  unavailable: LogUnavailable | null
}

const NOT_STARTED_RETRY_DELAYS_MS = [1_000, 2_000, 4_000, 8_000, 10_000, 10_000, 10_000, 10_000] as const
const RESET_RETRY_DELAYS_MS = [0, 250, 500, 1_000, 2_000] as const
const TERMINAL_JOB_STATUSES = new Set(['succeeded', 'failed', 'expired', 'canceled'])

/** 有限退避表：超过最后一档返回 null，调用方应停止自动重试并明确显示状态。 */
export function getNotStartedRetryDelay(attempt: number): number | null {
  if (!Number.isInteger(attempt) || attempt < 0) return null
  return NOT_STARTED_RETRY_DELAYS_MS[attempt] ?? null
}

/** reset 也必须有界恢复，避免每次新建流都收到 reset 时形成无限重开风暴。 */
export function getResetRetryDelay(attempt: number): number | null {
  if (!Number.isInteger(attempt) || attempt < 0) return null
  return RESET_RETRY_DELAYS_MS[attempt] ?? null
}

export const initialState: LogViewState = {
  window: emptyLogWindow(),
  generation: null,
  beforeCursor: null,
  hasMoreBefore: false,
  retentionAvailable: true,
  retentionTruncated: false,
  gap: null,
  resetReason: null,
  unavailable: null,
}

export type LogViewAction =
  | { type: 'startLatest' }
  | { type: 'startHistory' }
  | { type: 'meta'; payload: LogViewMetaEvent }
  | { type: 'snapshot'; payload: LogViewSnapshotEvent; source: 'latest' | 'history' }
  | { type: 'append'; generation: string; rows: readonly LogRowInput[] }
  | { type: 'batchReceived'; payload: LogViewBatchEvent }
  | { type: 'done'; payload: LogViewDoneEvent }
  | { type: 'gap'; payload: LogViewGapEvent }
  | { type: 'reset'; payload: LogViewResetEvent }
  | { type: 'unavailable'; payload: LogViewUnavailableEvent }
  | { type: 'sessionExpired'; message: string }
  | { type: 'streamError'; message: string }

function snapshotRows(payload: LogViewSnapshotEvent): LogRowInput[] {
  return payload.lines.map((line) => ({
    id: line.key,
    seq: null,
    line: line.text,
    omitted: line.omitted,
  }))
}

function batchRows(payload: LogViewBatchEvent): LogRowInput[] {
  return payload.lines.map((line) => ({
    id: line.key,
    seq: line.seq,
    line: line.text,
    omitted: line.omitted,
  }))
}

function unavailableKind(reason: LogViewUnavailableEvent['reason']): LogUnavailable['kind'] {
  switch (reason) {
    case 'upgrade_required': return 'unsupported'
    case 'runner_unreachable': return 'tunnelUnavailable'
    case 'request_failed': return 'tunnelRequestFailed'
    case 'not_started': return 'notStartedYet'
    case 'never_produced': return 'neverRan'
    case 'gone': return 'logsGone'
  }
}

export function reduceLogView(state: LogViewState, action: LogViewAction): LogViewState {
  switch (action.type) {
    case 'startLatest':
      return {
        ...initialState,
        retentionAvailable: state.retentionAvailable,
        // reset 后会立即重开 latest 流；保留这条 notice，避免 startLatest 把一次明确的
        // 代际重置静默掉。普通回到最新没有 resetReason，自然不会显示。
        resetReason: state.resetReason,
      }
    case 'startHistory':
      return { ...state, gap: null, resetReason: null, unavailable: null }
    case 'meta':
      return {
        ...state,
        generation: action.payload.generation,
        retentionAvailable: action.payload.retention.available,
        retentionTruncated: action.payload.retention.truncated,
        unavailable: null,
      }
    case 'snapshot': {
      const incoming = snapshotRows(action.payload)
      const sameGeneration = state.generation === null || state.generation === action.payload.generation
      const window = action.source === 'history' && sameGeneration && state.window.rows.length > 0
        ? prependLogRows(state.window, incoming, LOG_VIEW_LIMITS.window, action.payload.generation)
        : resetLogWindow(
            incoming,
            action.source === 'latest' ? LOG_VIEW_LIMITS.page : LOG_VIEW_LIMITS.window,
            action.payload.generation,
          )
      return {
        ...state,
        window,
        generation: action.payload.generation,
        beforeCursor: action.payload.beforeCursor,
        hasMoreBefore: action.payload.hasMoreBefore,
        unavailable: null,
        resetReason: action.source === 'latest' ? state.resetReason : null,
      }
    }
    case 'batchReceived':
      return reduceLogView(state, {
        type: 'append',
        generation: action.payload.generation,
        rows: batchRows(action.payload),
      })
    case 'done':
      return state
    case 'append': {
      if (state.generation !== null && state.generation !== action.generation) {
        // 旧代际的重放不能混进新窗口；服务端随后会给 reset/gap，不能在这里猜测。
        return state
      }
      return {
        ...state,
        generation: state.generation ?? action.generation,
        window: appendLogRows(state.window, action.rows, LOG_VIEW_LIMITS.window, action.generation),
        unavailable: null,
      }
    }
    case 'gap':
      return { ...state, gap: action.payload }
    case 'reset':
      return {
        ...state,
        window: emptyLogWindow(),
        generation: action.payload.generation,
        beforeCursor: action.payload.beforeCursor,
        hasMoreBefore: false,
        resetReason: action.payload.reason,
        gap: null,
      }
    case 'unavailable':
      return {
        ...state,
        unavailable: {
          kind: unavailableKind(action.payload.reason),
          message: action.payload.message,
        },
      }
    case 'sessionExpired':
      return {
        ...state,
        unavailable: { kind: 'sessionExpired', message: action.message },
      }
    case 'streamError':
      return {
        ...state,
        unavailable: { kind: 'streamFailed', message: action.message },
      }
  }
}

export function parsePayload(name: string, raw: string): LogViewAction | null {
  let value: unknown
  try {
    value = JSON.parse(raw)
  } catch {
    return { type: 'streamError', message: `log-view ${name} 事件不是合法 JSON` }
  }

  switch (name) {
    case 'meta': {
      const parsed = logViewMetaEvent.safeParse(value)
      return parsed.success ? { type: 'meta', payload: parsed.data } : { type: 'streamError', message: 'log-view meta 事件不符合协议' }
    }
    case 'snapshot': {
      const parsed = logViewSnapshotEvent.safeParse(value)
      return parsed.success
        ? { type: 'snapshot', payload: parsed.data, source: 'latest' }
        : { type: 'streamError', message: 'log-view snapshot 事件不符合协议' }
    }
    case 'batch': {
      const parsed = logViewBatchEvent.safeParse(value)
      return parsed.success
        ? { type: 'batchReceived', payload: parsed.data }
        : { type: 'streamError', message: 'log-view batch 事件不符合协议' }
    }
    case 'gap': {
      const parsed = logViewGapEvent.safeParse(value)
      return parsed.success ? { type: 'gap', payload: parsed.data } : { type: 'streamError', message: 'log-view gap 事件不符合协议' }
    }
    case 'reset': {
      const parsed = logViewResetEvent.safeParse(value)
      return parsed.success ? { type: 'reset', payload: parsed.data } : { type: 'streamError', message: 'log-view reset 事件不符合协议' }
    }
    case 'unavailable': {
      const parsed = logViewUnavailableEvent.safeParse(value)
      return parsed.success ? { type: 'unavailable', payload: parsed.data } : { type: 'streamError', message: 'log-view unavailable 事件不符合协议' }
    }
    case 'done': {
      const parsed = logViewDoneEvent.safeParse(value)
      return parsed.success
        ? { type: 'done', payload: parsed.data }
        : { type: 'streamError', message: 'log-view done 事件不符合协议' }
    }
    default:
      // 新协议事件对旧 Web 是未知字段；成功 SSE 不能被未知事件击穿，已知事件仍继续处理。
      return null
  }
}

export interface LogViewEventSourceLike {
  readyState: number
  addEventListener(type: string, listener: (event: Event) => void): void
  close(): void
}

/**
 * 统一绑定 log-view 的 SSE 事件，供 hook 与生命周期单测共用。成功事件的 data 只在这里
 * 做一次 JSON/schema 校验；调用方决定 done/unavailable 后是否关闭或重开，避免把协议解析
 * 与 React 状态副作用绑定在一起。
 */
export function bindLogViewEventSource(
  source: LogViewEventSourceLike,
  onEvent: (name: string, action: LogViewAction | null) => void,
  onError: () => void,
): () => void {
  let closed = false
  const eventNames = ['meta', 'snapshot', 'batch', 'gap', 'reset', 'done', 'unavailable'] as const
  for (const name of eventNames) {
    source.addEventListener(name, (event) => {
      if (closed) return
      onEvent(name, parsePayload(name, (event as MessageEvent).data))
    })
  }
  source.addEventListener('error', () => {
    if (!closed) onError()
  })
  return () => {
    if (closed) return
    closed = true
    source.close()
  }
}

interface PendingRows {
  generation: string
  rows: LogRowInput[]
}

export function useJobLogView(jobId: string | undefined, jobStatus?: string) {
  const [state, dispatch] = useReducer(reduceLogView, initialState)
  const [historyPaused, setHistoryPaused] = useState(false)
  const [loadingEarlier, setLoadingEarlier] = useState(false)
  const sourceRef = useRef<LogViewEventSourceLike | null>(null)
  const sourceCleanupRef = useRef<(() => void) | null>(null)
  const streamModeRef = useRef<'latest' | 'history'>('latest')
  const intentionallyClosedRef = useRef(false)
  const beforeCursorRef = useRef<string | null>(null)
  const hasMoreBeforeRef = useRef(false)
  const pendingRowsRef = useRef<PendingRows[]>([])
  const flushTimerRef = useRef<number | null>(null)
  const resetRestartTimerRef = useRef<number | null>(null)
  const resetRestartRef = useRef<(() => void) | null>(null)
  const resetRetryAttemptRef = useRef(0)
  const scheduleResetRef = useRef<(() => void) | null>(null)
  const retryTimerRef = useRef<number | null>(null)
  const retryAttemptRef = useRef(0)
  const scheduleRetryRef = useRef<(() => void) | null>(null)
  const loadingEarlierRef = useRef(false)
  const [retryExhausted, setRetryExhausted] = useState(false)
  const [resetRetryExhausted, setResetRetryExhausted] = useState(false)

  const clearFlushTimer = useCallback(() => {
    if (flushTimerRef.current !== null) {
      window.clearTimeout(flushTimerRef.current)
      flushTimerRef.current = null
    }
  }, [])

  const clearRetryTimer = useCallback(() => {
    if (retryTimerRef.current !== null) {
      window.clearTimeout(retryTimerRef.current)
      retryTimerRef.current = null
    }
  }, [])

  const flushPending = useCallback(() => {
    clearFlushTimer()
    const pending = pendingRowsRef.current.splice(0)
    for (const group of pending) {
      for (const rows of splitLogBatch(group.rows)) {
        dispatch({ type: 'append', generation: group.generation, rows })
      }
    }
  }, [clearFlushTimer])

  const queueBatch = useCallback((payload: LogViewBatchEvent) => {
    const rows = batchRows(payload)
    let pendingLines = 0
    let pendingBytes = 0
    for (const group of pendingRowsRef.current) {
      pendingLines += group.rows.length
      pendingBytes += group.rows.reduce((sum, row) => sum + utf8ByteLength(row.line) + 1, 0)
    }
    pendingRowsRef.current.push({ generation: payload.generation, rows })
    pendingLines += rows.length
    pendingBytes += rows.reduce((sum, row) => sum + utf8ByteLength(row.line) + 1, 0)

    if (pendingLines >= LOG_BATCH_LIMITS.maxLines || pendingBytes >= LOG_BATCH_LIMITS.maxBytes) {
      flushPending()
      return
    }
    if (flushTimerRef.current === null) {
      flushTimerRef.current = window.setTimeout(flushPending, LOG_BATCH_LIMITS.delayMs)
    }
  }, [flushPending])

  const closeStream = useCallback(() => {
    intentionallyClosedRef.current = true
    clearFlushTimer()
    clearRetryTimer()
    if (resetRestartTimerRef.current !== null) {
      window.clearTimeout(resetRestartTimerRef.current)
      resetRestartTimerRef.current = null
    }
    pendingRowsRef.current = []
    const cleanupSource = sourceCleanupRef.current
    sourceCleanupRef.current = null
    if (cleanupSource) cleanupSource()
    else sourceRef.current?.close()
    sourceRef.current = null
  }, [clearFlushTimer, clearRetryTimer])

  const openStream = useCallback((mode: 'latest' | 'history', before?: string, preserveWindow = false) => {
    if (!jobId) return
    closeStream()
    intentionallyClosedRef.current = false
    streamModeRef.current = mode
    if (mode === 'latest') {
      setHistoryPaused(false)
      setLoadingEarlier(false)
      loadingEarlierRef.current = false
      setRetryExhausted(false)
      if (!preserveWindow) {
        retryAttemptRef.current = 0
        resetRetryAttemptRef.current = 0
        setResetRetryExhausted(false)
        dispatch({ type: 'startLatest' })
      }
    } else {
      setHistoryPaused(true)
      setLoadingEarlier(true)
      loadingEarlierRef.current = true
      dispatch({ type: 'startHistory' })
    }

    const params = new URLSearchParams({ follow: mode === 'latest' ? '1' : '0' })
    if (before !== undefined) params.set('before', before)
    const source = new EventSource(`/api/jobs/${jobId}/log-view?${params.toString()}`)
    sourceRef.current = source

    const consume = (name: string, action: LogViewAction | null) => {
      if (sourceRef.current !== source || action === null) return
      if (action.type === 'streamError') {
        dispatch(action)
        closeStream()
        return
      }
      if (action.type === 'meta' || action.type === 'snapshot') {
        clearRetryTimer()
        retryAttemptRef.current = 0
        resetRetryAttemptRef.current = 0
        setRetryExhausted(false)
        setResetRetryExhausted(false)
      }
      if (action.type === 'snapshot') {
        const sourceMode = streamModeRef.current
        beforeCursorRef.current = action.payload.beforeCursor
        hasMoreBeforeRef.current = action.payload.hasMoreBefore
        dispatch({ ...action, source: sourceMode })
        return
      }
      if (action.type === 'batchReceived') {
        queueBatch(action.payload)
        return
      }
      if (action.type === 'reset') {
        flushPending()
        dispatch(action)
        // reset 要求重新取最新有界快照；不能继续消费旧代际，也不能回退旧全文 SSE。
        closeStream()
        scheduleResetRef.current?.()
        return
      }
      if (action.type === 'gap') {
        flushPending()
        dispatch(action)
        return
      }
      if (action.type === 'done') {
        flushPending()
        closeStream()
        if (mode === 'history') {
          setLoadingEarlier(false)
          loadingEarlierRef.current = false
        }
        if (action.payload.reason === 'reset') scheduleResetRef.current?.()
        return
      }
      if (action.type === 'unavailable') {
        dispatch(action)
        // not_started 是暂态：主动关闭当前响应，按有限退避重新请求；不能依赖
        // EventSource 默认无限重连，也不能把 retryable=true 都解释成无限重试。
        flushPending()
        closeStream()
        if (mode === 'history') {
          setLoadingEarlier(false)
          loadingEarlierRef.current = false
        }
        if (action.payload.reason === 'not_started') scheduleRetryRef.current?.()
        return
      }
      dispatch(action)
    }

    sourceCleanupRef.current = bindLogViewEventSource(
      source,
      (name, action) => consume(name, action),
      () => {
        if (sourceRef.current !== source || intentionallyClosedRef.current || source.readyState !== EventSource.CLOSED) return
        void redirectIfSessionExpired().then((expired) => {
          if (sourceRef.current !== source && !expired) return
          if (expired) dispatch({ type: 'sessionExpired', message: '会话已过期，正在跳转到登录页…' })
          else dispatch({ type: 'streamError', message: '日志浏览流未能建立或已断开' })
          if (mode === 'history') {
            setLoadingEarlier(false)
            loadingEarlierRef.current = false
          }
        })
      },
    )
  }, [clearRetryTimer, closeStream, flushPending, jobId, queueBatch])

  const scheduleNotStartedRetry = useCallback(() => {
    if (!jobId || retryTimerRef.current !== null) return
    const attempt = retryAttemptRef.current
    const delay = getNotStartedRetryDelay(attempt)
    if (delay === null) {
      setRetryExhausted(true)
      return
    }
    retryAttemptRef.current += 1
    retryTimerRef.current = window.setTimeout(() => {
      retryTimerRef.current = null
      openStream('latest', undefined, true)
    }, delay)
  }, [jobId, openStream])

  const scheduleResetRestart = useCallback(() => {
    if (!jobId || resetRestartTimerRef.current !== null) return
    const attempt = resetRetryAttemptRef.current
    const delay = getResetRetryDelay(attempt)
    if (delay === null) {
      setResetRetryExhausted(true)
      return
    }
    resetRetryAttemptRef.current += 1
    resetRestartTimerRef.current = window.setTimeout(() => {
      resetRestartTimerRef.current = null
      resetRestartRef.current?.()
    }, delay)
  }, [jobId])

  useEffect(() => {
    scheduleRetryRef.current = scheduleNotStartedRetry
    return () => {
      scheduleRetryRef.current = null
    }
  }, [scheduleNotStartedRetry])

  useEffect(() => {
    scheduleResetRef.current = scheduleResetRestart
    return () => {
      scheduleResetRef.current = null
    }
  }, [scheduleResetRestart])

  useEffect(() => {
    if (state.unavailable?.kind !== 'notStartedYet') return
    if (jobStatus !== 'running' && !TERMINAL_JOB_STATUSES.has(jobStatus ?? '')) return
    clearRetryTimer()
    retryAttemptRef.current = 0
    // 该 effect 是把外部 jobStatus 的变化映射为 SSE 资源重开；openStream 同步清理旧流并更新其状态。
    // 这是资源同步的必要状态变更，不能改成渲染期派生，也不能延后到下一轮事件。
    // oxlint-disable-next-line react/set-state-in-effect
    openStream('latest', undefined, true)
  }, [clearRetryTimer, jobStatus, openStream, state.unavailable?.kind])

  useEffect(() => {
    resetRestartRef.current = () => openStream('latest', undefined, true)
    return () => {
      resetRestartRef.current = null
    }
  }, [openStream])

  useEffect(() => {
    if (!jobId) return
    // mount/jobId 变化时必须立即建立外部 SSE 订阅；openStream 同时重置本地流状态。
    // oxlint-disable-next-line react/set-state-in-effect
    openStream('latest')
    return closeStream
  }, [closeStream, jobId, openStream])

  const loadEarlier = useCallback(() => {
    const cursor = beforeCursorRef.current
    if (!cursor || !hasMoreBeforeRef.current || loadingEarlierRef.current) return
    openStream('history', cursor)
  }, [openStream])

  const returnLatest = useCallback(() => {
    openStream('latest')
  }, [openStream])

  return {
    logs: state.window.rows,
    windowTruncated: state.window.windowTruncated,
    retentionTruncated: state.retentionTruncated,
    hasMoreBefore: state.hasMoreBefore,
    loadingEarlier,
    historyPaused,
    retryExhausted,
    resetRetryExhausted,
    logUnavailable: state.unavailable,
    logGap: state.gap,
    logResetReason: state.resetReason,
    retentionAvailable: state.retentionAvailable,
    loadEarlier,
    returnLatest,
  }
}
