// Forge CLI 的 NDJSON 事件。每种 event 单独建模，避免一个全 optional 大对象掩盖事件语义。

import { z } from 'zod'
import {
  IDE_PROTOCOL_VERSION,
  bytes,
  durationMs,
  exitCode,
  hookOn,
  hookPhase,
  jobId,
  jobStatus,
  logStream,
  runnerId,
  runnerPhase,
  syncMode,
  terminalJobStatus,
  timestampMs,
} from './common.ts'

const nonEmptyText = z.string().min(1)
const queuePosition = z.number().int().nonnegative()
const nullableQueueFields = {
  etaSeconds: z.number().int().nonnegative().nullable(),
}

export const sessionStartedEvent = z
  .object({
    event: z.literal('session_started'),
    protocolVersion: z.literal(IDE_PROTOCOL_VERSION),
    clientVersion: nonEmptyText,
    cwd: nonEmptyText,
    command: z.array(nonEmptyText).min(1),
  })
  .strict()

export const contextEvent = z
  .object({
    event: z.literal('context'),
    project: nonEmptyText,
    workspaceTag: nonEmptyText.nullable(),
    gitHead: nonEmptyText.nullable(),
    dirty: z.boolean(),
  })
  .strict()

export const jobSubmittedEvent = z
  .object({
    event: z.literal('job_submitted'),
    jobId,
    status: jobStatus,
    workspaceQueuePosition: queuePosition.nullable(),
    runnerQueuePosition: queuePosition.nullable(),
    ...nullableQueueFields,
  })
  .strict()

export const runnerAllocatedEvent = z
  .object({
    event: z.literal('runner_allocated'),
    jobId,
    runnerId,
    runnerName: nonEmptyText,
  })
  .strict()

export const statusEvent = z
  .object({
    event: z.literal('status'),
    jobId,
    jobStatus,
    runnerPhase: runnerPhase.nullable(),
    timestamp: timestampMs,
    errorCode: nonEmptyText.nullable(),
  })
  .strict()

// 两个排队位次必须恰好一个非空，保留 manager 事件协议的同一不变量。
export const queueEvent = z.union([
  z
    .object({
      event: z.literal('queue'),
      jobId,
      workspaceQueuePosition: queuePosition,
      runnerQueuePosition: z.null(),
      ...nullableQueueFields,
    })
    .strict(),
  z
    .object({
      event: z.literal('queue'),
      jobId,
      workspaceQueuePosition: z.null(),
      runnerQueuePosition: queuePosition,
      ...nullableQueueFields,
    })
    .strict(),
])

export const uncertainEvent = z
  .object({
    event: z.literal('uncertain'),
    jobId,
    uncertainSince: timestampMs,
    lastKnownStatus: jobStatus,
    runnerId: runnerId.nullable(),
  })
  .strict()

export const syncCompletedEvent = z
  .object({
    event: z.literal('sync_completed'),
    jobId,
    mode: syncMode,
    files: z.number().int().nonnegative(),
    bytes,
    durationMs,
    throughputBytesPerSecond: z.number().nonnegative(),
  })
  .strict()

export const executionStatsEvent = z
  .object({
    event: z.literal('execution_stats'),
    jobId,
    imageBuilt: z.boolean(),
    durationMs,
    logTruncated: z.boolean(),
  })
  .strict()

// runner 日志必须标出恢复路径：活跃 job 用原 job transport，历史翻查走 manager 代理。
// 这让插件可以在同一 seq 出现两次时明确拒绝重复渲染，而不是猜测两条日志的来源。
export const logEvent = z.discriminatedUnion('source', [
  z
    .object({
      event: z.literal('log'),
      jobId: jobId.nullable(),
      source: z.literal('client'),
      transport: z.null(),
      stream: logStream,
      seq: z.number().int().nonnegative(),
      line: z.string(),
    })
    .strict(),
  z
    .object({
      event: z.literal('log'),
      jobId,
      source: z.literal('runner'),
      transport: z.enum(['job-transport', 'manager-proxy']),
      stream: logStream,
      seq: z.number().int().nonnegative(),
      line: z.string(),
    })
    .strict(),
])

export const artifactStartedEvent = z
  .object({
    event: z.literal('artifact_started'),
    jobId,
    index: z.number().int().nonnegative(),
    name: nonEmptyText,
    size: bytes,
  })
  .strict()

export const artifactCompletedEvent = z
  .object({
    event: z.literal('artifact_completed'),
    jobId,
    index: z.number().int().nonnegative(),
    name: nonEmptyText,
    relativePath: nonEmptyText,
    localPath: nonEmptyText,
    sha256: z.string().regex(/^[a-f0-9]{64}$/, 'sha256 必须是 64 位小写十六进制摘要'),
    mode: z.enum(['delta', 'full']),
    bytesTransferred: bytes,
    savedBytes: bytes,
  })
  .strict()

export const warningEvent = z
  .object({
    event: z.literal('warning'),
    jobId: jobId.nullable(),
    code: nonEmptyText,
    message: nonEmptyText,
    retryable: z.boolean(),
    actionHint: nonEmptyText.nullable(),
  })
  .strict()

export const errorEvent = z
  .object({
    event: z.literal('error'),
    jobId: jobId.nullable(),
    stage: nonEmptyText,
    code: nonEmptyText,
    message: nonEmptyText,
    retryable: z.boolean(),
    exitCode,
  })
  .strict()

export const completedEvent = z
  .object({
    event: z.literal('completed'),
    jobId: jobId.nullable(),
    jobStatus: terminalJobStatus,
    exitCode,
    durationMs,
  })
  .strict()

// 统一钩子（docs/design/28 §二/§六）的步骤级事件。**只标记"哪一步开始/结束"，不搬运
// stdout/stderr 正文**——钩子输出捕获后进入既有 `log` 事件（source 仍是 client/runner），
// 不新增第三条日志通道（28 号 §六原话："hook stdout/stderr 捕获后进入现有日志事件，不能
// 直接污染 NDJSON stdout"）。`jobId` 可空：client.before 执行时尚无远端 job。
export const hookStepStartedEvent = z
  .object({
    event: z.literal('hook_step_started'),
    jobId: jobId.nullable(),
    on: hookOn,
    phase: hookPhase,
    // 该槽内从 0 开始的步骤序号，四槽各自独立计数（不是全局步骤序号）。
    stepIndex: z.number().int().nonnegative(),
    // 2026-09-08 复核 F10："step 事件也缺 attemptId"——同一个 job 的同一个槽可能有多次
    // attempt（`--rerun-hooks` 开新 attempt 重跑），没有这个字段时，IDE 收到一串
    // hook_step_started/finished 事件无法判断它们属于哪一次尝试，尤其是"上一次 attempt
    // 还没被完全消费完、下一次已经开始"这种交错场景。恒非空——attempt_id 在任何步骤
    // 开始之前就已经分配好（`Journal::next_attempt_id`），不存在"这一刻还不知道"的情况。
    attemptId: nonEmptyText,
  })
  .strict()

// 字段集合与 Rust 侧 `StepResult`（crates/forge-client/src/hooks/context.rs）逐一对齐——
// 28 号 §六："日志与 StepResult 共享 on/phase/stepIndex/exitCode/signal/duration/resultDir
// 字段"，`attemptId` 是这两个事件独有的补充字段（见 `hookStepStartedEvent` 同名字段注释），
// `StepResult` 本身不需要它——journal 里 attempt_id 已经是外层 `JournalEntry` 的字段，
// 不需要在每个 `StepResult` 里重复。`resultDir` 仅 after 槽非空；before 槽恒为 null
// （没有结果目录可写）。
export const hookStepFinishedEvent = z
  .object({
    event: z.literal('hook_step_finished'),
    jobId: jobId.nullable(),
    on: hookOn,
    phase: hookPhase,
    stepIndex: z.number().int().nonnegative(),
    attemptId: nonEmptyText,
    // 因信号终止、spawn 失败等原因拿不到真实退出码时为 null，不伪造 0/1。
    exitCode: exitCode.nullable(),
    signal: z.number().int().positive().nullable(),
    durationMs,
    resultDir: nonEmptyText.nullable(),
  })
  .strict()

// Android Studio SUT → 外部 supervisor 的单向审计 envelope（ADR-11）。它独立于 CLI NDJSON：
// 没有 jobSecret、token、环境变量和日志正文，且 Phase 0 事件不得虚构 snapshotVersion。
export const pluginAuditEvent = z
  .object({
    runId: nonEmptyText,
    seq: z.number().int().positive(),
    timestamp: timestampMs,
    event: nonEmptyText,
    snapshotVersion: z.number().int().nonnegative().nullable().optional(),
    jobId: jobId.nullable().optional(),
    executionId: z.string().min(1).nullable().optional(),
    serial: z.string().min(1).nullable().optional(),
  })
  .strict()
export type PluginAuditEvent = z.infer<typeof pluginAuditEvent>

export const eventSchemas = {
  pluginAuditEvent,
  sessionStarted: sessionStartedEvent,
  context: contextEvent,
  jobSubmitted: jobSubmittedEvent,
  runnerAllocated: runnerAllocatedEvent,
  status: statusEvent,
  queue: queueEvent,
  uncertain: uncertainEvent,
  syncCompleted: syncCompletedEvent,
  executionStats: executionStatsEvent,
  log: logEvent,
  artifactStarted: artifactStartedEvent,
  artifactCompleted: artifactCompletedEvent,
  warning: warningEvent,
  error: errorEvent,
  completed: completedEvent,
  hookStepStarted: hookStepStartedEvent,
  hookStepFinished: hookStepFinishedEvent,
} as const

/** 一行 machine-mode stdout 必须是这个 union 中的一个合法事件。 */
export const ideEvent = z.union([
  sessionStartedEvent,
  contextEvent,
  jobSubmittedEvent,
  runnerAllocatedEvent,
  statusEvent,
  queueEvent,
  uncertainEvent,
  syncCompletedEvent,
  executionStatsEvent,
  logEvent,
  artifactStartedEvent,
  artifactCompletedEvent,
  warningEvent,
  errorEvent,
  completedEvent,
  hookStepStartedEvent,
  hookStepFinishedEvent,
])
// 远程状态的单调顺序。attach 可以从中间状态开始，因此只在同一序列已经见过该 job 时检查倒退。
const statusRank: Partial<Record<z.infer<typeof jobStatus>, number>> = {
  waiting: 0,
  leased: 1,
  syncing: 2,
  ready: 3,
  queued: 4,
  assigned: 5,
  running: 6,
  succeeded: 7,
  failed: 7,
  expired: 7,
  canceled: 7,
}

const isQueuedOrRunning = (status: z.infer<typeof jobStatus> | undefined) =>
  status === 'queued' || status === 'running'

/**
 * 用于契约 fixture 的 NDJSON 事件序列；实际 CLI 输出仍是一行一个 `ideEvent`。
 *
 * 除了逐行格式，本 schema 还固定 attach 的跨事件语义：远程状态不得倒退；queued/running
 * 活跃 job 的 runner 日志必须回原 job transport；同一 source + job 的日志 seq 必须严格递增。
 */
export const ideEventSequence = z.array(ideEvent).min(1).superRefine((events, ctx) => {
  const lastStatus = new Map<string, z.infer<typeof jobStatus>>()
  const lastStatusRank = new Map<string, number>()
  const lastLogSeq = new Map<string, number>()

  events.forEach((event, index) => {
    if (event.event === 'status') {
      const rank = statusRank[event.jobStatus]
      const previousRank = lastStatusRank.get(event.jobId)
      if (rank !== undefined && previousRank !== undefined && rank < previousRank) {
        ctx.addIssue({
          code: z.ZodIssueCode.custom,
          path: [index, 'jobStatus'],
          message: `job ${event.jobId} 的状态不能从 ${lastStatus.get(event.jobId)} 倒退到 ${event.jobStatus}`,
        })
      }
      if (rank !== undefined) {
        lastStatusRank.set(event.jobId, rank)
      }
      lastStatus.set(event.jobId, event.jobStatus)
      return
    }

    if (event.event !== 'log') return

    const logKey = `${event.source}:${event.jobId ?? '<local>'}`
    const previousSeq = lastLogSeq.get(logKey)
    if (previousSeq !== undefined && event.seq <= previousSeq) {
      ctx.addIssue({
        code: z.ZodIssueCode.custom,
        path: [index, 'seq'],
        message: `${logKey} 的 log.seq 必须严格递增`,
      })
    }
    lastLogSeq.set(logKey, event.seq)

    if (
      event.source === 'runner' &&
      isQueuedOrRunning(lastStatus.get(event.jobId)) &&
      event.transport !== 'job-transport'
    ) {
      ctx.addIssue({
        code: z.ZodIssueCode.custom,
        path: [index, 'transport'],
        message: `活跃 job ${event.jobId} 必须从 job-transport 恢复 runner 日志`,
      })
    }
  })
})
export type IdeEvent = z.infer<typeof ideEvent>
