// manager/schema/log-view.ts
//
// Web 构建日志按需浏览的独立 wire 合同。它不进入旧 runner control digest：旧的
// `/v1/jobs/:id/logs`、CLI raw 下载和 Iroh JobLogs 都保持原语义；新端点由新 runner
// 能力显式提供，旧 runner 只得到明确的升级提示，不静默退回全量 SSE。
//
// 历史游标与实时序列是两套不同的坐标系：history.beforeCursor 是不透明的文件字节游标，
// live.lastSeq/cursor 是**可回放水位**（committed live sequence：已落盘、能用 `Last-Event-ID`
// 补齐的位置），不是写入流水位。两者不能互换，也不能假定物理文件行号等于实时 seq。
//
// 【为什么必须是已落盘位置】写入水位含"已 broadcast、尚未落盘"的行，那些行不在文件里，客户端拿
// 它当游标就会以为自己拿到了其实补不回来的内容。未落盘的行仍然会送达，但以 `gap(not_persisted)`
// 明确标出"这段不可回放"。
//
// 🔴 【但 SSE `id:`/cursor 不是一律都可回放——按事件分三类，混用会误判 gap/done】：
//   ① `meta` / `snapshot` / `reset` 的 cursor 是**可回放水位**（committed live sequence）：见上一段，
//      它同时是"实时序列"这一侧续传的唯一起点。
//   ② `gap` 的 `id:`/cursor 是**已确认缺口的边界序号**（`toSeq`）：它显式声明"这段不可回放"
//      （not_persisted / broadcast_lag / reconnect），只用来推进客户端的确认位置，
//      **不承诺能从磁盘补齐**。
//   ③ `done` 的 `liveCursor` 反映**这条流已确认的进度**：`terminal` 时若流里出现过 gap，
//      它可以大于 committed 水位——那些缺口已被显式告知过，客户端不会误以为它们可补齐；
//      `reset` / `eof` 用的是可回放水位（同 ①）。

import { z } from 'zod'
import { jobId, runnerId } from './common.ts'

/** 协议版本只随这个独立端点演进，不修改旧日志端点的事件语义。 */
export const LOG_VIEW_PROTOCOL_VERSION = 1 as const

/** 单次历史/尾部窗口的硬预算；manager 向 runner 固定传入，浏览器不能扩大。 */
export const LOG_VIEW_MAX_LINES = 1_000
export const LOG_VIEW_MAX_BYTES = 512 * 1024

/** follow 实时批次的硬预算；按行数或正文预算先到者封批。 */
export const LOG_VIEW_MAX_BATCH_LINES = 256
export const LOG_VIEW_MAX_BATCH_BYTES = 64 * 1024

/** JSON/SSE 外层膨胀另设预算；不能只看正文预算或数组长度。 */
export const LOG_VIEW_MAX_SNAPSHOT_FRAME_BYTES = 4 * 1024 * 1024
export const LOG_VIEW_MAX_BATCH_FRAME_BYTES = 512 * 1024
export const LOG_VIEW_MAX_CURSOR_BYTES = 4_096
export const LOG_VIEW_MAX_MESSAGE_BYTES = 8 * 1024

export const logViewGeneration = z.string().min(1).max(256)
/** beforeCursor 由 runner 绑定 generation + byte boundary；页面只原样回传，不能自行拼接。
 * 当 hasMore=true（包括空页）时，runner 必须返回比本次更早且严格前进的 cursor。 */
export const logViewCursor = z.string().min(1).max(LOG_VIEW_MAX_CURSOR_BYTES)
export const logViewSeq = z.number().int().positive()

/** schema 的 `.max()` 只能表达字符数；这个 helper 才是 UTF-8 字节预算的实际判据。 */
export function utf8ByteLength(value: string): number {
  return new TextEncoder().encode(value).byteLength
}

function serializedFrameBytes(value: unknown): number {
  // 事件名、id、data 前缀与分隔空行的具体字节由 SSE writer 加上；这里留固定封套余量，
  // 防止正文恰好卡在 JSON 大小边界时把 frame 前缀挤出预算。
  return utf8ByteLength(JSON.stringify(value)) + 128
}

function addFrameBudgetIssue(value: unknown, maxBytes: number, ctx: z.RefinementCtx): void {
  const actual = serializedFrameBytes(value)
  if (actual > maxBytes) {
    ctx.addIssue({
      code: z.ZodIssueCode.custom,
      message: `序列化 SSE frame ${actual} bytes 超过 ${maxBytes} bytes 上限`,
      path: ['lines'],
    })
  }
}

/** key 只用于前端稳定去重/滚动锚点，不携带磁盘路径；同一记录在 snapshot/live 中必须复用。 */
export interface LogViewLine {
  key: string
  text: string
  omitted: boolean
}

export interface LogViewLiveLine extends LogViewLine {
  seq: number
}

const logViewLineShape = z.object({
  key: z.string().min(1).max(512),
  text: z.string().max(LOG_VIEW_MAX_BYTES),
  omitted: z.boolean(),
})

function requiredField<T>(value: T | undefined, field: string): T {
  if (value === undefined) throw new Error(`log-view schema 缺少必填字段: ${field}`)
  return value
}

function refineLine(value: { text: string }, ctx: z.RefinementCtx): void {
  const actual = utf8ByteLength(value.text)
  if (actual > LOG_VIEW_MAX_BYTES) {
    ctx.addIssue({
      code: z.ZodIssueCode.too_big,
      type: 'string',
      maximum: LOG_VIEW_MAX_BYTES,
      inclusive: true,
      message: `单行正文 ${actual} UTF-8 bytes 超过 ${LOG_VIEW_MAX_BYTES} bytes 上限`,
      path: ['text'],
    })
  }
}

export const logViewLine = logViewLineShape.superRefine(refineLine).transform((value): LogViewLine => ({
  key: requiredField(value.key, 'key'),
  text: requiredField(value.text, 'text'),
  omitted: requiredField(value.omitted, 'omitted'),
}))

const logViewLiveLineShape = logViewLineShape.extend({ seq: logViewSeq })
export const logViewLiveLine = logViewLiveLineShape.superRefine(refineLine).transform((value): LogViewLiveLine => ({
  key: requiredField(value.key, 'key'),
  text: requiredField(value.text, 'text'),
  omitted: requiredField(value.omitted, 'omitted'),
  seq: requiredField(value.seq, 'seq'),
}))

const logViewHistoryWatermark = z
  .object({
    beforeCursor: logViewCursor.nullable(),
    hasMore: z.boolean(),
  })
  .superRefine((value, ctx) => {
    if (value.hasMore && value.beforeCursor === null) {
      ctx.addIssue({
        code: z.ZodIssueCode.custom,
        message: 'hasMore=true 时 beforeCursor 必须非空，空页也必须能推进游标',
        path: ['beforeCursor'],
      })
    }
  })

/** `meta` 的可回放水位（committed live sequence）——live 流的续传起点，也是 `meta` 这条
 * 事件的 SSE `id:` 来源（gap/done 的 id 语义不同，见文件头那三类）。
 * 必须与 `snapshot.lastSeq`/`liveCursor` 报**同一个数**：同一个字段名在一个事件里指可回放位置、
 * 在另一个事件里指写入位置，客户端按其中任一解读都会错位。 */
const logViewLiveWatermark = z.object({
  lastSeq: z.number().int().nonnegative(),
  /** 与 SSE `id:` 相同的 opaque cursor；其内部绑定 generation + 可回放水位 lastSeq，但不由 Web 解码。 */
  cursor: logViewCursor.nullable(),
})

const logViewRetention = z.object({
  available: z.boolean(),
  truncated: z.boolean(),
})

function lineBodyBytes(lines: readonly { text: string }[]): number {
  return lines.reduce((total, line) => total + utf8ByteLength(line.text), 0)
}

/** follow 建连的第一帧：描述代际、历史水位，以及 `snapshot` 覆盖到的**可回放**实时水位
 * （`live` 与 `snapshot.lastSeq`/`liveCursor` 必须是同一个数）。 */
export const logViewMetaEvent = z
  .object({
    jobId,
    protocolVersion: z.literal(LOG_VIEW_PROTOCOL_VERSION),
    generation: logViewGeneration,
    history: logViewHistoryWatermark,
    live: logViewLiveWatermark,
    retention: logViewRetention,
  })
  .superRefine((value, ctx) => addFrameBudgetIssue(value, LOG_VIEW_MAX_BATCH_FRAME_BYTES, ctx))
export type LogViewMetaEvent = z.infer<typeof logViewMetaEvent>

/** 尾部或 beforeCursor 历史页；正文最多 1000 行/512 KiB，且序列化 frame 另有上限。 */
export const logViewSnapshotEvent = z
  .object({
    jobId,
    generation: logViewGeneration,
    lines: z.array(logViewLine).max(LOG_VIEW_MAX_LINES),
    beforeCursor: logViewCursor.nullable(),
    hasMoreBefore: z.boolean(),
    /** 快照覆盖到的**可回放水位**（committed live sequence），与 `meta.live.lastSeq` 同一个数。 */
    lastSeq: z.number().int().nonnegative(),
    /** follow 时等于 `meta.live.cursor`，并与 SSE `id:` 对齐；非 follow 可为 null。 */
    liveCursor: logViewCursor.nullable(),
  })
  .superRefine((value, ctx) => {
    if (value.hasMoreBefore && value.beforeCursor === null) {
      ctx.addIssue({
        code: z.ZodIssueCode.custom,
        message: 'hasMoreBefore=true 时 beforeCursor 必须非空，空页也必须能推进游标',
        path: ['beforeCursor'],
      })
    }
    const bodyBytes = lineBodyBytes(value.lines)
    if (bodyBytes > LOG_VIEW_MAX_BYTES) {
      ctx.addIssue({
        code: z.ZodIssueCode.custom,
        message: `snapshot 正文 ${bodyBytes} UTF-8 bytes 超过 ${LOG_VIEW_MAX_BYTES} bytes 上限`,
        path: ['lines'],
      })
    }
    addFrameBudgetIssue(value, LOG_VIEW_MAX_SNAPSHOT_FRAME_BYTES, ctx)
  })
export type LogViewSnapshotEvent = z.infer<typeof logViewSnapshotEvent>

/** follow 快照之后的实时批次；每条记录带自己的 seq（可回放水位坐标系），cursor 与 SSE `id:` 对齐。
 * 只有已落盘的行会进 batch——未落盘的行以 `gap(not_persisted)` 显式报出，不在这里冒充可补齐。 */
export const logViewBatchEvent = z
  .object({
    jobId,
    generation: logViewGeneration,
    fromSeq: logViewSeq,
    toSeq: logViewSeq,
    lines: z.array(logViewLiveLine).min(1).max(LOG_VIEW_MAX_BATCH_LINES),
    /** opaque cursor；重连时作为 `Last-Event-ID` 原样发送。 */
    cursor: logViewCursor,
  })
  .superRefine((value, ctx) => {
    const bodyBytes = lineBodyBytes(value.lines)
    if (bodyBytes > LOG_VIEW_MAX_BATCH_BYTES) {
      ctx.addIssue({
        code: z.ZodIssueCode.custom,
        message: `batch 正文 ${bodyBytes} UTF-8 bytes 超过 ${LOG_VIEW_MAX_BATCH_BYTES} bytes 上限`,
        path: ['lines'],
      })
    }
    const firstSeq = value.lines[0]?.seq
    const lastSeq = value.lines[value.lines.length - 1]?.seq
    if (firstSeq !== value.fromSeq || lastSeq !== value.toSeq || value.toSeq - value.fromSeq + 1 !== value.lines.length) {
      ctx.addIssue({
        code: z.ZodIssueCode.custom,
        message: 'batch 的 fromSeq/toSeq 必须与 lines 连续覆盖的 seq 完全一致',
        path: ['lines'],
      })
    }
    addFrameBudgetIssue(value, LOG_VIEW_MAX_BATCH_FRAME_BYTES, ctx)
  })
export type LogViewBatchEvent = z.infer<typeof logViewBatchEvent>

export const logViewGapReason = z.enum(['broadcast_lag', 'not_persisted', 'reconnect'])
export type LogViewGapReason = z.infer<typeof logViewGapReason>

export interface LogViewGapEvent {
  jobId: string
  generation: string
  fromSeq: number
  toSeq: number
  reason: LogViewGapReason
}

/** 实时广播无法在有界预算内补齐时显式报告缺口，不得静默跳过。
 * 它的 SSE `id:`/cursor 是**已确认缺口的边界序号**（`toSeq`），只用于推进客户端确认位置，
 * **不是**可回放水位（见文件头 ②）：缺口本身没有可补齐的来源，这一点必须靠具名 reason 显式说出来。 */
export const logViewGapEvent = z.object({
  jobId,
  generation: logViewGeneration,
  fromSeq: logViewSeq,
  toSeq: logViewSeq,
  reason: logViewGapReason,
}).transform((value): LogViewGapEvent => ({
  jobId: requiredField(value.jobId, 'jobId'),
  generation: requiredField(value.generation, 'generation'),
  fromSeq: requiredField(value.fromSeq, 'fromSeq'),
  toSeq: requiredField(value.toSeq, 'toSeq'),
  reason: requiredField(value.reason, 'reason'),
}))

/** reset 的具名原因。**当前 runner 会发射全部四个成员**：`file_replaced` / `generation_changed` /
 * `history_unavailable`，以及 `cursor_expired`——后者是本次新增的行为：**只剩 sidecar 时**
 * （终态表淘汰 / runner 重启，live 水位未知 ⇒ 重建水位恒为 0）收到**同代**的 `Last-Event-ID`
 * 不再判 400，而是明确要求客户端重取窗口。理由是 EventSource 每次重连都会自动带上 last event id，
 * 把合法续传判 400 会让日志窗口静默停在原处。
 * ⚠️ 语义分工：`cursor_expired` = "你的游标不可用了，按本事件重取"；水位**已知**时超越上界仍是
 * 400（那是真正的非法/未来游标，客户端应视为请求错误而不是重取信号）。
 * ⚠️ **`cursor_expired` 的 cursor 口径：`beforeCursor` 与 `liveCursor` 都是 `null`。** 该分支
 * 的前提就是 live 水位未知（只剩 sidecar ⇒ 合成水位 committed=0），所以这里**发布不出任何可续传
 * 位置**——客户端不能拿它的 cursor 做续传或换算，必须整段重取窗口（与 `file_replaced` 的 cursor
 * 口径相同：都是"丢弃旧的、按本事件重来"）。 */
export const logViewResetReason = z.enum(['cursor_expired', 'file_replaced', 'generation_changed', 'history_unavailable'])
export type LogViewResetReason = z.infer<typeof logViewResetReason>

/** 文件代际替换或历史游标失效时显式要求前端重置窗口并重新取尾部。
 * cursor 语义同文件头 ①（可回放水位）；即便如此，客户端收到 reset 也应丢弃旧游标按本事件重取，
 * 不能拿旧游标继续续传。
 * `file_replaced` 用的是**新代际的初始可回放水位**（当前实现是 0 ⇒ `beforeCursor` 与 `liveCursor`
 * 都是 `null`，随后紧跟一条 `done(reason=reset)`）：它表达的是"旧代际的游标一个都不能再用"，
 * 客户端必须整段抛弃旧 cursor，而不是拿它做任何换算或续传。 */
export const logViewResetEvent = z.object({
  jobId,
  generation: logViewGeneration,
  reason: logViewResetReason,
  beforeCursor: logViewCursor.nullable(),
  liveCursor: logViewCursor.nullable(),
})
export type LogViewResetEvent = z.infer<typeof logViewResetEvent>

/** `done` 的具名原因。**当前 runner 只发射 `terminal` / `eof` / `reset`（源码实测）；`canceled`
 * 是保留成员，尚未发射**——撤销当前发生在 manager/客户端侧（流被直接关闭），所以合同保留它、
 * 但不要求客户端必须能观察到它，也不能把"收到 canceled"当成判断撤销的唯一依据。 */
export const logViewDoneReason = z.enum(['eof', 'terminal', 'canceled', 'reset'])
export type LogViewDoneReason = z.infer<typeof logViewDoneReason>

/** runner HTTP 非 2xx 时的机器可判 body；旧 runner 未知路由通常没有这个 code。 */
export const logViewRunnerErrorCode = z.enum([
  'LOG_VIEW_UNSUPPORTED',
  'LOGS_NOT_STARTED',
  'LOGS_NEVER_PRODUCED',
  'LOGS_GONE',
])
const logViewMessage = z
  .string()
  .min(1)
  .max(LOG_VIEW_MAX_MESSAGE_BYTES)
  .superRefine((value, ctx) => {
    const actual = utf8ByteLength(value)
    if (actual > LOG_VIEW_MAX_MESSAGE_BYTES) {
      ctx.addIssue({
        code: z.ZodIssueCode.custom,
        message: `message ${actual} UTF-8 bytes 超过 ${LOG_VIEW_MAX_MESSAGE_BYTES} bytes 上限`,
      })
    }
  })

export const logViewRunnerError = z.object({
  code: logViewRunnerErrorCode,
  message: logViewMessage.optional(),
})
export type LogViewRunnerError = z.infer<typeof logViewRunnerError>

/** 流结束（终态 / 历史 EOF / 代际重置；`canceled` 见 `logViewDoneReason` 的保留说明）。
 * `liveCursor` 是**这条流已确认的进度**：`terminal` 时若流里出现过 `gap`，它可以大于 committed
 * 水位（缺口已被显式告知）；`reset` / `eof` 用的是可回放水位。见文件头 ③——不要一律当成可回放水位。 */
export const logViewDoneEvent = z.object({
  jobId,
  generation: logViewGeneration,
  reason: logViewDoneReason,
  liveCursor: logViewCursor.nullable(),
})
export type LogViewDoneEvent = z.infer<typeof logViewDoneEvent>

export const logViewUnavailableReason = z.enum([
  'upgrade_required',
  'runner_unreachable',
  'request_failed',
  'not_started',
  'never_produced',
  'gone',
])
export type LogViewUnavailableReason = z.infer<typeof logViewUnavailableReason>

/** 新接口不可用时的具名事件；旧 runner 不得被伪装成空日志或旧全量流。 */
export const logViewUnavailableEvent = z.object({
  jobId,
  runnerId,
  reason: logViewUnavailableReason,
  retryable: z.boolean(),
  message: logViewMessage,
})
export type LogViewUnavailableEvent = z.infer<typeof logViewUnavailableEvent>

export const logViewEventSchemas = {
  meta: logViewMetaEvent,
  snapshot: logViewSnapshotEvent,
  batch: logViewBatchEvent,
  gap: logViewGapEvent,
  reset: logViewResetEvent,
  done: logViewDoneEvent,
  unavailable: logViewUnavailableEvent,
} as const

export type LogViewEventName = keyof typeof logViewEventSchemas

/** manager → runner 的受限查询参数；内部固定预算，不能由 Web 端放大。 */
export const logViewQuery = z.object({
  follow: z.enum(['0', '1']).default('1'),
  before: logViewCursor.optional(),
  limitLines: z.literal(LOG_VIEW_MAX_LINES),
  maxBytes: z.literal(LOG_VIEW_MAX_BYTES),
})
export type LogViewQuery = z.infer<typeof logViewQuery>
