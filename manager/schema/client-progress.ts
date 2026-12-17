// client 本机 HTTP 契约（设计 41）；不进入 manager/runner 控制协议摘要，不改变部署逻辑。
import { z } from 'zod'

const millis = z.number().int().nonnegative()
const stage = z.enum(['submit', 'sync', 'queue', 'build', 'artifact', 'terminal'])
const step = z.object({
  key: z.enum(['submit', 'sync', 'queue', 'build', 'artifact']),
  state: z.enum(['pending', 'done', 'current', 'failed', 'stale', 'canceled']),
  durationMs: millis.nullable(),
})

export const clientProgressResponse = z.object({
  apiVersion: z.literal(1),
  asOfMs: millis,
  jobs: z.array(z.object({
    runId: z.string(),
    jobId: z.string().nullable(),
    pending: z.boolean(),
    // 表外状态也原样透传；客户端依据 unknownStatus 显式置灰，不强行归为某一段。
    status: z.string().nullable(),
    project: z.string().nullable(),
    command: z.array(z.string()),
    runner: z.string().nullable(),
    startedAtMs: millis.nullable(),
    lastEventAtMs: millis.nullable(),
    lifecycle: z.enum(['observing', 'completed', 'failed', 'stopped', 'unknown']),
    stage: stage.nullable(),
    steps: z.array(step).length(5),
    sync: z.object({
      phase: z.string(),
      bytesSent: millis,
      bytesTotal: millis,
      throughputBytesPerSecond: z.number().finite().nullable(),
      etaMs: millis.nullable(),
      elapsedMs: millis,
    }).nullable(),
    // 同步的**最终统计**（2026-10-09 新增，team-lead 裁决走"专用字段"而不是改 `sync` 的既有
    // 清理语义）。来源是 `sync_completed` 事件本身恒带的 bytes/duration/throughput。
    // 与 `sync` **不同时非空**：`sync` 只在 observing 且 stage=sync 时有值，`syncFinal` 只在
    // observing 且 stage≠sync 时有值（终态卡两者都是 null）。
    // `bytesSent == bytesTotal`（同步已完成）；`etaMs` 恒 null——已结束的传输没有剩余时间。
    syncFinal: z.object({
      bytesSent: millis,
      bytesTotal: millis,
      throughputBytesPerSecond: z.number().finite().nullable(),
      etaMs: millis.nullable(),
      elapsedMs: millis,
    }).nullable(),
    // 产物拉取进度（2026-10-09 新增）：与 `sync` 同一条透出纪律——只在 observing 且
    // 停在 artifact 段时非空。`bytesTotal` 为 null 表示**差量模式**：差量传的是 EOCD 尾窗 +
    // 中央目录 + 变更条目 + 间隙，与产物大小没有可比关系，**没有百分比可显示**（不是没算出来）。
    pull: z.object({
      index: millis,
      mode: z.enum(['full', 'delta']),
      bytesReceived: millis,
      bytesTotal: millis.nullable(),
      throughputBytesPerSecond: z.number().finite().nullable(),
      etaMs: millis.nullable(),
      elapsedMs: millis,
    }).nullable(),
    // 最新一条日志行（2026-10-09 新增）：给 band 底部那一行用，**不是日志通道**。
    // `line` 已由客户端去掉 ANSI 转义并截断到 160 字符（完整原文在 build.log 与 events.ndjson）。
    // 只在 observing 时非空。
    lastLog: z.object({
      line: z.string(),
      atMs: millis,
      seq: millis,
      source: z.enum(['client', 'runner']),
      stream: z.enum(['stdout', 'stderr']),
    }).nullable(),
    // 最近三条实际展示行，最旧在前；runner 优先规则与 lastLog 相同，旧 lastLog 字段保留。
    lastLogs: z.array(z.object({
      line: z.string(),
      atMs: millis,
      source: z.enum(['client', 'runner']),
      stream: z.enum(['stdout', 'stderr']),
    })).max(3).nullable(),
    queue: z.object({
      position: millis.nullable(),
      scope: z.enum(['workspace', 'runner']),
      etaSeconds: millis.nullable(),
    }).nullable(),
    terminal: z.object({
      outcome: z.string(),
      exitCode: z.number().int().nullable(),
      finishedAtMs: millis,
    }).nullable(),
    availability: z.enum(['ok', 'missing', 'unreadable', 'unsupported', 'legacy']),
    reason: z.string().nullable(),
    stale: z.boolean(),
    unknownStatus: z.boolean(),
  })),
})

export type ClientProgressResponse = z.infer<typeof clientProgressResponse>
