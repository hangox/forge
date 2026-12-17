// manager/src/core/model/picker.ts
//
// runner 选择是一条被显式注入的依赖（docs/testing/02-状态机模型测试.md §1.1：
// 「runner 选择 | 固定候选列表 / scripted picker | 独立验证状态，不受随机排序影响」）。
// 状态机本身不关心"选哪台 runner 更好"这个调度策略问题——它只关心"选定之后状态怎么迁移"。
//
// `defaultPickRunner` 照抄 docs/manager/03-调度与租约.md 的「粘性两条规则」，供生产环境使用；
// 模型测试通常用 `scriptedPicker` 传入固定序列，排除调度策略本身的不确定性对状态机测试的干扰。

import type { Job, JobErrorCode, Model, Runner, RunnerId } from './types.ts'
import { ACTIVE_JOB_STATUSES, TERMINAL_STATUSES } from './types.ts'
import { runnerSatisfiesJobTags } from '../../lib/tags.ts'

export interface PickedRunner {
  id: RunnerId
  sticky: boolean
  coldStart: boolean
  candidateCount: number
  /** 调度可观测性（2026-08-28）：**原始**首选（suspect 降级之前的那个）——即使没选中也带出，
   * 让"为什么不是我常用的那台"在日志/管理页里有答案。可选是为了 script/constant 测试
   * picker 不用逐个补这两个字段（真实路径全部会填）。 */
  preferredRunnerId?: RunnerId | null
  /** 为什么派这台——枚举语义见 schema/common.ts allocationReason 注释，与下面各 return
   * 分支一一对应。 */
  allocationReason?: 'sticky-hit' | 'preferred-queued' | 'preferred-busy' | 'preferred-suspect' | 'preferred-unavailable' | 'no-history'
}

/** 负载覆写的热开关投影；picker 每次决策读取 enabled，不缓存它的值。 */
export interface LoadAwareSchedulingSwitch {
  readonly enabled: boolean
  readonly threshold: number
}

export type LoadAwareComparison =
  | { comparable: false }
  | {
      comparable: true
      cpuDiff: number
      memoryDiff: number
      diskDiff: number
      equivalentDiff: number
    }

/**
 * 比较 baseline A 与候选 B 的资源画像。返回值保留“不可比”哨兵，不能把缺失样本
 * 压成 0 进入公式；方向固定为 A - B，正值表示 B 更闲。
 */
export function compareLoadAwareResources(a: Pick<Runner, 'logicalCores' | 'totalMemoryBytes' | 'idleCpuCapacity' | 'idleMemoryBytes' | 'diskFreePct'>, b: Pick<Runner, 'logicalCores' | 'totalMemoryBytes' | 'idleCpuCapacity' | 'idleMemoryBytes' | 'diskFreePct'>): LoadAwareComparison {
  const { logicalCores: aCores, totalMemoryBytes: aMemory, idleCpuCapacity: aIdleCpu, idleMemoryBytes: aIdleMemory } = a
  const { logicalCores: bCores, totalMemoryBytes: bMemory, idleCpuCapacity: bIdleCpu, idleMemoryBytes: bIdleMemory } = b
  if (
    aCores === null ||
    aMemory === null ||
    aIdleCpu === null ||
    aIdleMemory === null ||
    bCores === null ||
    bMemory === null ||
    bIdleCpu === null ||
    bIdleMemory === null ||
    // T6（docs/design/32 §4.3）：磁盘的「非 Observed ⇒ null」跟 telemetry 那四个字段是同一条
    // 纪律。缺失就是缺失，不能在这里补一个 0/100 去凑等效差——那一对直接不可比、维持 baseline。
    a.diskFreePct === null ||
    b.diskFreePct === null
  ) {
    return { comparable: false }
  }
  if (
    !Number.isFinite(aCores) ||
    !Number.isFinite(bCores) ||
    !Number.isFinite(aMemory) ||
    !Number.isFinite(bMemory) ||
    !Number.isFinite(aIdleCpu) ||
    !Number.isFinite(bIdleCpu) ||
    !Number.isFinite(aIdleMemory) ||
    !Number.isFinite(bIdleMemory) ||
    !Number.isFinite(a.diskFreePct) ||
    !Number.isFinite(b.diskFreePct) ||
    aCores <= 0 ||
    bCores <= 0 ||
    aMemory <= 0 ||
    bMemory <= 0 ||
    aIdleCpu < 0 ||
    aIdleCpu > aCores ||
    bIdleCpu < 0 ||
    bIdleCpu > bCores ||
    aIdleMemory < 0 ||
    aIdleMemory > aMemory ||
    bIdleMemory < 0 ||
    bIdleMemory > bMemory
  ) {
    return { comparable: false }
  }

  const maxCores = Math.max(aCores, bCores)
  const maxMemory = Math.max(aMemory, bMemory)
  const cpuDiff = (1 - aIdleCpu / maxCores - (1 - bIdleCpu / maxCores)) * 100
  const memoryDiff = (1 - aIdleMemory / maxMemory - (1 - bIdleMemory / maxMemory)) * 100
  const diskDiff = a.diskFreePct - b.diskFreePct
  const equivalentDiff = cpuDiff + memoryDiff + diskDiff / 4
  return Number.isFinite(equivalentDiff)
    ? { comparable: true, cpuDiff, memoryDiff, diskDiff, equivalentDiff }
    : { comparable: false }
}

/**
 * `jobTags` 是**可选、有默认值**参数，不是"忘了就报错"的必填项——这是有意的签名设计，
 * 不是偷懒：
 *
 * 1. **向后兼容是这条签名唯一要保证的东西**。历史调用方（本文件既有的三十多处测试调用，
 *    以及 replace.test.ts/properties.test.ts 等）全都是 `pickRunner(model, project, caps)`
 *    三个参数——如果把 `jobTags` 做成必填第四参数，这些调用点会全部编译失败，而它们测的
 *    是"tags 出现之前的调度行为"，不该被这次改动强迫感知一个跟它们无关的新概念。
 * 2. **省略的语义本来就该是"空 tags"，跟显式传 `[]` 完全等价**——两者都走
 *    `runnerSatisfiesJobTags` 同一条判断（2026-09-08 起：空 jobTags 只匹配同样空 tags
 *    的 runner，见 `lib/tags.ts` 的文档注释）。可选参数只是让这个默认值不需要每个调用点
 *    都手写一遍，不是说空 tags 还能匹配任意 runner。
 */
export type PickRunnerFn = (
  model: Model,
  project: string,
  requiredCapabilities: string[],
  jobTags?: string[],
  workspaceTag?: string | null,
) => PickedRunner | null

/** picker 读取的占槽视图；纯模型测试未提供独立视图时回退到 jobs。
 *
 * `slotHolders` 是加载时的全局快照，但当前 transition 可能刚把 slice 内 job 改成终态、
 * leased 或其它状态。以当前 `model.jobs` 按 id 覆盖快照，保证 picker 看到本次 reducer 变更；
 * reducer 本身仍不读取 slotHolders。 */
function slotHolderJobs(model: Model): Iterable<Job> {
  if (model.slotHolders === undefined) return model.jobs.values()
  const byId = new Map(model.slotHolders.map((job) => [job.id, job]))
  for (const job of model.jobs.values()) {
    if (ACTIVE_JOB_STATUSES.has(job.status)) byId.set(job.id, job)
    else byId.delete(job.id)
  }
  return byId.values()
}

/** 该 runner 上占槽 job 数 ≥ maxConcurrent（manager/03 isBusy 的定义）。 */
function activeJobCount(model: Model, runnerId: RunnerId): number {
  let n = 0
  for (const job of slotHolderJobs(model)) {
    if (job.runnerId === runnerId && ACTIVE_JOB_STATUSES.has(job.status)) n++
  }
  return n
}

function isBusy(model: Model, runnerId: RunnerId): boolean {
  const runner = model.runners.get(runnerId)
  if (!runner) return true
  return activeJobCount(model, runnerId) >= runner.maxConcurrent
}

function onlineRunners(model: Model) {
  // 🔴 这条过滤**保留**，不是"写死只选 docker"的遗留——它是协议安全闸门，跟 tags 无关，
  // docs/design/26 也没有要求删掉它：v1 Docker JobSpec 没有 native target/factsHash 字段，
  // v2 native runner（executorKind='native'）即使在线也不能进入旧 picker，否则旧
  // `/v1/jobs/next` 可能收到它解析不了的语义（两条协议链完全独立，见 docs/design/21）。
  //
  // ⚠️ **阶段 1 新增的"宿主机直接执行"runner 不需要一个新的 executorKind 值**——从 manager
  // 的角度看，它跟 docker runner 走的是同一套 v1 协议（同一个 /v1/runners/register、同一份
  // JobSpec），区别只在于 runner 收到 JobSpec 之后本地怎么执行（docker run 还是直接跑命令），
  // 而"怎么执行"正是准则 3 明确说 manager 不该知道、也不该管的那件事。所以这类新 runner
  // 注册时 `executorKind` 就是默认值 `docker`，本函数完全不用改就能覆盖到它们——
  // 真正决定它们能不能接活的是下面新加的 tags 子集匹配。
  return [...model.runners.values()].filter((r) => r.online && r.executorKind === 'docker')
}

function compatibleOnlineRunners(model: Model) {
  return onlineRunners(model).filter((runner) => runner.protocolCompatible)
}

/**
 * 【2026-08-27 真机事故】一台 runner（runner-linux-3）进程用户不在 `docker` 组：注册成功、心跳
 * 正常、管理页显示在线，**却永远跑不成任何构建**。QA 连续两次重试，两次都被派到同一台——
 * 因为它是"该 project 最近一次用过的那台"，粘性规则直接选中它。**越重试越粘**，而失败的人
 * 会以为是自己的问题（每次重试得到同样的结果）。
 *
 * 【为什么不能简单地"上次失败就不偏向"】那会让**编译错**这种最常见的失败每次都换机器，
 * 把热 workspace 和 gradle 缓存全丢掉——编译错不是机器的问题，换一台只会更慢。所以必须
 * 区分两类失败，而区分的依据**只能是结构化的 `errorCode`，不能去匹配错误文本**（runner 侧
 * 刻意没有对 docker 的 stderr 做二次解读，manager 这层更不该猜）。
 *
 * 【这个集合为什么只有四个码——它是"能确定的子集"，不是"全部 runner 侧失败"】
 *   - `IMAGE_FAILED`：runner 上取不到镜像。今天那次 daemon 不可达就走这条（`ensure_image_present`
 *     失败）。就算是"镜像 tag 真的写错了"，它也仍然是"这台机器上没有这个镜像"这个 per-runner
 *     事实；而且那种情况下每台都会同样失败、构建本来就不可能成功，丢掉 workspace 热度不构成损失。
 *   - `RUNNER_RESTARTED` / `EXECUTION_LOST`：manager 自己判定的（reducer.ts `failJob`）——
 *     runner 执行到一半重启 / 执行体丢了，都是机器侧事实，与构建内容无关。
 *   - `WORKSPACE_NOT_WRITABLE`（2026-08-28 workspace 属主事故）：runner 在 docker run 之前的
 *     可写性探针判定的——workspace 目录属主/权限与构建容器 uid 不匹配（典型：runner 以 root
 *     跑、建出 root 属主目录，容器以 1000 写不进）。这是**这台机器的部署形态**问题，换一台
 *     （属主正确的那台）就好，跟构建内容无关；不换机器则每次重试都原地失败——跟 2026-08-27
 *     runner-linux-3 docker 组那次"越重试越粘"是同一个形态。
 *
 * ⚠️ **这个集合覆盖不到 `errorCode = null` 的那些失败**——runner 侧的"创建 workspace 目录
 * 失败 / `docker run` 编排失败 / 产物收集失败"上报的都是 `null`，而**构建本身失败（非零
 * 退出码）上报的也是 `null`**。那一半由下面 `neverStarted()` 的结构信号补，补不到的部分
 * 仍按"构建失败"处理（继续偏向）。
 *
 * ⚠️ 判据是**保守**的：不确定的一律当构建失败。误判成"构建失败"只是少换一次机器；误判成
 * "机器坏了"会把正常的粘性打散、天天冷启动——两个方向的代价不对等。
 */
export const RUNNER_SIDE_ERROR_CODES: ReadonlySet<JobErrorCode> = new Set<JobErrorCode>([
  'IMAGE_FAILED',
  'RUNNER_RESTARTED',
  'EXECUTION_LOST',
  'WORKSPACE_NOT_WRITABLE',
])

/**
 * 第二个判据：**这个 job 根本没开始跑过**。
 *
 * 【为什么这是个结构信号，不是猜】runner 在 `exec/mod.rs` 里的上报顺序是固定的：
 * 创建 workspace 目录 → 检查镜像 → **上报 `running`** → 才 `docker run`。manager 收到
 * `running` 才写 `startedAt`（reducer.ts）。所以
 *
 *   **`startedAt === null` ⇒ 容器从来没起来过 ⇒ 这次失败不可能是"构建自己跑挂了"**
 *
 * ——编译错必须先有容器在跑。这条推理走的是协议里已有的状态时间线，不是去读错误文本
 * 猜意思（runner 侧刻意没对 docker 的 stderr 做分类，manager 这层更不该猜）。
 *
 * 【只用来消歧 `errorCode === null`，绝不越过已知码】已知码是 runner 明确表达的意思，
 * 比这个间接推理更权威。典型例子 `NETWORK_SESSION_REQUIRED`（构建声明 relay 但拿不到
 * session）同样发生在 `running` 之前、`startedAt` 也是 null，但它的常见成因是**客户端没连**
 * ——换机器帮不上忙，反而让这个人每次重试都冷启动一台新机器。所以结构信号只在"runner
 * 什么都没说"时才启用。
 *
 * 【已知假阳性，接受，代价有界】`running` 那次上报是 fire-and-forget 的：POST 失败时 runner
 * 只 warn 一句、构建照常继续（`check_stale` 的 `Err` 分支，注释原文"不影响构建继续"）。
 * 于是"上报丢了 + 之后真的编译错"会被误判成 runner 侧失败。**代价是多一次冷启动，不是
 * 错误的答案**；而漏判的代价是继续粘在一台跑不成构建的机器上（今天的事故）。两边不对等，
 * 选择接受这个假阳性。
 *
 * 【仍然覆盖不到】`docker run` 编排失败、产物收集失败——它们发生在 `running` 之后，
 * `startedAt` 非空，跟编译错在 manager 这侧仍然完全同形。要覆盖它们需要 runner 上报一个
 * 分类字段（跨端协议改动，已报 team-lead）。**不要在这里用错误文本去补这个缺口。**
 *
 * 限定 `status === 'failed'`：`expired` / `canceled` 也常常 `startedAt === null`，但那是
 * 租约到期（多为客户端不再续租）和人为取消，跟机器好坏无关，不该记在 runner 头上。
 */
export function neverStarted(job: Job): boolean {
  return job.status === 'failed' && job.errorCode === null && job.startedAt === null
}

/**
 * 该 project 下，**最近一次终态 job 是 runner 侧失败**的那些 runner。
 *
 * 只看"最近一次"而不是"历史上失败过"：机器故障会被修好（今天 runner-linux-3 就当天修好了），
 * 一次成功的构建应该立刻把这台机器的嫌疑清掉，否则这个降级会变成永久黑名单——那需要一套
 * 解除机制，而"看最近一次"天然自愈，不需要任何额外状态。
 */
function runnerSideFailedRecently(model: Model, project: string): Set<RunnerId> {
  const latestTerminalPerRunner = new Map<RunnerId, Job>()
  for (const job of model.jobs.values()) {
    if (job.project !== project) continue
    if (job.runnerId === null) continue
    if (!TERMINAL_STATUSES.has(job.status)) continue
    const prev = latestTerminalPerRunner.get(job.runnerId)
    // finishedAt 才是"这台机器最近一次表现如何"的时间轴；null（理论上终态必有）回落 createdAt。
    const at = job.finishedAt ?? job.createdAt
    const prevAt = prev ? (prev.finishedAt ?? prev.createdAt) : -1
    if (!prev || at > prevAt) latestTerminalPerRunner.set(job.runnerId, job)
  }

  const suspect = new Set<RunnerId>()
  for (const [runnerId, job] of latestTerminalPerRunner) {
    const runnerSide = (job.errorCode !== null && RUNNER_SIDE_ERROR_CODES.has(job.errorCode)) || neverStarted(job)
    if (runnerSide) suspect.add(runnerId)
  }
  return suspect
}

/**
 * 2026-11-25 防死粘逃生阀：同一个 `(project, workspaceTag)` 在同一台 runner 上最近连续两次
 * `failed`，且最近一次是代码零变动原样重试（`syncStats.mode === 'none'`）⇒ 将该 runner 临时
 * 标为 suspect 软降级，自动改派另一台空闲健康机。
 *
 * 边界说明：
 * - 正常改代码修复编译错（`syncStats.mode !== 'none'`）不触发，继续复用热 workspace 缓存；
 * - 仅失败 1 次（即使 `mode === 'none'`）不触发；
 * - 按 `(project, workspaceTag)` 隔离，其他正常工作的 workspace 不受影响；
 * - 一旦在该 runner 上出现一次非连续失败（如 `succeeded`），下次即自然恢复。
 */
function repeatedNoChangeFailuresForWorkspace(
  model: Model,
  project: string,
  workspaceTag: string | null | undefined,
): Set<RunnerId> {
  const suspect = new Set<RunnerId>()
  if (!workspaceTag) return suspect

  const perRunner = new Map<RunnerId, Job[]>()
  for (const job of model.jobs.values()) {
    if (job.project !== project) continue
    if (job.workspaceTag !== workspaceTag) continue
    if (job.runnerId === null) continue
    if (!TERMINAL_STATUSES.has(job.status)) continue
    const list = perRunner.get(job.runnerId)
    if (list) list.push(job)
    else perRunner.set(job.runnerId, [job])
  }

  for (const [runnerId, jobs] of perRunner) {
    if (jobs.length < 2) continue
    jobs.sort((a, b) => {
      const aAt = a.finishedAt ?? a.createdAt
      const bAt = b.finishedAt ?? b.createdAt
      if (bAt !== aAt) return bAt - aAt
      return b.createdAt - a.createdAt
    })
    const latest = jobs[0]!
    const prev = jobs[1]!
    if (latest.status === 'failed' && prev.status === 'failed' && latest.syncStats?.mode === 'none') {
      suspect.add(runnerId)
    }
  }
  return suspect
}

/** 该 project 下"最近一次构建过的 runner"——真实实现来自 workspaces 表
 *  （按 lastBuildAt 取最大一行）；模型层没有 workspaces 表，改用"最近一次该
 *  project 的非 waiting job 用过的 runner"来逼近同一语义，足够模型测试使用。
 *  身份模型改造（决策 2）：粘性维度从旧 (device,project) 收敛为 project（多机共享亲和性）；
 * projectId 的跨租户隔离由上游 selector 和鉴权层保证。 */
function preferredRunnerId(model: Model, project: string): RunnerId | null {
  let best: Job | null = null
  for (const job of model.jobs.values()) {
    if (job.project !== project) continue
    if (job.runnerId === null) continue
    if (!best || job.createdAt > best.createdAt) best = job
  }
  return best?.runnerId ?? null
}

/** 已经在给这个 project 跑活跃 job 的 runner 集合——不变量是「同 (runnerId, project) ≤ 1 活跃
 *  job」，调度时跳过这些 runner，否则新 job 派过去会撞不变量（同一台 runner 的共享 workspace
 * 只有一个写者）。返回空集 = 所有 runner 都空闲，可并发派到不同 runner。 */
function busyWithProject(model: Model, project: string): Set<RunnerId> {
  const busy = new Set<RunnerId>()
  for (const job of slotHolderJobs(model)) {
    if (job.project === project && job.runnerId !== null && ACTIVE_JOB_STATUSES.has(job.status)) {
      busy.add(job.runnerId)
    }
  }
  return busy
}

/** 两种模式共用同一套粘性/负载策略；差别只在候选集合，不能复制两份后逐渐漂移。
 *  #74：进入粘性/负载选择前，先按能力过滤——job 所需能力必须全在 runner 已报能力里，否则
 *  不派给它。这个过滤与 protocolCompatible（observe/enforce）正交，两种模式都生效。
 *  docs/design/26 准则 3：同一步再加一层 tags 子集过滤——job 声明的 tags 必须全在 runner
 *  的 tags 里。**这是两个独立的过滤条件，不是同一个**：capabilities 是 runner 自己上报的
 *  协议事实，tags 是人配置的归属声明；一台 runner 可能能力齐全但不该接这个项目的活
 *  （tags 不符），也可能 tags 对但缺协议能力（capabilities 不符）——两者都要过，任一个
 *  不满足都不进候选集。 */
type IdlestCandidate = {
  r: ReturnType<typeof onlineRunners>[number]
  load: number
  suspect: number
}

/**
 * 磁盘 tiebreak 的排序键。
 *
 * 🔴 **非 Observed（null）不得当"最空"**。曾经 `model-bridge` 用 `?? 100` 把"没磁盘数据"
 * 投影成 100%，于是它在这个降序排序里排到最前（"没数据被优待"）；改成 null 之后如果直接参与
 * 减法，`null - n` 会被 JS 静默强制转成 `0 - n`——又是一次"编一个数字"，这次把未知当成"最满"。
 * 这里显式给未知一个严格小于任何合法百分比（[0,100]）的键值：**未知磁盘永远排在有已知读数的
 * 机器之后**，与"没数据不优待"一致，也不假装它是满盘。
 *
 * 「谁是 null」有两种，都不是"数据很多、可以随便挑"的情形：刚注册还没发过心跳的机器，
 * 以及心跳里报 `totalBytes=0`（旧 wire 的"测不出磁盘"哨兵）的机器。两者都不该因为
 * "不知道它剩多少"而在 tiebreak 里占便宜。
 */
const DISK_UNKNOWN_RANK = -1

function diskFreeRank(freePct: number | null): number {
  return freePct === null ? DISK_UNKNOWN_RANK : freePct
}

function compareIdlestCandidates(a: IdlestCandidate, b: IdlestCandidate): number {
  return a.suspect - b.suspect || a.load - b.load || diskFreeRank(b.r.diskFreePct) - diskFreeRank(a.r.diskFreePct)
}

function pickFromCandidates(
  model: Model,
  project: string,
  requiredCapabilities: string[],
  jobTags: readonly string[],
  candidates: ReturnType<typeof onlineRunners>,
  loadAwareSwitch?: LoadAwareSchedulingSwitch,
  workspaceTag?: string | null,
): PickedRunner | null {
  // 跳过「已经在这个 project 跑活跃 job」的 runner——保证「先选一台没在跑这个 project 的
  // runner、再建 job」的顺序成立（不变量 (runnerId, project) ≤ 1）。
  const busy = busyWithProject(model, project)
  const eligible = candidates.filter(
    (r) =>
      !busy.has(r.id) &&
      requiredCapabilities.every((c) => r.capabilities.includes(c)) &&
      runnerSatisfiesJobTags(jobTags, r.tags),
  )

  // 2026-08-27：该 project 最近一次在这台机器上是 **runner 侧**失败（见
  // RUNNER_SIDE_ERROR_CODES 的长注释）。**软降级，不是排除**——它仍在候选里，只是排到最后。
  // 2026-11-25：叠加同 `(project, workspaceTag)` 零代码变动连续失败 ≥ 2 次的逃生信号。
  const suspect = new Set<RunnerId>(runnerSideFailedRecently(model, project))
  for (const id of repeatedNoChangeFailuresForWorkspace(model, project, workspaceTag)) {
    suspect.add(id)
  }

  const rawPreferred = preferredRunnerId(model, project)
  // ①「不偏向」：刚刚在它上面因为机器原因失败过，就不再享受粘性优待。构建本身失败
  // （编译错等）不在 suspect 里，粘性照旧——热 workspace 和 gradle 缓存不能因为一次编译错就丢。
  const preferred = rawPreferred !== null && suspect.has(rawPreferred) ? null : rawPreferred

  // 调度可观测性：为什么没用首选——四个互斥分支，与 allocationReason 枚举一一对应。
  // rawPreferred 始终原样带出（preferredRunnerId 字段），这里只算"没用的原因"。
  const preferredMissReason =
    rawPreferred === null
      ? ('no-history' as const)
      : suspect.has(rawPreferred)
        ? ('preferred-suspect' as const)
        : eligible.some((r) => r.id === rawPreferred)
          ? ('preferred-busy' as const)
          : ('preferred-unavailable' as const)

  if (preferred) {
    const r = eligible.find((r) => r.id === preferred)
    if (r && !isBusy(model, r.id)) {
      return { id: r.id, sticky: true, coldStart: false, candidateCount: eligible.length, preferredRunnerId: rawPreferred, allocationReason: 'sticky-hit' }
    }
  }

  // ②【只做①是不够的，这一层才让它真的换机器】把 suspect 排到负载均衡排序的最后。
  // 只做①的话：preferred 置空后走下面这个排序，而排序键是 (load, diskFreePct)——一台刚
  // 失败的机器恰恰是空闲的（load=0），磁盘也往往最空，于是**它很可能立刻又被排到第一**，
  // 重试还是落回同一台坏机器，事故现场原样重现，只是不再叫“粘性”了。真机那次三台 runner
  // 大都空闲，正是这个形态。所以判定必须同时作用在两处。
  const idlestCandidates = eligible
    .map((r) => ({ r, load: activeJobCount(model, r.id), suspect: suspect.has(r.id) ? 1 : 0 }))
    .filter((x) => x.load < x.r.maxConcurrent)
  // 【合并记录】main 09-09（`2f01414`）这里用的是 `compareDiskFreePctDescending`——它对未知
  // 值"判平、靠数组原有顺序"，而本实现（`compareIdlestCandidates` → `diskFreeRank`）让未知
  // 严格劣于任何已知读数（`-1`），**不依赖排序稳定性**。按 A1 裁决采用本实现。
  const baseline = [...idlestCandidates].sort(compareIdlestCandidates)[0]
  const idlest =
    baseline && loadAwareSwitch?.enabled
      ? idlestCandidates
          .filter((candidate) => {
            if (candidate.r.id === baseline.r.id) return false
            const comparison = compareLoadAwareResources(baseline.r, candidate.r)
            return comparison.comparable && comparison.equivalentDiff > loadAwareSwitch.threshold
          })
          .sort(compareIdlestCandidates)[0] ?? baseline
      : baseline
  if (idlest) {
    return {
      id: idlest.r.id,
      sticky: false,
      // coldStart 的含义是"这次没落在原来那台上"，比较对象要用**原始**首选，不是被降级
      // 置空后的那个——否则一次机器故障会把调度统计里的 coldStart 记成 false（没换机器），
      // 与事实相反。
      coldStart: idlest.r.id !== rawPreferred,
      candidateCount: eligible.length,
      preferredRunnerId: rawPreferred,
      allocationReason: preferredMissReason,
    }
  }

  // 全忙：仍派给首选（排队等它）。这里用 `preferred`（已降级）——机器坏了就别再排队等它了。
  if (preferred && eligible.some((r) => r.id === preferred)) {
    return { id: preferred, sticky: true, coldStart: false, candidateCount: eligible.length, preferredRunnerId: rawPreferred, allocationReason: 'preferred-queued' }
  }

  // 最后的兜底：全忙且没有可用首选。仍然优先挑非 suspect 的那台，
  // 「一台坏机器」不该因为它排在数组前面就继续接活。
  const fallback = eligible.find((r) => !suspect.has(r.id)) ?? eligible[0]
  return fallback
    ? {
        id: fallback.id,
        sticky: false,
        coldStart: true,
        candidateCount: eligible.length,
        preferredRunnerId: rawPreferred,
        allocationReason: preferredMissReason,
      }
    : null
}

/** docs/manager/03「pickRunner：粘性两条规则的具体实现」的直译。observe 模式用它，协议
 * unknown/incompatible 都继续参与候选，保证 #58 phase① 的纯观测语义。 */
export const defaultPickRunner: PickRunnerFn = (model, project, requiredCapabilities, jobTags, workspaceTag) =>
  pickFromCandidates(model, project, requiredCapabilities, jobTags ?? [], onlineRunners(model), undefined, workspaceTag)

/** #76 enforce 模式：保留在线语义，但只向协议已明确 compatible 的 runner 分配新 job。 */
export const compatiblePickRunner: PickRunnerFn = (model, project, requiredCapabilities, jobTags, workspaceTag) =>
  pickFromCandidates(model, project, requiredCapabilities, jobTags ?? [], compatibleOnlineRunners(model), undefined, workspaceTag)

/** 生产 app 使用的 picker：开关在每次决策时读取，PATCH 后无需重建 reducer。 */
export function createLoadAwarePickRunner(loadAwareSwitch: LoadAwareSchedulingSwitch, enforceProtocol = false): PickRunnerFn {
  return (model, project, requiredCapabilities, jobTags, workspaceTag) => {
    const candidates = enforceProtocol ? compatibleOnlineRunners(model) : onlineRunners(model)
    return pickFromCandidates(model, project, requiredCapabilities, jobTags ?? [], candidates, loadAwareSwitch, workspaceTag)
  }
}

/** 测试专用：固定按给定顺序回答，与真实调度策略解耦。用完即返回 null（NO_RUNNER）。 */
export function scriptedPicker(sequence: (PickedRunner | null)[]): PickRunnerFn {
  let i = 0
  return () => {
    if (i >= sequence.length) return null
    return sequence[i++] ?? null
  }
}

/** 测试专用：永远返回同一个 runner（sticky=true, coldStart=false）。 */
export function constantPicker(runnerId: RunnerId): PickRunnerFn {
  return () => ({ id: runnerId, sticky: true, coldStart: false, candidateCount: 1 })
}
