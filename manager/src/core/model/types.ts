// manager/src/core/model/types.ts
//
// job 状态机的纯数据模型。这里没有数据库、没有 HTTP、没有系统时钟——
// 只有「给定当前状态 + 一个事件，算出下一个状态」需要的最小数据结构。
//
// 权威依据：docs/manager/01-数据模型.md（状态机全图、11 个状态）、
// docs/manager/03-调度与租约.md（allocate/提升/expireStale/心跳对账/取消 fence 的具体逻辑）。

import { z } from 'zod'
import { allocationReason, jobErrorCode, jobStatus, syncMode, terminalJobStatuses } from '../../../schema/common.ts'

export type JobId = string
export type RunnerId = string
/** 历史兼容类型；当前 job/workspace 归属使用 ProjectId，不再有 device 维度。 */
export type DeviceId = string
export type ProjectId = string
export type ReservationId = string
export type ExecutionId = string

/** 11 个状态，与 manager/01「Job 状态机」一一对应，顺序即状态图从起点到终态的大致顺序。
 *  从 schema/common.ts::jobStatus（zod 单一真相源）的 `.options` 派生——有序数组、字面量类型保住，
 *  不手写 `as const`（否则状态机漏同步一个状态会破坏 job 流转，iroh-auditor 第四轮复核）。 */
export const JOB_STATUSES = jobStatus.options
export type JobStatus = (typeof JOB_STATUSES)[number]

/** 终态集合——从 schema/common.ts::terminalJobStatuses 派生（与 JobStatus 同一原则）。 */
export const TERMINAL_STATUSES: ReadonlySet<JobStatus> = new Set(terminalJobStatuses)

/** 占 runner 槽位的状态集合（manager/01：waiting 不占，其余非终态都占）。 */
export const SLOT_OCCUPYING_STATUSES: ReadonlySet<JobStatus> = new Set([
  'leased',
  'syncing',
  'ready',
  'queued',
  'assigned',
  'running',
])

/** 视作「同 project 活跃 job」的状态集合——调度互斥用（manager/03 allocate 里的 findActiveJob）。
 *  身份模型改造（决策 2）：互斥维度从旧 (device,project) 收敛为 project（多机共享单一构建管道）；
 * projectId 的跨租户隔离由调用方 selector 保证。 */
export const ACTIVE_JOB_STATUSES: ReadonlySet<JobStatus> = SLOT_OCCUPYING_STATUSES

/** 同 project 排队策略（身份模型改造：onConflict 已删除，queue 成为无容量时的隐式默认；替换改由 replaceJobId 显式指定）。 */

/** job.errorCode 命名空间——与协议里 HTTP 错误响应的 code 是不同命名空间，不要混用（见 T1 forge-proto/src/semantics.rs 的同名注释）。
 *  从 schema/common.ts::jobErrorCode（zod 单一真相源）派生，不手写 union——否则新增错误码漏改一边会变成运行时 panic（iroh-auditor 第三轮复核）。 */
export type JobErrorCode = z.infer<typeof jobErrorCode>

export interface AllocationStats {
  sticky: boolean
  coldStart: boolean
  candidateCount: number
  /** 调度可观测性（2026-08-28）：当时的首选 runner——即使没选中它也记录。从 schema/common.ts
   *  的 allocationStats（zod 单一真相源）派生；可选 = 兼容 DB 旧行与旧协议对端。 */
  preferredRunnerId?: string | null
  /** 为什么派这台——枚举值语义见 schema/common.ts allocationReason 的注释。 */
  allocationReason?: z.infer<typeof allocationReason> | null
}

export interface SyncStats {
  /** 同步模式——从 schema/common.ts::syncMode 派生（与 JobStatus 同一原则）。 */
  mode: z.infer<typeof syncMode>
  bytes: number
  files: number
  gitBundleBytes?: number
}

export interface ExecutionStats {
  imageBuilt: boolean
  durationMs: number
  logWatchHits?: number
}

export interface ArtifactResultItem {
  index: number
  name: string
  relativePath: string
  size: number
  sha256: string
}

/**
 * 取消是从哪个入口发起的。**`actor` 在事件上是必填的**——可选会让"忘了传"和"确实没有发起方"
 * 长得一模一样，而后者不存在（每一次取消都有人发起）。
 */
export type CanceledByKind = 'project-token' | 'admin-session' | 'replace'

/** 取消发起方：入口 + 身份。身份可为 null（比如没有 name 的管理会话），入口永远有。 */
export interface CancelActor {
  kind: CanceledByKind
  id: string | null
}

export interface Job {
  id: JobId
  projectId: ProjectId
  project: string
  workspaceTag: string | null
  runnerId: RunnerId | null
  status: JobStatus
  // 决策 4：展示用元数据，永不参与鉴权/调度/workspace 定位。
  clientEndpointId: string | null
  submittedByHostname: string | null
  transport: 'iroh' | 'http' | null

  // 时间线（manager/01：相邻戳相减 = 页面的耗时分段）
  createdAt: number
  promotedAt: number | null
  readyAt: number | null
  assignedAt: number | null
  startedAt: number | null
  finishedAt: number | null

  // 租约（覆盖 leased/syncing）
  leaseExpiresAt: number | null

  // reservation：这里直接是 job 行上的两列（manager/01 的 5 张表没有独立 reservations 表），
  // 由 RegisterReservation 事件（对应 runner → manager 的 `/v1/reservations/verify`）写入，
  // Ready 事件必须与这两个字段精确匹配（不变量 2）。
  reservationId: ReservationId | null
  reservedVersion: number | null

  // 执行期 fencing（B5）
  runnerEpoch: number | null
  executionId: ExecutionId | null
  uncertainSince: number | null

  // 取消（MAJOR 1）
  cancelRequestedAt: number | null
  cancelAckAt: number | null
  /** 取消发起方（迁移 0017）。三条路径都写：Cancel / ForceRelease / cancelForReplace。 */
  canceledByKind: CanceledByKind | null
  canceledBy: string | null
  cancelFenced: boolean

  // 结果
  error: string | null
  errorCode: JobErrorCode | null
  artifacts: ArtifactResultItem[]

  // 幂等对比用：终态时对内容做的指纹，用来区分「完全相同的重复上报」与「内容不同的重复上报」
  // （manager/02：前者幂等 200，后者 409 ALREADY_TERMINAL）。真实实现可能用更严谨的哈希，
  // 模型测试只要求「相同输入产生相同指纹」这一条性质。
  resultFingerprint: string | null

  // 三段 stats，各自唯一填写方
  allocationStats: AllocationStats | null
  syncStats: SyncStats | null
  executionStats: ExecutionStats | null

  // #74：这次构建需要的 runner 能力集合（能力名数组）。由 lib/capabilities.ts 从 job config
  // 派生，在 Submit 时随事件传入；调度时 picker 只把 job 派给「已报能力 ⊇ 所需能力」的 runner。
  // 不单独落库（能从 config 重新推导），但状态机需要它做提升（onJobTerminal）时的能力过滤。
  requiredCapabilities: string[]

  // docs/design/26 准则 3（2026-09-06）：这次构建要归哪类 runner 执行——由 lib/tags.ts 从
  // job.config.tags 派生，在 Submit 时随事件传入；调度时 picker 只把 job 派给
  // 「已有 tags ⊇ job 所需 tags」的 runner。跟 requiredCapabilities 是**同一个形状、不同的
  // 维度**：capabilities 是「协议能力协商」（当前只有 relay 一项，runner 自己上报），
  // tags 是「归属标记」（人配置的，runner 自己不能声称拥有它没被配置的 tag）。
  // 🔴 2026-09-08 语义收紧：空数组不再是"任何 runner 都能接"，只匹配同样没有配置 tags
  // 的 runner——原因与判据见 `lib/tags.ts::runnerSatisfiesJobTags` 的文档注释，这里不重复。
  tags: string[]
}

export interface Runner {
  id: RunnerId
  epoch: number
  maxConcurrent: number
  /** 模型测试直接给定 online——真实实现里由 lastHeartbeatAt 推导，推导逻辑不是状态机的职责。 */
  online: boolean
  /**
   * #76：当前 manager 对这台 runner 的控制面协议判据是否为 compatible。真实值由
   * model-bridge 读取 #58 持久化的 digest/revision/min-peer 后即时计算；模型不直接依赖 HTTP
   * header 或 SQLite。observe picker 忽略它，enforce picker 只从 true 的 runner 中选择。
   */
  protocolCompatible: boolean
  /**
   * 磁盘空闲百分比（T6 / docs/design/32 §4.3）。
   *
   * 🔴 **只有真实 Observed 的读数才是一个数字；未观测 / 旧失败哨兵（`total=0`）/ 陈旧一律 `null`。**
   * 这里刻意不编默认值（曾经是 `?? 100`）：磁盘下游挂着会删数据的低水位回收，
   * 把"测不出"当成"很空"既是排序错误也是数据丢失风险。消费方必须显式处理 `null`
   * （picker 的 tiebreak 把 null 排到最后，不当"最空"）。
   */
  diskFreePct: number | null
  // 【合并记录】main 09-09（`2f01414`）独立把本字段改成 `number | null`，注释为"最近一次可用
  // 磁盘观测；NULL 表示尚未观测或观测失败"。两边**类型与默认值结论一致**，差异只在如何判定
  // 这个 null（main 只看 total、无陈旧判断）；本次合并采用四态实现，是本注释语义的超集。
  /** runner 的静态逻辑核数；telemetry 未完整可用时为 null，不把缺失伪装成 0。 */
  logicalCores: number | null
  /** runner 的同源总内存字节数；telemetry 未完整可用时为 null。 */
  totalMemoryBytes: number | null
  /** logicalCores × (1 - cpu.busy_ratio)，四条 telemetry 未全部 ok 时为 null。 */
  idleCpuCapacity: number | null
  /** totalMemoryBytes × memory.available_ratio，四条 telemetry 未全部 ok 时为 null。 */
  idleMemoryBytes: number | null
  lastHeartbeatAt: number | null
  /**
   * #74：runner 在 header `X-Forge-Runner-Capabilities` 自报的实现能力集合（能力名数组）。
   * 与 protocolCompatible 是独立维度——缺能力 ≠ 协议不兼容，只影响「需要该能力的 job 不派给它」。
   * 真实值由 model-bridge 读 runners.runnerCapabilities 列填充；新注册、尚未上报能力的 runner 为空数组。
   */
  capabilities: string[]
  /** Docker v1 与 native v2 的内部调度隔离；不属于 v1 JobSpec wire。 */
  executorKind: 'docker' | 'native'
  /**
   * docs/design/26 准则 3：这台机器归谁用——配机器的人在注册/心跳时显式声明，manager 只做
   * 子集匹配，不检测、不验证这台机器是否真的具备对应能力。跟 `capabilities`（runner 自己
   * 上报的协议能力，当前只有 relay 一项）是不同维度，不要合并成一个字段——那两个字段一个
   * 是"人配置的归属声明"、一个是"机器自己上报的协议事实"，混在一起会让"谁负责保证准确性"
   * 变得模糊。真实值由 model-bridge 读 runners.tags 列填充；新注册、未声明 tags 的 runner
   * 为空数组（对任何 job.tags 为空的提交都能接，历史 5 台 docker runner 因此不受影响）。
   */
  tags: string[]
}

export interface JobResult {
  status: 'succeeded' | 'failed' | 'canceled'
  artifacts: ArtifactResultItem[]
  error: string | null
  errorCode: JobErrorCode | null
  executionStats: ExecutionStats
}

// ─────────────────────────────────────────────
// 领域事件（对外可观测的效果，对应 SSE 事件表）
// ─────────────────────────────────────────────

export type DomainEvent =
  | { type: 'allocated'; jobId: JobId; runnerId: RunnerId; leaseUntil: number }
  | { type: 'status'; jobId: JobId; status: JobStatus; errorCode?: JobErrorCode | null }
  | {
      type: 'queue'
      jobId: JobId
      workspaceQueuePosition: number | null
      runnerQueuePosition: number | null
    }
  | { type: 'uncertain'; jobId: JobId; uncertainSince: number }
  | { type: 'done'; jobId: JobId; status: JobStatus; errorCode?: JobErrorCode | null }

// ─────────────────────────────────────────────
// 输入事件
// ─────────────────────────────────────────────

export type Event =
  | { type: 'Submit'; jobId: JobId; projectId: ProjectId; project: string; workspaceTag?: string | null; requiredCapabilities?: string[]; tags?: string[]; clientEndpointId?: string | null; submittedByHostname?: string | null; transport?: 'iroh' | 'http' | null; replaceJobId?: JobId | null }
  | { type: 'RenewLease'; jobId: JobId }
  | {
      type: 'RegisterReservation'
      jobId: JobId
      runnerId: RunnerId
      reservationId: ReservationId
      manifestVersion: number
    }
  | {
      type: 'Ready'
      jobId: JobId
      reservationId: ReservationId
      manifestVersion: number
      syncStats: SyncStats
    }
  | { type: 'Assign'; runnerId: RunnerId; executionId: ExecutionId }
  | { type: 'RunnerStatus'; jobId: JobId; executionId: ExecutionId; status: 'running' }
  | { type: 'RunnerResult'; jobId: JobId; executionId: ExecutionId; result: JobResult }
  | {
      type: 'Heartbeat'
      runnerId: RunnerId
      epoch: number
      activeJobs: { jobId: JobId; executionId: ExecutionId }[]
    }
  | { type: 'Cancel'; jobId: JobId; actor: CancelActor }
  | { type: 'ForceRelease'; jobId: JobId; actor: CancelActor }
  | { type: 'RegisterRunner'; runnerId: RunnerId; epoch: number; maxConcurrent: number }
  | { type: 'AdvanceTime'; to: number }

// ─────────────────────────────────────────────
// 模型与结果
// ─────────────────────────────────────────────

export interface Model {
  now: number
  jobs: Map<JobId, Job>
  /**
   * Picker-only global slot view：一次 `loadModelSlice` 产生的快照，`reduce()` 内不刷新，
   * 下一次 route 事件重新从 DB load。它不进入 `jobs`，所以不会被 reducer 的惰性检查/终态
   * 收尾遍历；picker 先按快照建 Map，再用当前 `model.jobs` 中的占槽 job 覆盖、非占槽 job
   * 删除。`withJob`/`cloneModel` 是唯一状态写入口，因此本次 transition 变过的 job 必在
   * `model.jobs`；若未来出现绕过这两个入口改 job 的路径，这条安全论证就失效，必须重新审视。
   * 纯模型测试省略该字段时，picker 回退到 `jobs`，保持原有调用形态。
   *
   * 该字段在运行时仍保留在完整 Model 对象上；`ReducerModel` 只提供编译期隔离，防止正常
   * TypeScript 代码直接读取它，不是运行时 sandbox。`any` 或动态属性访问仍可绕过这层约束。
   */
  slotHolders?: readonly Job[]
  runners: Map<RunnerId, Runner>
  emitted: DomainEvent[]
}

/**
 * Reducer 的输入视图在类型层不暴露 picker-only 的 slotHolders，防止普通 TypeScript 代码误读。
 * 运行时对象仍可能带有该属性；需要防御不受信任代码时必须显式剥离对象，而不能依赖 Omit。
 */
export type ReducerModel = Omit<Model, 'slotHolders'>

export type TransitionKind = 'accepted' | 'rejected' | 'stale' | 'idempotent' | 'empty'

export interface TransitionResult {
  kind: TransitionKind
  /** kind='accepted'|'idempotent' 时恒为 true；'empty' 也算广义接受（204 no-op，不是协议错误）。 */
  accepted: boolean
  /** 仅 rejected/stale 时有意义；stale 也可能不带 code（表示"直接丢弃"）。 */
  code?: string
  /** accepted/idempotent/empty：新模型（idempotent/empty 时其实与输入相同引用）；
   *  rejected/stale：必须是输入的同一个 model 引用，调用方可以直接 `toEqual`/`toBe` 断言未被修改。 */
  model: Model
  jobId?: JobId
}

export function isTerminal(status: JobStatus): boolean {
  return TERMINAL_STATUSES.has(status)
}
