// manager/src/db/model-bridge.ts
//
// 纯函数状态机（manager/src/core/model/）与 SQLite 的接线层。这是 T5 的核心交付。
//
// ═══════════════════════════════════════════════════════════════════════════
// 接线方案：Scoped Slice + 引用差分（不是团队里讨论的"整体落盘"或"effects 驱动"任何一个，
// 是介于两者之间、结合了双方优点的第三条路）
// ═══════════════════════════════════════════════════════════════════════════
//
// 【背景】reduce(model, event) 是纯函数：`Model.jobs`/`Model.runners` 是不可变的 Map——
// reducer.ts 内部从不原地修改，每次变更都走 cloneModel()（浅拷贝两个 Map）再 `.set()`。
// 这意味着：**没被这次 transition 碰到的 job/runner，在返回的新 Model 里和输入 Model 里
// 是完全同一个对象引用**。这条性质不是这里新加的，是 T4 状态机本来就有的（不变量 10 的基础）。
//
// 【由此推出的接线方案】
//   1. 每次处理一个事件前，只从 DB 加载"这个事件可能读/写到的最小实体集合"（下面的
//      `Selector`），拼成一个 ephemeral `Model`——不是整个数据库，是一个小 slice。
//   2. 调 reduce(slice, event)。
//   3. 用**引用比较**（`!==`）逐个 diff 返回的新 slice 与旧 slice：变了的 job/runner
//      整行重写（不是拼字段级 UPDATE，是"读 Model 里的当前完整状态，整行 upsert"）。
//   4. 整个过程包在一个 SQLite 事务里（BEGIN IMMEDIATE，better-sqlite3 的 `.transaction()`
//      默认语义）。
//
// 【为什么不是"整体落盘"】：那个方案的代价是"job 多了之后成本明显"——因为要么每次全量写，
// 要么要 diff *全部* job。这里 diff 的对象是 slice，不是全库；slice 天生就小
// （一次 transition 触碰的实体：目标 job 本身 + 至多一个被提升的 waiting job + 至多一个
// runner，见下面 `touchedJobIds`/`touchedRunnerIds` 的注释），所以“diff 成本随 job 总数增长”
// 这条顾虑不成立——diff 成本只随 *slice 大小* 增长，而 slice 大小是由 Selector 精确控制的常数量级。
//
// 【为什么不是纯粹的"effects 驱动"】：那个方案要求 reducer 把"该写什么"显式描述出来
// （`{type:'upsert', table:'jobs', fields:{...}}` 这类），风险是 effects 描述必须覆盖
// 状态变化的每一个角落，漏一条就是静默的数据不一致——这正是要极力避免的那种"新的漂移面"。
// 这里换了个更安全的做法：**不描述"改了什么字段"，只标记"这个实体整体需要重新落盘"，
// 落盘时永远整行写、永远从 Model 的当前完整状态读**。这样"漏描述某个字段"这类 bug
// 根本不存在——因为压根不存在字段级描述这一步。
//
// 【引用比较为什么足够精确】：reduce() 对"没碰的实体"保证引用相等（不是"看起来一样"，
// 是字面上同一个对象）——这是纯函数+不可变数据结构的直接推论，不是假设。
//
// ═══════════════════════════════════════════════════════════════════════════
// Model 与 DB 行之间的一个关键不对称，以及为什么这样设计是对的
// ═══════════════════════════════════════════════════════════════════════════
//
// `core/model/types.ts` 的 `Job`/`Runner` 只包含"状态机会读/写的字段"——这是 T4 刻意的范围
// 收窄（状态机测的是状态怎么迁移，不是任务内容本身）。但 manager/01 的 jobs/runners 表还有
// **状态机从不触碰的"内容"列**：jobs 的 command/artifacts/imageTag/config/syncRulesHash/
// jobSecret/jobSecretExpiresAt（提交时一次写死，之后不再变）；runners 的
// name/hostname/httpUrl/labels/workspaceRoot/diskTotal/state（注册与管理页维护，状态机
// 不改）。
//
// 结论：**新建实体需要状态机 Model 之外的内容**（Submit 事件里没有 command/config 这些字段，
// RegisterRunner 事件里没有 name/httpUrl 这些字段）——这是真实存在的留白，T5 的选择是把它
// 交给调用方在"创建时"额外提供（`NewJobContent`/`NewRunnerContent`），而不是改 T4 已经
// 冻结评审过的 Event 类型去塞进这些字段。**更新已有实体**则完全由状态机的 Model 驱动，
// 内容列不受影响（对 job 是整行覆盖状态机拥有的列集合；对 runner 是只 UPDATE
// epoch/lastHeartbeatAt 两列，因为 Model.Runner 没有 state/name 等字段的权威值，
// 覆盖过去反而会把管理页/注册时写的东西冲掉）。

import { and, eq, inArray, sql } from 'drizzle-orm'
import { HEARTBEAT_OFFLINE_MS, createModel, resultFingerprint } from '../core/model/reducer.ts'
import { runnerProtocolStatus } from '../lib/protocol.ts'
import { requiredCapabilities } from '../lib/capabilities.ts'
import { jobTagsFromConfig } from '../lib/tags.ts'
import { normalizeStoredDisk, observedFreePct } from '../lib/disk-observation.ts'
import { isRunnerInDeployGrace } from '../lib/runner-grace.ts'
import type { JobEventBus } from '../lib/job-event-bus.ts'
import type { TelemetrySampleStore, StoredTelemetrySample } from '../lib/telemetry-sample-store.ts'
import { CURRENT_PLAN_INSTANCES } from '../routes/runner-telemetry.ts'
import { SLOT_OCCUPYING_STATUSES } from '../core/model/types.ts'
import type { Job, JobId, Model, Runner, RunnerId, TransitionResult } from '../core/model/types.ts'
import type { Db } from './client.ts'

/** `db.transaction((tx) => ...)` 里那个 `tx` 的真实类型——drizzle 的事务句柄跟 `Db` 结构上
 *  很像（同一套 query builder）但不是同一个类型（少一个 `$client` 字段），`postWrite` 拿到的
 *  必须是这个，不是外层的 `Db`，否则会在类型层面允许调用方错误地在回调里另开一个事务。 */
type Tx = Parameters<Parameters<Db['transaction']>[0]>[0]
import { jobs as jobsTable, projects, runners as runnersTable } from './schema.ts'
import type { ArtifactResultItem } from '../../schema/entities.ts'

// ─────────────────────────────────────────────
// Selector：每种事件需要的最小 slice
// ─────────────────────────────────────────────
//
// 【隐含契约，reviewer 复审 T5 时用真实 :memory: DB 复现过违反它的后果】
//
// Scoped Slice 方案的正确性依赖一条没有写在类型系统里的契约：
//
//   > 每个 Selector 必须加载"这个事件在 reduce() 里可能读到或写到的全部实体"——
//   > 不只是事件字段直接点名的那个实体，还包括**副作用会波及的实体**。
//
// 这条契约漏了不会报错、不会崩溃，只会**静默地少做一件事**——跟"引用差分"依赖的那条
// 契约（"没被 touch 的实体必须保持同一个对象引用"）正好是一体两面：一个防的是"改了对象却
// 复用引用"（persistTransition 侧会静默漏写），一个防的是"该加载的没加载"（loadModelSlice
// 侧会让 reduce() 在一个不完整的世界里做决定）。**两者都是静默的**，都不会在类型检查或
// 单元测试之外的任何地方报警——本文件的两个真实 bug 都是这条契约被违反的例子：
//
//   1. `byRunnerId` 不加载活跃 job 所属 (projectId,project) 的 waiting 同伴——Heartbeat/
//      RUNNER_RESTARTED 触发 onJobTerminal 的提升逻辑时，slice 里根本没有 waiting 候选可选，
//      排队的构建无声卡死（下面 loadRunnerJobsAndTheirWaitingPeers 的注释有细节）。
//   2. `byDeviceProject`/`byJobId` 原来按"job 引用到的 runnerId"这个按需子集加载 runner 表——
//      对 `defaultPickRunner` 来说这个子集几乎总是不够：它要从**全量在线 runner**里选出
//      "最闲的那台"，一个全新 (projectId,project) 首次提交时按需子集是空集，会把明明有闲置
//      runner 的请求错判成 NO_RUNNER。修法是 runner 表不再按 selector 裁剪、每次整体加载
//      （见 loadModelSlice 里的注释）。
//
// 加新 Selector 或新事件类型时，请重新走一遍这个检查清单：
//
//   对每个 Selector，列出会用它加载 slice 的事件类型 → 对每个事件问一句：
//   reduce() 处理它时可能读/写哪些实体？这个 Selector 全都加载了吗？
//   ——特别是**副作用会波及的实体**（onJobTerminal 的提升、pickRunner 的候选搜索，
//   都不是事件字段直接点名的，容易漏）。
//
// 下面每个 Selector 各自的保证：
//
//   - `all`：job/runner 两张表全量加载，天然满足契约（冷启动重建 / 测试用，不是正常请求路径）。
//   - `byJobId`：目标 job + 它所属 (projectId,project) 的全部 waiting 同伴（供该 job 终态时的
//     提升逻辑用）。用于 RenewLease/RegisterReservation/Ready/RunnerStatus/RunnerResult/
//     Cancel/ForceRelease——这些事件只锚定一个 job，所以只有一组 (projectId,project) 需要覆盖。
//   - `byProject`（旧函数名 `byDeviceProject`）：该 (projectId,project) 下的全部 job（不筛状态，天然包含 waiting）
//     **加上全库所有占槽 job**（任意 projectId/project）。用于 Submit。后半截不是冗余：
//     pickRunner 判断 runner 忙闲要数"这台上有几个占槽 job"，只加载自己这组的话，别的
//     project 占着的槽位看不见，每台 runner 看起来都空闲 ⇒ 多 project 并发时全挤到同一台
//     （#38 真实复现）。条数以 Σ(maxConcurrent) 为界，不随 job 历史增长。
//   - `byRunnerId`：该 runner 上的全部占槽 job（**leased/syncing** + queued/assigned/running）
//     + 这些 job **各自**所属 project 的 waiting 同伴（一个 runner 可能同时跑多个不同 workspace
//     的 job，必须按组处理，不能假设只有一组）。用于 Assign/Heartbeat。
//     **`leased`/`syncing` 是 2026-08-27 补进来的，不是可选的**：`runLazyChecks` 的过期租约
//     判据只认这两个状态，漏掉它们等于让心跳这条唯一高频的兜底路径永远空转（见下方
//     `loadRunnerJobsAndTheirWaitingPeers` 的长注释，那是一次真实的生产事故）。
//   - runner 表：不再区分 selector.kind，统一整体加载（见上面第 2 点）。

export type Selector =
  // 🔴 这一支**当前没有生产调用者**（冷启动重建 / 测试用）——但**"没有调用者"不等于"它可以过滤"**：
  //    它的语义就是"整表快照"，加 hidden 过滤之后快照就不再是快照。
  //    ⚠️ **更该防的是这句话会把人引上一条全绿的路**：2026-09-16 独立审查把四个入口**分别实测**——
  //    往**这一支**加过滤会红（38 号 §七 的 MUT-3 正钉在这里），而往下面 `byProject` 装载器与
  //    `lib/queue.ts` 的 ETA 样本加过滤**一条测试都不红**（且不是等价重写：picker 的粘性/亲和性
  //    会丢）。⇒ **一个"避开已经会红的那个入口、去改真正有调用者的装载器"的改造者，走的正好是
  //    全绿那条。** 正确结论是四处都不该加。
  //    测试现在的覆盖面与**仍然存在的缺口**见 `src/__tests__/api-job-hide.test.ts` 里那条
  //    MUT-3 落点用例（它已同时钉 `byProject`；`queue.ts` / `heartbeat.ts` 仍是缺口）。
  | { kind: 'all' }
  | { kind: 'byJobId'; jobId: JobId } // RenewLease/RegisterReservation/Ready/RunnerStatus/RunnerResult/Cancel/ForceRelease
  | { kind: 'byProject'; projectId: string; project: string } // 全量 project 视图（兼容既有契约与测试）
  | { kind: 'byProjectForSubmit'; projectId: string; project: string; replaceJobId?: string | null; workspaceTag?: string | null } // Submit 热路径裁剪视图
  | { kind: 'byRunnerId'; runnerId: RunnerId } // Assign/Heartbeat

const jobEventBusByDb = new WeakMap<Db, JobEventBus>()

/** 在 createApp 时把进程内 JobEventBus 绑定到对应的 Db 实例（WeakMap 随测试 DB 自动释放，绝不串测试）。 */
export function registerJobEventBus(db: Db, bus: JobEventBus): void {
  jobEventBusByDb.set(db, bus)
}

function rowToJob(row: typeof jobsTable.$inferSelect): Job {
  const base = {
    id: row.id,
    projectId: row.projectId,
    project: row.project,
    workspaceTag: row.workspaceTag,
    runnerId: row.runnerId,
    status: row.status,
    clientEndpointId: row.clientEndpointId,
    submittedByHostname: row.submittedByHostname,
    transport: row.transport,
    createdAt: row.createdAt,
    promotedAt: row.promotedAt,
    readyAt: row.readyAt,
    assignedAt: row.assignedAt,
    startedAt: row.startedAt,
    finishedAt: row.finishedAt,
    leaseExpiresAt: row.leaseExpiresAt,
    reservationId: row.reservationId,
    reservedVersion: row.reservedVersion,
    runnerEpoch: row.runnerEpoch,
    executionId: row.executionId,
    uncertainSince: row.uncertainSince,
    cancelRequestedAt: row.cancelRequestedAt,
    // 🔴 **必须回读**：jobToStateColumns 会在每次状态迁移时用 model 里的值重写这两列。
    // 漏了这里 ⇒ model 里是 null ⇒ 下一次任意状态迁移把已经记好的发起方**静默抹成 null**。
    canceledByKind: row.canceledByKind,
    canceledBy: row.canceledBy,
    cancelAckAt: row.cancelAckAt,
    cancelFenced: row.cancelFenced,
    error: row.error,
    errorCode: row.errorCode, // 不再需要 as：列已标 $type<JobErrorCode>（见 db/schema.ts 该列注释）
    artifacts: (row.artifactsResult ?? []) as ArtifactResultItem[],
    allocationStats: row.allocationStats,
    syncStats: row.syncStats,
    executionStats: row.executionStats,
    // #74：能力从 job config 现算，不落库（config 是唯一真相源，避免冗余列与 config 漂移）。
    requiredCapabilities: requiredCapabilities(row.config),
    // docs/design/26 准则 3：tags 同样从 config 现算，不单独落库——同一条理由，同一个位置。
    tags: jobTagsFromConfig(row.config),
  } satisfies Omit<Job, 'resultFingerprint'>

  // resultFingerprint 不落库（manager/01 没有这一列）——终态 job 重新推导，非终态本来就是 null。
  // 用 reducer.ts 导出的同一个函数重算，保证推导结果和当初 RunnerResult 写入时完全一致。
  const needsFingerprint = row.status === 'succeeded' || row.status === 'failed'
  const resultFp = needsFingerprint
    ? resultFingerprint({
        status: row.status as 'succeeded' | 'failed',
        artifacts: base.artifacts,
        error: base.error,
        errorCode: base.errorCode,
        executionStats: base.executionStats ?? { imageBuilt: false, durationMs: 0 },
      })
    : null

  return { ...base, resultFingerprint: resultFp }
}

/** Model.Job → jobs 表的"状态机拥有的列"（不含 command/config 等内容列，见文件头说明）。 */
function jobToStateColumns(job: Job) {
  return {
    runnerId: job.runnerId,
    status: job.status,
    promotedAt: job.promotedAt,
    readyAt: job.readyAt,
    assignedAt: job.assignedAt,
    startedAt: job.startedAt,
    finishedAt: job.finishedAt,
    leaseExpiresAt: job.leaseExpiresAt,
    reservationId: job.reservationId,
    reservedVersion: job.reservedVersion,
    runnerEpoch: job.runnerEpoch,
    executionId: job.executionId,
    uncertainSince: job.uncertainSince,
    cancelRequestedAt: job.cancelRequestedAt,
    canceledByKind: job.canceledByKind,
    canceledBy: job.canceledBy,
    cancelAckAt: job.cancelAckAt,
    cancelFenced: job.cancelFenced,
    artifactsResult: job.artifacts.length > 0 ? job.artifacts : null,
    error: job.error,
    errorCode: job.errorCode,
    allocationStats: job.allocationStats,
    syncStats: job.syncStats,
    executionStats: job.executionStats,
  }
}

const TELEMETRY_DEFINITION_IDS = {
  cpuBusyRatio: 'cpu.busy_ratio',
  memoryAvailableRatio: 'memory.available_ratio',
  logicalCores: 'system.logical_cores',
  totalMemoryBytes: 'system.total_memory_bytes',
} as const

function latestFreshNumber(
  store: TelemetrySampleStore | undefined,
  runnerId: string,
  definitionId: string,
  now: number,
  valid: (value: number) => boolean,
): number | null {
  if (!store) return null
  const instance = CURRENT_PLAN_INSTANCES.find((candidate) => candidate.definitionId === definitionId)
  if (!instance) return null
  const stored: StoredTelemetrySample | undefined = store.latestFor(runnerId, instance.instanceId)
  if (!stored || stored.observation.status !== 'ok') return null
  if (stored.receivedAt > now || now - stored.receivedAt > instance.staleAfterMs) return null
  const value = stored.observation.value
  return typeof value === 'number' && Number.isFinite(value) && valid(value) ? value : null
}

function telemetryProjection(
  store: TelemetrySampleStore | undefined,
  runnerId: string,
  now: number,
): Pick<Runner, 'logicalCores' | 'totalMemoryBytes' | 'idleCpuCapacity' | 'idleMemoryBytes'> {
  const logicalCores = latestFreshNumber(store, runnerId, TELEMETRY_DEFINITION_IDS.logicalCores, now, (value) => value > 0)
  const totalMemoryBytes = latestFreshNumber(store, runnerId, TELEMETRY_DEFINITION_IDS.totalMemoryBytes, now, (value) => value > 0)
  const busyRatio = latestFreshNumber(store, runnerId, TELEMETRY_DEFINITION_IDS.cpuBusyRatio, now, (value) => value >= 0 && value <= 1)
  const availableRatio = latestFreshNumber(store, runnerId, TELEMETRY_DEFINITION_IDS.memoryAvailableRatio, now, (value) => value >= 0 && value <= 1)
  const complete = logicalCores !== null && totalMemoryBytes !== null && busyRatio !== null && availableRatio !== null
  return complete
    ? {
        logicalCores,
        totalMemoryBytes,
        idleCpuCapacity: logicalCores * (1 - busyRatio),
        idleMemoryBytes: totalMemoryBytes * availableRatio,
      }
    : {
        logicalCores: null,
        totalMemoryBytes: null,
        idleCpuCapacity: null,
        idleMemoryBytes: null,
      }
}

function rowToRunner(row: typeof runnersTable.$inferSelect, now: number, telemetrySampleStore?: TelemetrySampleStore): Runner {
  const telemetry = telemetryProjection(telemetrySampleStore, row.id, now)
  return {
    id: row.id,
    epoch: row.epoch,
    maxConcurrent: row.maxConcurrent,
    // online 是推导字段（manager/01 明确不存列）：state=active、未处于维护/优雅退出宽限期且最近一次心跳在 3 个周期内。
    online:
      row.state === 'active' &&
      !isRunnerInDeployGrace(row, now) &&
      row.lastHeartbeatAt !== null &&
      now - row.lastHeartbeatAt <= HEARTBEAT_OFFLINE_MS,
    protocolCompatible:
      runnerProtocolStatus({
        digest: row.controlProtocolDigest,
        revision: row.controlProtocolRevision,
        minPeerRevision: row.controlProtocolMinPeerRevision,
      }) === 'compatible',
    // 【T6 / docs/design/32 §4.3】原来这里是 `row.diskFreePct ?? 100`——把"没有磁盘读数"
    // 乐观投影成 100% 空闲，于是没数据的机器在 picker 的磁盘 tiebreak 里排到**最前**。
    // 现在非 Observed（未观测 / 旧哨兵 / 陈旧）一律 null，不编数字；NULL 之后再也不能被
    // 下游当成"最空"（picker 的 `diskFreeRank` 显式把它排到最后）。
    //
    // 【合并记录】main 09-09（`2f01414`）这里曾用 `effectiveDiskFreePct(row.diskFreePct, row.diskTotal)`
    // 做同样的判断；四态实现把它覆盖为 `normalizeStoredDisk`——对本行输入二者结论一致
    // （`total<=0` ⇒ 未知 ⇒ null），但四态多区分了 stale 与两种 unknown 原因。
    // ⚠️ 注意 main 的版本**只看 total**，没有陈旧判断；这是本次合并有意收下的增强。
    diskFreePct: observedFreePct(
      normalizeStoredDisk(
        { diskFreePct: row.diskFreePct, diskTotalBytes: row.diskTotal, lastHeartbeatAt: row.lastHeartbeatAt },
        now,
      ),
    ),
    ...telemetry,
    lastHeartbeatAt: row.lastHeartbeatAt,
    // #74：runner 自报的实现能力；未上报（旧 runner / 首次注册）时为 null，投影成空数组。
    capabilities: row.runnerCapabilities ?? [],
    executorKind: row.executorKind,
    // docs/design/26 准则 3：人配置的归属标记。列本身 NOT NULL DEFAULT '[]'（迁移 0023），
    // 不需要 `?? []`——跟 capabilities 不同，这一列没有"未上报"这个状态，只有"没配置"，
    // 而"没配置"在 SQL 层面就是空数组，不是 NULL。
    // 🔴 docs/design/39 阶段 1 起它是唯一真相源（只有 PATCH 能写），不再是"effective"。
    tags: row.tags,
  }
}

// ─────────────────────────────────────────────
// 加载：按 selector 拼出最小 Model slice
// ─────────────────────────────────────────────

type JobRow = typeof jobsTable.$inferSelect
type LoadedJobs = { jobRows: JobRow[]; slotHolderRows: JobRow[] }

// 【合并记录】签名是两侧改动的叠加，两边都必须留：
//   · main（`be2d8f8`）：加载器改成返回 `LoadedJobs`，并给 Model 补 picker-only 的
//     `slotHolders`（全局占槽视图移出 `model.jobs`，reducer 不再遍历别的 runner 的 job）。
//   · 我们（T5/T9）：新增第 4 参 `telemetrySampleStore`，供 telemetry → Model 投影。
// 🔴 **第 4 参自 2026-09-11 起是必填**（原为 optional）。原来"漏传"编译得过、测试也可能全绿，
// 但会让该 slice 的 telemetry 四字段全 null ⇒ **负载覆写被静默关掉**（尤其 onJobTerminal 提升路径）。
// 改成必填后，**新增调用点漏传就是编译错误**；确实不需要 telemetry 的调用方（目前只有测试）
// 必须显式写 `undefined`——把"我不需要"变成一句声明，而不是一次沉默的省略。
// 类型上仍接受 `undefined`，所以语义只多了一条："必须显式说出来"。
export function loadModelSlice(
  db: Db,
  selector: Selector,
  now: number,
  telemetrySampleStore: TelemetrySampleStore | undefined,
  preloadedRunnerRows?: (typeof runnersTable.$inferSelect)[],
): Model {
  let model = createModel(now)

  const loaded: LoadedJobs =
    selector.kind === 'all'
      ? (() => {
          // 🔴 这里【不】过滤 `jobs.hiddenAt`。hidden 是纯展示概念（`api-jobs` 列表 +
          // dashboard 统计 + `api-projects.ts` 的构建计数，全仓只有那三处读它），
          // **调度必须照常看见全部 job**（隐藏的语义是"从展示层拿掉"，不是"停用"）。
          // ⚠️ 但**别把后果写成"被隐藏那台机器上的测试构建自己就跑不了了"——那条路径不存在**
          // （2026-09-16 独立审查 F8）；真实后果是「**落哪台机器变了**」。
          // **这条理由的单一出处是 `db/schema.ts` 的 `hiddenAt` 列注释**（含 picker 的两个
          // 决策点），要改口径改那里，别在这儿再写一版。
          // 如果你想"顺手统一一下过滤逻辑"：不要。终态护栏的理由见 `lib/job-hide.ts` 的文件头。
          // ⚠️ 这段注释单独不够（它只是一句"下次注意"）——拦住这个写法的是一条会红的测试：
          // `src/__tests__/api-job-hide.test.ts` 里"调度侧看得见被隐藏的 job"那条，
          // 往这里加过滤会让它当场红（docs/design/38 §七 的 MUT-3）。
          const jobRows = db.select().from(jobsTable).all()
          return { jobRows, slotHolderRows: jobRows.filter((row) => SLOT_OCCUPYING_STATUSES.has(row.status)) }
        })()
      : selector.kind === 'byProject'
        ? loadDeviceProjectJobsAndForeignSlotHolders(db, selector.projectId, selector.project)
        : selector.kind === 'byProjectForSubmit'
          ? loadDeviceProjectJobsForSubmitAndForeignSlotHolders(
              db,
              selector.projectId,
              selector.project,
              selector.replaceJobId,
              selector.workspaceTag,
            )
          : selector.kind === 'byJobId'
            ? loadJobAndItsWaitingPeers(db, selector.jobId)
            : loadRunnerJobsAndTheirWaitingPeers(db, selector.runnerId) // byRunnerId

  const jobs = new Map<JobId, Job>()
  for (const row of loaded.jobRows) {
    const job = rowToJob(row)
    jobs.set(job.id, job)
  }
  model = { ...model, jobs }

  // picker-only 的全局占槽视图不进入 model.jobs，因此 reducer 的惰性检查/终态提升不会遍历
  // 其它 runner 的 job。即使某个占槽行已在当前 jobs slice，也要复制 Job，避免两条视图共享
  // 可变对象后，任一侧的意外就地修改写穿另一侧。这里只是 Job 顶层浅拷贝；nested 的
  // artifacts/tags/config 等仍可能共享引用，当前没有机制阻止就地修改，依赖“没人就地改
  // 嵌套字段”的约定；若要消除该通道，需要 deep clone/freeze。
  const slotHolders = loaded.slotHolderRows.map((row) => {
    const own = model.jobs.get(row.id)
    return own ? { ...own } : rowToJob(row)
  })
  model = { ...model, slotHolders }

  // runner 表整体加载，跟 selector.kind 无关——不是"图省事"，是 pickRunner（defaultPickRunner）
  // 的候选搜索本来就需要看到全量在线 runner 才能选出"最闲的那台"，只加载"已经被某个已加载
  // job 引用到的 runner"这种按需子集，对 pickRunner 来说等于没加载：byDeviceProject 场景下
  // 一个全新 (projectId,project) 首次提交时 jobRows 是空的，按需子集会是空集，defaultPickRunner
  // 在一个 runners 全空的 slice 里必然返回 null，把"有闲置 runner"的请求错判成 NO_RUNNER
  // （用真实 :memory: DB 复现过，见 model-bridge.test.ts）。runner 表体量以构建机数量为界
  // （几台到几十台），不会随 job 历史增长，"整体加载"这里不存在 Scoped Slice 想避免的
  // "diff 成本随行数增长"问题——这条优化的账本来就只该算在 jobs 表头上。
  const runnerRows = preloadedRunnerRows ?? db.select().from(runnersTable).all()

  const runners = new Map<RunnerId, Runner>()
  for (const row of runnerRows) {
    const runner = rowToRunner(row, now, telemetrySampleStore)
    runners.set(runner.id, runner)
  }
  model = { ...model, runners }

  return model
}

// 【BLOCKER 修复，#38】Submit 除了要看"这个 (projectId,project) 自己的 job"，还必须看到
// **其它 project 正占着 runner 槽位的 job**——否则负载均衡整体失效。
//
// 原因：`defaultPickRunner` 判断一台 runner 忙不忙，用的是 `activeJobCount()` 遍历
// `model.jobs` 数占槽 job 的条数。jobs 表只按 (projectId,project) 裁剪时，别的设备的 job
// 压根不在 slice 里，于是**每台 runner 在每个 project 眼里都是空闲的**：所有 job 都会被派到排序
// 第一的那台，其余 runner 全程闲置。
//
// 失败形态跟 Selector 契约注释里说的一样——"静默少做一件事，不会报错"。每个构建最后都
// 能跑完（挤在同一台上排队而已），没有任何错误或告警，只有吞吐掉到 1/N。真实复现见 #38：
// 两个 project 同时提交，两个 job 都进 runner-linux-1 串行跑，runner-linux-2 全程 0 负载。
//
// selector 的业务 job 只进入 `model.jobs`；global slot rows 只进入 picker-only 的 slotHolders，
// 不能合并，否则 reducer 的惰性检查/终态收尾会把 foreign job 当成当前事件的一部分。
// 条数有界：占槽 job 数 ≤ Σ(各 runner maxConcurrent)，全局视图只供 picker 做互斥判定。
// 【457fc96 遗留的另一半，2026-09-04 补】457fc96 把 selector 从旧 (deviceId,project) 键改成了
// 只剩 project，projectId 那一半没有补回来——`jobs.project` 是客户端自由提交的字符串
// （schema.ts:127 裸 text().notNull()，零约束），真正唯一的是 `projects.name`
// （schema.ts:34 的 uniqueIndex）；两个不同 projectId 可以使用同一个 project 名字。
// 调用方（builds.ts）鉴权时已经解出权威的 projectId，这里把它接回来，跟 project 名字一起
// 组成复合键——两者都要匹配才算"自己的"。
function loadGlobalSlotHolders(db: Db): JobRow[] {
  return db
    .select()
    .from(jobsTable)
    .where(inArray(jobsTable.status, [...SLOT_OCCUPYING_STATUSES]))
    .all()
}

function loadDeviceProjectJobsAndForeignSlotHolders(db: Db, projectId: string, project: string): LoadedJobs {
  const own = db
    .select()
    .from(jobsTable)
    .where(and(eq(jobsTable.projectId, projectId), eq(jobsTable.project, project)))
    .all()

  const slotHolders = loadGlobalSlotHolders(db)
  return { jobRows: own, slotHolderRows: slotHolders }
}

function loadDeviceProjectJobsForSubmitAndForeignSlotHolders(
  db: Db,
  projectId: string,
  project: string,
  replaceJobId?: string | null,
  workspaceTag?: string | null,
): LoadedJobs {
  // 性能裁剪：Submit 热路径只读取 picker 与状态机真正会消费的最小集合（而非全历史 JSON 行）：
  //   1. 同 (projectId, project) 下全部非终态 job（runLazyChecks 与 active 判定）
  //   2. 若传了 replaceJobId，精确带上该行（cancelForReplace）
  //   3. 同 (projectId, project) 下 runner_id 非空且 created_at 最大的行（preferredRunnerId）
  //   4. 每个 runner_id 最近 1 条终态（RANK=1，覆盖同毫秒平局；runnerSideFailedRecently）
  //   5. repeatedNoChangeFailuresForWorkspace 所需的最近 2 条同 workspace_tag 终态（DENSE_RANK<=2）
  // 仍然不筛选 hiddenAt，保持调度与隐藏隔离的不变量；最终按 rowid ASC 捞回完整行，同毫秒顺序与全表一致。
  const parts: string[] = [
    `SELECT id FROM jobs WHERE project_id = ? AND project = ? AND status NOT IN ('succeeded', 'failed', 'canceled', 'expired')`,
    `SELECT id FROM jobs WHERE project_id = ? AND project = ? AND runner_id IS NOT NULL AND created_at = (SELECT MAX(created_at) FROM jobs WHERE project_id = ? AND project = ? AND runner_id IS NOT NULL)`,
    `SELECT id FROM (
      SELECT id, RANK() OVER (PARTITION BY runner_id ORDER BY COALESCE(finished_at, created_at) DESC) AS rnk
      FROM jobs
      WHERE project_id = ? AND project = ? AND runner_id IS NOT NULL AND status IN ('succeeded', 'failed', 'canceled', 'expired')
    ) WHERE rnk = 1`,
  ]
  const params: unknown[] = [
    projectId,
    project,
    projectId,
    project,
    projectId,
    project,
    projectId,
    project,
  ]

  if (replaceJobId) {
    parts.push(`SELECT id FROM jobs WHERE project_id = ? AND project = ? AND id = ?`)
    params.push(projectId, project, replaceJobId)
  }

  if (typeof workspaceTag === 'string' && workspaceTag.length > 0) {
    parts.push(
      `SELECT id FROM (
        SELECT id, DENSE_RANK() OVER (PARTITION BY runner_id ORDER BY COALESCE(finished_at, created_at) DESC, created_at DESC) AS drnk
        FROM jobs
        WHERE project_id = ? AND project = ? AND workspace_tag = ? AND runner_id IS NOT NULL AND status IN ('succeeded', 'failed', 'canceled', 'expired')
      ) WHERE drnk <= 2`,
    )
    params.push(projectId, project, workspaceTag)
  } else if (workspaceTag === undefined) {
    parts.push(
      `SELECT id FROM (
        SELECT id, DENSE_RANK() OVER (PARTITION BY runner_id, workspace_tag ORDER BY COALESCE(finished_at, created_at) DESC, created_at DESC) AS drnk
        FROM jobs
        WHERE project_id = ? AND project = ? AND workspace_tag IS NOT NULL AND runner_id IS NOT NULL AND status IN ('succeeded', 'failed', 'canceled', 'expired')
      ) WHERE drnk <= 2`,
    )
    params.push(projectId, project)
  }

  const idRows = db.$client.prepare(parts.join(' UNION ')).all(...params) as Array<{ id: string }>
  const ids = idRows.map((r) => r.id)
  const own =
    ids.length === 0
      ? []
      : db
          .select()
          .from(jobsTable)
          .where(inArray(jobsTable.id, ids))
          .orderBy(sql`rowid ASC`)
          .all()

  const slotHolders = loadGlobalSlotHolders(db)
  return { jobRows: own, slotHolderRows: slotHolders }
}

function loadJobAndItsWaitingPeers(db: Db, jobId: JobId): LoadedJobs {
  const job = db.select().from(jobsTable).where(eq(jobsTable.id, jobId)).get()
  const slotHolders = loadGlobalSlotHolders(db)
  if (!job) return { jobRows: [], slotHolderRows: slotHolders }
  // 同上一个函数的注释：project 名字不唯一，必须同时匹配 projectId 才算真正的同伴——
  // 目标 job 本身已经从表里读出来了，projectId 直接从这一行拿，不需要额外查询。
  const peers = db
    .select()
    .from(jobsTable)
    .where(and(eq(jobsTable.projectId, job.projectId), eq(jobsTable.project, job.project), eq(jobsTable.status, 'waiting')))
    .all()
  const byId = new Map([job, ...peers].map((r) => [r.id, r]))
  return { jobRows: [...byId.values()], slotHolderRows: slotHolders }
}

// 【BLOCKER 修复】一个 runner（尤其 maxConcurrent > 1 时）可以同时跑属于**不同**
// (projectId,project) 的活跃 job——原来的 loadRunnerJobs 只按 runnerId + 活跃状态加载，
// 不带这些 job 各自所属 workspace 的 waiting 同伴。Heartbeat/RUNNER_RESTARTED 这类事件
// 触发 onJobTerminal 时，slice 里找不到任何 waiting 候选，提升逻辑静默地"什么都没找到"
// 就返回——排在后面的构建无声卡死，没有报错、没有事件（reviewer 用真实 :memory: DB 复现）。
// 修法：按加载到的活跃 job 涉及的 (projectId,project) 分组，每组各查一次 waiting 同伴——
// 不能假设只有一组，必须支持多组。
function loadRunnerJobsAndTheirWaitingPeers(db: Db, runnerId: RunnerId): LoadedJobs {
  // 【2026-08-27 生产事故修复：为什么这里必须包含 leased/syncing】
  // 现场：三个 job 停在 `syncing`、租约过期 7~8 分钟不动，QA 盯了 15 分钟没有任何变化。
  // 根因**不是**"惰性检查没跑到"——`reduce()` 顶部的 `runLazyChecks` 每次心跳都跑了；
  // 是它跑在一个**结构上不可能包含 leased/syncing 的集合**上：
  //
  //     reducer.ts  过期租约的判据： status === 'leased' || status === 'syncing'
  //     这里（旧）  加载的状态集合： queued / assigned / running     ← 两者交集恒为空
  //
  // ⇒ 四台 runner、每几秒一次心跳，每一次都在空集里找 leased/syncing，**必然找到 0 个**。
  // "没被跑到"和"跑了但看的地方不对"在症状上完全一样（docs/testing/09 §㉟ 的同构体）。
  //
  // 惰性检查的设计前提是"总会有人来问"。而**唯一保证一直在发生的事件就是 runner 心跳**——
  // 把这两个状态纳进来，这个前提才从假设变成事实。客户端死在 leased/syncing 阶段（容器根本
  // 没起来、不会再有任何 byJobId 事件）时，心跳就是唯一能把它推进的东西。
  //
  // ⚠️ **`groups` 必须继续从这同一个结果集派生**（下面几行）——新纳进来的 leased/syncing job
  // 一旦在心跳中过期，`onJobTerminal` 要提升它所属 project 的 waiting 同伴，那些同伴必须也在
  // slice 里。这正是本文件顶部 Selector 契约清单里那条"副作用会波及的实体也要加载"。
  //
  // ⚠️ **仍然覆盖不到"runner 自己也离线"**：没有心跳就没有人来问，那个 job 依然会永久卡住。
  // 那需要把 runLazyChecks 从 slice 里解耦（直接查库），已记 TODO.md 并写明触发条件。
  const activeJobs = db
    .select()
    .from(jobsTable)
    .where(
      and(
        eq(jobsTable.runnerId, runnerId),
        inArray(jobsTable.status, [...SLOT_OCCUPYING_STATUSES]),
      ),
    )
    .all()

  // 【第三处，2026-09-04 补】分组 key 曾经只用 project——这句注释曾经写的是"project 名字
  // 本身 1:1 对应 projectId，唯一"，是错的：`jobs.project` 是客户端自由字符串
  // （schema.ts:127 裸 text().notNull()，零约束），真正唯一的是 `projects.name`
  // （schema.ts:34 的 uniqueIndex）——两个不同 projectId 完全可以用同一个 project 名字。
  // 这是跟 loadDeviceProjectJobsAndForeignSlotHolders / loadJobAndItsWaitingPeers 同一类
  // 缺陷，只是发作方式不同：旧写法用 `job.project` 当 Map key，两个不同 projectId、同名
  // project 的活跃 job 会**折叠成一组**（后写入的覆盖先写入的，`groups` 只剩一份），
  // 随后的 peers 查询又只按 project 名字过滤——这台 runner 上任一活跃 job 终态时，
  // `onJobTerminal` 可能把另一个租户的同名 waiting job 提升上来、派到这台 runner
  // 执行。分组 key 必须换成 (projectId, project) 复合键，跟另外两处对齐同一个修法
  // （不发明第二种形态，见 §67）。
  // 嵌套 Map（projectId → 该 projectId 下出现过的 project 名字集合）——不用字符串拼接当
  // key：拼接需要挑一个分隔符，而 projectId/project 都是不受控的自由字符串，选错分隔符
  // 会重新制造一次同类型的折叠事故（这次是分隔符冲突，不是漏了 projectId）。嵌套结构从
  // 结构上排除这种可能。
  const groups = new Map<string, Set<string>>()
  for (const job of activeJobs) {
    const projectNames = groups.get(job.projectId) ?? new Set<string>()
    projectNames.add(job.project)
    groups.set(job.projectId, projectNames)
  }

  const byId = new Map(activeJobs.map((r) => [r.id, r]))
  for (const [projectId, projectNames] of groups) {
    for (const project of projectNames) {
      const peers = db
        .select()
        .from(jobsTable)
        .where(and(eq(jobsTable.projectId, projectId), eq(jobsTable.project, project), eq(jobsTable.status, 'waiting')))
        .all()
      for (const p of peers) byId.set(p.id, p)
    }
  }
  return { jobRows: [...byId.values()], slotHolderRows: loadGlobalSlotHolders(db) }
}

// ─────────────────────────────────────────────
// 落盘：引用差分 + 整行 upsert，一个 transition 一个事务
// ─────────────────────────────────────────────

export interface NewJobContent {
  command: string[]
  artifacts: string[]
  imageTag: string | null // null ⟺ config.image.source === 'none'
  config: (typeof jobsTable.$inferInsert)['config']
  syncRulesHash: string
  jobSecret: string
  jobSecretExpiresAt?: number | null
  workspaceTag?: string | null
  /**
   * 客户端环境诊断六列（迁移 0032）。**跟 `workspaceTag` 同一个位置、同一个理由**：
   * 它们是"提交那一刻才存在"的内容列，Model 里没有对应字段（状态机不需要知道客户端装的是
   * 哪个版本），所以走 INSERT-only 的 `NewJobContent`，而不是像 `submittedByHostname`
   * 那样绕一圈进 Model 再由 INSERT 回写。
   *
   * ⚠️ 代价与收益都是结构性的：**代价**是它们不在 `rowToJob` 里，任何"从 Model 读 job 再
   * 序列化"的路径都拿不到它们（当前没有这样的路径——三个投影 `build-snapshot` /
   * `job-summary` / 管理页都是直接读 DB 行的）；**收益**是它们结构上不可能被 UPDATE 改写
   * （不在 `jobToStateColumns()` 里），不需要靠人记得"这一列不要写 .set()"。
   * 对一个"只进不出、永不更新"的展示字段来说，这个交换是划算的。
   */
  clientVersion?: string | null
  clientPlatform?: string | null
  clientOsVersion?: string | null
  clientGitCommit?: string | null
  clientGitDirty?: boolean | null
  clientInvokedVia?: string | null
}

export interface NewRunnerContent {
  name: string
  hostname: string
  httpUrl: string
  workspaceRoot: string
  labels?: string[]
  // ⚠️ 这里曾经有 `tags?: string[]`（注册请求体里带的归属标记）。docs/design/39 阶段 1 起
  // 删除：注册请求体里的 tags 被 manager 忽略、不落库，所以调用方**没有**任何正当理由传它。
  // 删掉这个字段（而不是留着不读）让"有人把注册 tags 重新接回写入路径"这件事**显眼**，
  // 但 **不要把它说成编译期防线——它不是**：
  // 🔴 2026-09-18 实测（reviewer 复核 + 本地独立复现，两次都是 `tsc --noEmit` **exit=0**）：
  // 往下面那句 `new Map([[id, { … }]])` 的字面量里加回 `tags: body.tags`，甚至加一个根本
  // 不存在的 `zzzNotAFieldAtAll: 1`，**TypeScript 都不报错**——那个位置的多余属性检查不生效
  // （freshness 被 `Map` 的推断消耗掉，赋给 `Map<RunnerId, NewRunnerContent>` 只剩普通结构化
  // 赋值）。判据失败 ⇒ 这个动作**不是** §㊽ 第 3 档（"结构上不可能错"），别那样写。
  // ⇒ **真正的防线是测试**：`src/__tests__/api-main-path.test.ts` 的
  // 「注册请求体里带 tags 被忽略：runners.tags 落库为空数组」。实测把这里的 `tags: []` 改回
  // `tags: content.tags ?? []`（并同步在 `routes/runners.ts` 注册侧加回 `tags: body.tags`）
  // 会让它变红，**红在 tags 列断言上**（`expected [ 'seed-tag' ] to deeply equal []`）。
  // ⚠️ 这正是本仓库 §㊽ 那条更正条记过的同一个形态：把「第 2 档＝错了会响（测试红）」说成了
  // 「第 3 档＝编译期不可能」。写强度之前先把它弄坏一次。
}

/**
 * 把一次 reduce() 的结果落盘。`before` 必须是喂给 reduce() 的那个 slice（同一个引用），
 * 这样才能做引用差分。rejected/stale 的结果 `result.model === before`，天然 diff 出空集，
 * 不用特判也不会误写——但提前 return 更清楚地表达"没什么好做的"。
 *
 * `newJobContent`/`newRunnerContent`：给 slice 里原本没有、这次新出现的 job/runner 用
 * （Submit 新建 job、RegisterRunner 新建 runner）——见文件头「关键不对称」的说明。
 *
 * `postWrite`：跟这次状态迁移必须原子生效、但又不在 Model 里的内容列写入（reviewer 的失败
 * 路径审计发现的真实缺口：`routes/jobs.ts` 原来在 `persistTransition` 之后单独跑一条
 * `jobSecretExpiresAt` 的 UPDATE，事务外、没有失败处理——瞬时失败能靠 runner 重试自愈，
 * 但如果这条 UPDATE 持续失败，job 会停在"已终态但 `jobSecretExpiresAt` 仍是 null"这个本不该
 * 出现的组合，manager/01 的安全模型是"终态后降级只读直到 expiresAt"，`null` 一旦被下游读成
 * "仍是非终态"就从无害变成安全语义错误）。`postWrite` 拿到的是**这个事务内部**的 `tx` 句柄，
 * 不是外部 `db`——绝对不能在回调里自己再开一个事务，否则会双重加锁/死锁。
 */
export function persistTransition(
  db: Db,
  before: Model,
  result: TransitionResult,
  extra: {
    newJobContent?: Map<JobId, NewJobContent>
    newRunnerContent?: Map<RunnerId, NewRunnerContent>
    postWrite?: (tx: Tx) => void
  } = {},
): void {
  if (!result.accepted && result.kind !== 'idempotent') {
    // rejected/stale：model 未变（引用相等），没有任何行需要重写。
    if (result.model === before) return
  }

  const after = result.model

  const changedJobs: Job[] = []
  for (const [id, job] of after.jobs) {
    if (before.jobs.get(id) !== job) changedJobs.push(job)
  }
  const changedRunners: Runner[] = []
  for (const [id, runner] of after.runners) {
    if (before.runners.get(id) !== runner) changedRunners.push(runner)
  }

  if (changedJobs.length === 0 && changedRunners.length === 0 && !extra.postWrite) return

  db.transaction((tx) => {
    for (const job of changedJobs) {
      const existed = before.jobs.has(job.id)
      if (existed) {
        tx.update(jobsTable).set(jobToStateColumns(job)).where(eq(jobsTable.id, job.id)).run()
      } else {
        const content = extra.newJobContent?.get(job.id)
        if (!content) {
          throw new Error(
            `persistTransition: job ${job.id} 是新建的，但没有提供 newJobContent（command/config/jobSecret 等内容列缺失，无法 INSERT）`,
          )
        }
        tx.insert(jobsTable)
          .values({
            id: job.id,
            projectId: job.projectId,
            project: job.project,
            workspaceTag: content.workspaceTag ?? null,
            clientEndpointId: job.clientEndpointId,
            // 🔴 跟上一行**同一个值**，但落在一个没人会覆盖的列里。提交这一刻两者相等；
            // 之后 clientEndpointId 会被每次 pull/attach 的 capability 路由改写
            // （routes/build-network.ts:52、routes/network-capabilities.ts:69），
            // 而这一列不会 ⇒ 只有它能回答"这个构建是谁提交的"。
            // ⚠️ **这里是它唯一的写入点。** 它不在 `jobToStateColumns()` 里（那个是 UPDATE 与
            // INSERT 共用的），所以任何状态迁移都碰不到它——不可变性是结构性的，不靠人记得。
            submittedByEndpointId: job.clientEndpointId,
            submittedByHostname: job.submittedByHostname,
            // 客户端环境诊断六列（迁移 0032）——**这里同样是唯一的写入点**。它们跟
            // workspaceTag 一样只存在于 INSERT-only 内容块里，不在 `jobToStateColumns()`
            // 中，所以任何状态迁移都碰不到它们（不可变性是结构性的，不靠人记得）。
            clientVersion: content.clientVersion ?? null,
            clientPlatform: content.clientPlatform ?? null,
            clientOsVersion: content.clientOsVersion ?? null,
            clientGitCommit: content.clientGitCommit ?? null,
            clientGitDirty: content.clientGitDirty ?? null,
            clientInvokedVia: content.clientInvokedVia ?? null,
            transport: job.transport,
            command: content.command,
            artifacts: content.artifacts,
            imageTag: content.imageTag,
            config: content.config,
            syncRulesHash: content.syncRulesHash,
            jobSecret: content.jobSecret,
            jobSecretExpiresAt: content.jobSecretExpiresAt ?? null,
            createdAt: job.createdAt,
            ...jobToStateColumns(job),
          })
          .run()
      }
    }

    for (const runner of changedRunners) {
      const existed = before.runners.has(runner.id)
      if (existed) {
        // 只碰状态机真正拥有的两列——name/httpUrl/state 等是注册/管理页写的，Model.Runner
        // 没有这些字段的权威值，写下去就是拿空/默认值把人家覆盖掉。
        tx.update(runnersTable)
          .set({ epoch: runner.epoch, lastHeartbeatAt: runner.lastHeartbeatAt })
          .where(eq(runnersTable.id, runner.id))
          .run()
      } else {
        const content = extra.newRunnerContent?.get(runner.id)
        if (!content) {
          throw new Error(
            `persistTransition: runner ${runner.id} 是新建的，但没有提供 newRunnerContent（name/httpUrl 等内容列缺失，无法 INSERT）`,
          )
        }
        tx.insert(runnersTable)
          .values({
            id: runner.id,
            name: content.name,
            hostname: content.hostname,
            httpUrl: content.httpUrl,
            workspaceRoot: content.workspaceRoot,
            labels: content.labels ?? [],
            // 🔴 docs/design/39 阶段 1（方案 (a)）：注册请求体里即使带了 tags 也【不落库】——
            // 新机器的 tags 由人在管理页配。漏了这一步的机器是"注册成功、心跳正常、就是不
            // 接活"（空 tags 只能接空 tags 的 job），部署 runbook 必须把它列为显式步骤。
            tags: [],
            maxConcurrent: runner.maxConcurrent,
            epoch: runner.epoch,
            lastHeartbeatAt: runner.lastHeartbeatAt,
            createdAt: before.now,
          })
          .run()
      }
    }

    extra.postWrite?.(tx)
  }, { behavior: 'immediate' }) // manager/03 明确要求 BEGIN IMMEDIATE，不是默认的 deferred——
  // deferred 事务在第一条写语句执行前只持读锁，两个并发事务都可能先后通过"读到没有活跃 job"
  // 的检查，到写的时候才升级锁、其中一个因为锁冲突失败重试——这就不是"一次 transition 等于
  // 一次原子决策"了。immediate 从事务一开始就持写锁，第二个事务在 BEGIN 那一刻就阻塞/失败，
  // 不会出现"两边都读到旧状态"的窗口。

  // 事务成功提交后再唤醒进程内事件订阅者，确保读侧拿到已落盘的最新状态。
  if (changedJobs.length > 0) {
    jobEventBusByDb.get(db)?.emitMany(changedJobs.map((j) => j.id))
  }
}

/** 冷启动 / 测试用：确认指定 project 行存在（jobs/workspaces 的 project_id 外键要求），不是正式 API 的一部分。 */
export function ensureProject(db: Db, id: string, name: string, now: number): void {
  const existing = db.select().from(projects).where(eq(projects.id, id)).get()
  if (!existing) {
    db.insert(projects).values({ id, name, state: 'active', createdAt: now }).run()
  }
}
