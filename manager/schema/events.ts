// manager/schema/events.ts
//
// SSE 事件的 data schema。`/v1/builds/{id}/events` 与 `/api/jobs/:id/logs` 共用命名
// （docs/manager/02-API设计.md「SSE 事件总表」）。每个 event 独立 schema，不塞进一个全 optional 大 object
// （testing/01 §8.5）。

import { z } from 'zod'
import { jobErrorCode, jobId, jobStatus, runnerId, secondsCount, timestampMs } from './common.ts'
import { buildSnapshot } from './api.ts'
import { runnerRef } from './entities.ts'

export const snapshotEvent = buildSnapshot

export const allocatedEvent = z.object({
  jobId,
  runner: runnerRef,
  wsPath: z.string().min(1),
  leaseUntil: timestampMs,
})
export type AllocatedEvent = z.infer<typeof allocatedEvent>

export const statusEvent = z.object({
  jobId,
  status: jobStatus,
  at: timestampMs,
  errorCode: jobErrorCode.nullable().optional(),
})
export type StatusEvent = z.infer<typeof statusEvent>

// 两个位次互斥：waiting 用 workspaceQueuePosition，queued 用 runnerQueuePosition，
// 至少一个为 null（testing/01 §3「queue event 两种 position 同时非 null，或两者同时为空」应被拒绝）
export const queueEvent = z
  .object({
    jobId,
    workspaceQueuePosition: z.number().int().nonnegative().nullable(),
    runnerQueuePosition: z.number().int().nonnegative().nullable(),
    etaSeconds: secondsCount.nullable(),
  })
  .superRefine((v, ctx) => {
    const bothNull = v.workspaceQueuePosition === null && v.runnerQueuePosition === null
    const bothSet = v.workspaceQueuePosition !== null && v.runnerQueuePosition !== null
    if (bothNull || bothSet) {
      ctx.addIssue({
        code: 'custom',
        message: 'workspaceQueuePosition 与 runnerQueuePosition 必须恰好一个非空',
        path: ['runnerQueuePosition'],
      })
    }
  })
export type QueueEvent = z.infer<typeof queueEvent>

export const uncertainEvent = z.object({
  jobId,
  uncertainSince: timestampMs,
})
export type UncertainEvent = z.infer<typeof uncertainEvent>

export const logEvent = z.object({
  seq: z.number().int().nonnegative(),
  line: z.string(),
})
export type LogEvent = z.infer<typeof logEvent>

export const doneEvent = z.object({
  jobId,
  status: jobStatus,
  errorCode: jobErrorCode.nullable().optional(),
})
export type DoneEvent = z.infer<typeof doneEvent>

// runner↔manager 反向隧道（#54）——`GET /api/jobs/:id/logs` 日志代理专用的两种失败态，
// 只在这条 SSE 流里出现（不是 `/v1/builds/{id}/events` 那条 build 生命周期事件流的一部分，
// 所以没有加进 `buildEventSchemas`/其它地方，只在这里、只被日志代理消费）。
//
// 【为什么拆成两个独立事件，不是一个"error"事件加个 kind 字段区分】#54 的核心要求就是
// "两种失败必须能被前端区分并渲染成不同文案"——runner 压根没连隧道（等它上线，这是一个
// "还没发生"的状态，可能几秒后就自己好了）和 runner 连了隧道但这次具体请求失败了（这次
// 请求本身有问题，重试大概率还是错，该报障）对用户意味着完全不同的下一步动作。命名成
// 两个独立 event（而不是共享一个 `event: tunnel_error` + `kind` 字段）让"两者不一样"这件
// 事在协议层面就是显式的，不需要读代码/文档才知道还有个字段要分支判断。
export const tunnelUnavailableEvent = z.object({
  jobId,
  runnerId,
  message: z.string().min(1),
})
export type TunnelUnavailableEvent = z.infer<typeof tunnelUnavailableEvent>

export const tunnelRequestFailedEvent = z.object({
  jobId,
  runnerId,
  message: z.string().min(1),
})
export type TunnelRequestFailedEvent = z.infer<typeof tunnelRequestFailedEvent>

// ─── 日志流的三种"拿不到日志"具名原因（`GET /api/jobs/:id/logs` SSE 专用）───
//
// 【为什么是三个事件】runner 对 /v1/jobs/:id/logs 回 404 本身有歧义，必须叠加 manager
// 自己记的 startedAt 才能翻译（判定见 lib/log-proxy.ts 的 classifyLogsAbsence）：
//   - notStartedYet：还没开始执行（waiting/leased/syncing/ready/queued/assigned 且
//     startedAt 为 null）——日志压根没产生过，**不是终态**，前端不闭流，随状态推进自愈；
//   - neverRan：开始执行前就终态（canceled/expired 且 startedAt 为 null）——永远不会有
//     日志，终态，重试无意义；
//   - logsGone：确实跑过（startedAt 非 null）但 runner 上日志已不在（清理/重启）——
//     终态，重试无意义。
// 三者与 raw 下载路径（?raw=1 / /v1/builds/:id/logs）的错误码 LOGS_NOT_STARTED /
// LOGS_NEVER_PRODUCED / LOGS_GONE 一一对应（§㉞：同一事实在 SSE 与 raw 两条路径上
// 「能不能重试」必须一致）。跟上面 tunnel 两个事件同一个设计理由（#54）：拆成独立
// event 名而不是共享一个 error 事件加 kind 字段，让"三者不一样"在协议层面就是显式的。
export const notStartedYetEvent = z.object({
  jobId,
  runnerId,
  status: jobStatus,
  message: z.string().min(1),
})
export type NotStartedYetEvent = z.infer<typeof notStartedYetEvent>

export const neverRanEvent = z.object({
  jobId,
  runnerId,
  status: jobStatus,
  message: z.string().min(1),
})
export type NeverRanEvent = z.infer<typeof neverRanEvent>

export const logsGoneEvent = z.object({
  jobId,
  runnerId,
  message: z.string().min(1),
})
export type LogsGoneEvent = z.infer<typeof logsGoneEvent>

export const sseEventSchemas = {
  snapshot: snapshotEvent,
  allocated: allocatedEvent,
  status: statusEvent,
  queue: queueEvent,
  uncertain: uncertainEvent,
  log: logEvent,
  done: doneEvent,
  tunnelUnavailable: tunnelUnavailableEvent,
  tunnelRequestFailed: tunnelRequestFailedEvent,
  notStartedYet: notStartedYetEvent,
  neverRan: neverRanEvent,
  logsGone: logsGoneEvent,
} as const
