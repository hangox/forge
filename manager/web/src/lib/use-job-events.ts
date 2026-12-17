// manager/web/src/lib/use-job-events.ts
//
// SSE 封装（04 篇「SSE 封装：useJobEvents」）。与 04 篇伪代码的一处出入需要说明：文档里
// withLogs 用一个 flag 在 /events 与 /logs 之间二选一订阅同一个 EventSource；但实际接口
// （02 篇 + 本次后端实现）里这两条是完全独立的流：/events 只发 snapshot/status/queue/
// uncertain/done，/logs 只发 log。job 详情页需要同时要状态又要日志，二选一没法满足，所以
// 这里改成"始终订阅 /events，withLogs=true 时额外并行订阅 /logs"——对外的返回形状
// （{ logs }）与调用方式不变，只是内部多开一条连接，语义仍然是"SSE 只管驱动 Query 缓存 /
// 日志环形缓冲，不直接被组件当作状态源"。
//
// 日志环形缓冲上限 5000 行（04 篇），按 seq 去重防止重连重放的重复行。
//
// 🔴 批次 0（`docs/design/31` §999）：这里是全仓第三条 401 入口，而且之前**两条流都没有
// 正确处置**——`/events` 完全没挂 `error` 监听；`/logs` 挂了，但一律归因成
// `streamFailed`（"manager 侧代理有问题"），会话过期时这句话是**错的**，且 job 详情页的
// 查询没有 `refetchInterval`（全仓只有 dashboard/runners/pending-release-notice 有），
// SSE 是它唯一的刷新路径 ⇒ 会话过期后整页状态永久冻结，用户看到的是一句归因错误的提示，
// 而不是"去重新登录"。

import { useEffect, useReducer, useRef, useState } from 'react'
import { useQueryClient } from '@tanstack/react-query'
import type { BuildSnapshot } from '@schema'
import { api } from './api'
import { redirectToLogin } from './auth-redirect'

const MAX_LOG_LINES = 5000

/**
 * SSE 连接失败（`error` 事件、且 `readyState === CLOSED`）时，判断是不是因为会话过期。
 * EventSource 规范不会把 HTTP 状态码暴露给客户端代码——`error` 事件本身不带任何信息，
 * 没法直接读"这是不是 401"，所以用 `api.session.whoami()` 主动探一次：它是全仓唯一
 * "401 视为未登录、不自动跳转"的调用（`lib/api.ts` 文件头），返回 `null` 就是会话已经
 * 不在了；探到就调 `redirectToLogin()`（全仓唯一 401 跳转点）并返回 `true`，让调用方
 * 知道不用再展示"流失败"之类的兜底文案。
 *
 * 🔴 **已实测（不是规范推断）**：真实 Chromium 对一个返回 `401 + application/json`
 * （不是 `text/event-stream`）的端点打 `EventSource`，`error` 只触发一次、`readyState`
 * 立刻变成 `CLOSED`（=2），观察 3 秒没有自动重连——跟 WHATWG"fail the connection"一致，
 * 不会像网络抖动那样反复重连、反复触发这个探测。`sessionAuth` 中间件
 * （`manager/src/middleware/session-auth.ts`）在 `streamSSE` handler 真正跑起来之前就
 * 会 throw，对应到 HTTP 层正是"非 SSE 响应 + 401"，所以这条实测结论对 `/events` 和
 * `/logs` 两条流都成立，不是各自独立验的两件事。
 */
export async function redirectIfSessionExpired(): Promise<boolean> {
  const session = await api.session.whoami()
  if (session === null) {
    redirectToLogin()
    return true
  }
  return false
}

/**
 * 「日志这条流为什么没有内容」的具名原因。
 *
 * 【为什么必须有这个类型】后端 `/api/jobs/:id/logs` 的 SSE 分支**特意**把失败分成
 * `tunnelUnavailable`（runner 大概率离线）和 `tunnelRequestFailed`（隧道通但这次请求失败）
 * 两个具名 SSE 事件发出来——这是 #54 设计里写死的要求，原话是"不要把连不上静默退化成一个
 * 看起来像没有日志的结果"（`manager/src/routes/api-jobs.ts` 文件头）。
 *
 * 但在这次改动之前，**这个 hook 一个都没监听**：只挂了 `log` 和 `done`。于是后端认认真真
 * 区分出来的两种失败，到了前端全部变成"什么都没收到"，页面永远停在"等待日志…"。
 * 2026-08-26 生产 e2e 实测：三条已结束的历史 job（succeeded/failed/expired）详情页全都
 * 一直显示"等待日志…"，而下载按钮点下去是 502 `RUNNER_UNREACHABLE`——**后端一直在明确
 * 报错，是最后一公里把它丢了。**
 *
 * `streamFailed` 是第三种、后端发不出来的情况：请求根本没建立成 SSE 流（比如 502 直接返回
 * JSON 错误体）。这时候没有任何 SSE 事件可收，只有 EventSource 的 `error`。
 *
 * `sessionExpired`（批次 0，`docs/design/31` §999 新增）是第四种、也是从 `streamFailed`
 * 里专门拆出来的一支：请求同样没建立成 SSE 流，但原因具体是**会话过期（401）**，不是
 * "manager 侧代理有问题"——两者对用户的下一步动作完全不同（重新登录 vs 报障/重试），
 * 混在一起就是 §17.9 记的那种"归因错了"。见 `redirectIfSessionExpired()` 的注释。
 */
export type LogUnavailable = {
  kind: 'tunnelUnavailable' | 'tunnelRequestFailed' | 'streamFailed' | 'logsGone' | 'notStartedYet' | 'neverRan' | 'sessionExpired' | 'unsupported'
  message: string
}

interface LogLine {
  seq: number
  line: string
}

interface LogState {
  lines: LogLine[]
  truncated: boolean
  maxSeqSeen: number
}

type LogAction = { type: 'append'; seq: number; line: string } | { type: 'reset' }

const emptyLogState: LogState = { lines: [], truncated: false, maxSeqSeen: -1 }

function logReducer(state: LogState, action: LogAction): LogState {
  if (action.type === 'reset') return emptyLogState
  // 去重：重连重放同一批 seq 时跳过已经见过的行。
  if (action.seq <= state.maxSeqSeen) return state
  const lines = [...state.lines, { seq: action.seq, line: action.line }]
  let truncated = state.truncated
  if (lines.length > MAX_LOG_LINES) {
    lines.splice(0, lines.length - MAX_LOG_LINES)
    truncated = true
  }
  return { lines, truncated, maxSeqSeen: action.seq }
}

/** 把 queue 事件合并进现有 BuildSnapshot 缓存（snapshot/status 事件直接整体替换/触发重取）。 */
function mergeQueueIntoSnapshot(
  prev: BuildSnapshot | undefined,
  patch: { workspaceQueuePosition: number | null; runnerQueuePosition: number | null; etaSeconds: number | null },
): BuildSnapshot | undefined {
  if (!prev) return prev
  return {
    ...prev,
    workspaceQueuePosition: patch.workspaceQueuePosition,
    runnerQueuePosition: patch.runnerQueuePosition,
    etaSeconds: patch.etaSeconds,
  }
}

export function useJobEvents(jobId: string | undefined, opts?: { withLogs?: boolean }) {
  const qc = useQueryClient()
  const [logState, dispatch] = useReducer(logReducer, emptyLogState)
  const [logUnavailable, setLogUnavailable] = useState<LogUnavailable | null>(null)
  const withLogs = opts?.withLogs ?? false
  // 每次切换 job 时日志需要清空——用 ref 记录上一次的 jobId 而不是把 jobId 放进 reducer，
  // 保持 reducer 纯粹只管环形缓冲。
  const lastJobIdRef = useRef<string | undefined>(undefined)

  useEffect(() => {
    if (lastJobIdRef.current !== jobId) {
      dispatch({ type: 'reset' })
      lastJobIdRef.current = jobId
    }
  }, [jobId])

  useEffect(() => {
    if (!jobId) return
    const es = new EventSource(`/api/jobs/${jobId}/events`)

    es.addEventListener('snapshot', (e) => {
      try {
        qc.setQueryData<BuildSnapshot>(['job', jobId], JSON.parse((e as MessageEvent).data))
      } catch {
        // 忽略解析失败的单帧，不中断连接——下一帧/轮询会纠正状态。
      }
    })
    es.addEventListener('status', () => {
      qc.invalidateQueries({ queryKey: ['job', jobId] })
    })
    es.addEventListener('queue', (e) => {
      try {
        const patch = JSON.parse((e as MessageEvent).data)
        qc.setQueryData<BuildSnapshot>(['job', jobId], (prev) => mergeQueueIntoSnapshot(prev, patch))
      } catch {
        // 同上：单帧解析失败不致命。
      }
    })
    es.addEventListener('uncertain', () => {
      qc.invalidateQueries({ queryKey: ['job', jobId] })
    })
    es.addEventListener('done', () => {
      qc.invalidateQueries({ queryKey: ['job', jobId] })
      es.close()
    })
    // 🔴 批次 0：这条流之前**完全没有** error 处理（§17.9/§999）——会话过期后这个
    // EventSource 会静默停在"连不上"，而这条流是 job 详情页状态刷新的唯一来源
    // （查询没有 `refetchInterval`），页面从此冻结、用户毫无线索。
    // ⚠️ 只在 CLOSED 时探测，理由同 `/logs` 那条：CONNECTING 是重连中途的正常抖动。
    es.addEventListener('error', () => {
      if (es.readyState !== EventSource.CLOSED) return
      void redirectIfSessionExpired()
    })

    return () => es.close()
  }, [jobId, qc])

  useEffect(() => {
    if (!jobId || !withLogs) return
    setLogUnavailable(null)
    const es = new EventSource(`/api/jobs/${jobId}/logs`)

    es.addEventListener('log', (e) => {
      // 收到任何一行日志就说明这条流是通的——清掉之前可能残留的不可达标记（重连成功的场景）。
      setLogUnavailable(null)
      try {
        const data = JSON.parse((e as MessageEvent).data) as { seq: number; line: string }
        dispatch({ type: 'append', seq: data.seq, line: data.line })
      } catch {
        // 单帧解析失败不中断连接。
      }
    })

    // 后端具名的两种失败——这两个 listener 就是本次改动的核心，见文件上方 LogUnavailable 的注释。
    // 收到就 close()：这两种都不是"稍等一下会好"，后端已经把这条流走完了，继续挂着只会让
    // EventSource 反复重连、反复打到同一个不可达的 runner。
    const onNamedFailure = (kind: LogUnavailable['kind'], fallback: string) => (e: Event) => {
      let message = fallback
      try {
        const data = JSON.parse((e as MessageEvent).data) as { message?: string }
        if (data.message) message = data.message
      } catch {
        // 解析不出来就用兜底文案——**绝不能因为解析失败就当作没发生**，那正是这次要修的问题。
      }
      setLogUnavailable({ kind, message })
      es.close()
    }
    es.addEventListener('tunnelUnavailable', onNamedFailure('tunnelUnavailable', 'runner 没有活跃隧道，直连也失败'))
    es.addEventListener('tunnelRequestFailed', onNamedFailure('tunnelRequestFailed', '隧道可用，但这次日志请求失败'))
    // logsGone 是**终态**，跟上面两个「可以重试」的失败语义不同，见 routes/api-jobs.ts 里
    // writeLogsGone 的注释。混在一起会让管理员去重试一件永远不会成功的事。
    es.addEventListener('logsGone', onNamedFailure('logsGone', '这个 job 在这台 runner 上没有可翻查的日志了'))

    // notStartedYet / neverRan 是 2026-08-28 拆出来的两支（后端 lib/log-proxy.ts 的
    // classifyLogsAbsence，事件 schema 见 manager/schema/events.ts）——修复"一个 syncing
    // 中的 job 被渲染成红框『日志已经不在了，重试没有用』"：那时日志压根还没产生。
    //
    // notStartedYet **不是失败、也不是终态**：job 还在同步/排队，构建真正开始跑之后日志
    // 就会出现。所以收到它不 close()——后端发完这个事件会闭流，浏览器 EventSource 自动
    // 重连，重连时后端按推进后的状态重新分类；job 一旦开始跑，下一次重连就直接进入
    // 真正的日志转发，`log` 监听器会把 logUnavailable 清掉（见上方 setLogUnavailable(null)）。
    // 用户什么都不用做，不需要刷新。
    es.addEventListener('notStartedYet', (e) => {
      let message = '构建还没开始执行，日志会在构建真正开始跑之后出现'
      try {
        const data = JSON.parse((e as MessageEvent).data) as { message?: string }
        if (data.message) message = data.message
      } catch {
        // 解析不出来就用兜底文案——绝不能因为解析失败就当作没发生。
      }
      setLogUnavailable({ kind: 'notStartedYet', message })
    })

    // neverRan 是终态：构建在真正开始执行前就结束了（取消/租约过期），从头到尾没有日志，
    // 重试翻查永远不会有结果——跟 logsGone 一样 close()，但文案完全不同（见 log-viewer.tsx）。
    es.addEventListener('neverRan', onNamedFailure('neverRan', '这次构建在真正开始执行前就结束了，没有产生过日志'))

    // 连流本身没建起来（后端直接 502/JSON 错误体，没有任何 SSE 事件可发）。
    // ⚠️ 只在 readyState === CLOSED 时才报——EventSource 规范里"连接中断后自动重连"期间
    // 也会触发 error，那时 readyState 是 CONNECTING，是正常的瞬时抖动，报出来会造成误报。
    //
    // 🔴 批次 0：这里之前**一律**归因成 `streamFailed`（"manager 侧代理有问题，请刷新
    // 重试"）——会话过期时这句话是错的，正确的下一步是重新登录，不是刷新页面去打同一个
    // 401（§17.9）。先探一次是不是会话过期，是就交给 `redirectIfSessionExpired()`（它会
    // 触发整页跳转），不是才落回原来的 `streamFailed` 分支。
    es.addEventListener('error', () => {
      if (es.readyState !== EventSource.CLOSED) return
      void redirectIfSessionExpired().then((expired) => {
        if (expired) {
          setLogUnavailable({ kind: 'sessionExpired', message: '会话已过期，正在跳转到登录页…' })
          return
        }
        setLogUnavailable({ kind: 'streamFailed', message: '日志流未能建立（manager 或 runner 返回了错误）' })
      })
    })
    // runner 侧（crates/forge-runner/src/api/logs.rs）在回放完历史 + 实时 tail 完这次执行
    // 后会发 `done` 再关流——原生 EventSource 默认对"服务端正常结束响应"也会自动重连
    // （SSE 规范本身如此），不显式 close() 的话，已终态 job 的日志页会每隔几秒重新拉一次
    // 全量历史，纯浪费。跟上面 `/events` 收到 `done` 就 close() 同一个理由。
    es.addEventListener('done', () => {
      es.close()
    })

    return () => es.close()
  }, [jobId, withLogs])

  return { logs: logState.lines, logsTruncated: logState.truncated, logUnavailable }
}
