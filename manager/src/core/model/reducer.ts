// manager/src/core/model/reducer.ts
//
// job 状态机的纯 reducer：`reduce(model, event) -> TransitionResult`。
// 没有数据库、没有 HTTP、没有系统时钟——时间只通过 `AdvanceTime` 事件推进（model.now），
// ID 只通过 model 内部的单调计数器产生（不读任何外部随机源）。
//
// 真实实现（未来的 manager/src/routes、manager/src/db）只负责：
//   校验协议层输入 → 开 DB 事务 → 调用这里的 reduce() 做决策 → 把 diff 落库 → 提交后把
//   `model.emitted` 里新产生的事件发给 SSE 订阅者。
// 这样这份 reducer 不是"另一套理想化逻辑"，而是产品状态机本体
//（docs/testing/02-状态机模型测试.md §8 的组件级落地要求）。
//
// 权威依据：docs/manager/01-数据模型.md（状态机全图）、docs/manager/03-调度与租约.md
//（allocate/提升/expireStale/心跳对账/取消 fence 的具体逻辑，本文件的函数名与其伪代码基本对应）。

import type { PickRunnerFn } from './picker.ts'
import type {
  DomainEvent,
  Event,
  Job,
  JobId,
  JobResult,
  JobStatus,
  Model,
  ReducerModel,
  Runner,
  TransitionResult,
} from './types.ts'
import { ACTIVE_JOB_STATUSES, isTerminal } from './types.ts'

export const LEASE_MS = 60_000
// 【#91 隐性耦合护栏，靠注释表达】30s 掉线阈值 ≈ 3 次心跳间隔（runner 侧固定 10s，见
// crates/forge-runner/src/main.rs 心跳循环末尾的 sleep）。这个"必须是整数倍"的比例约束没法
// 用 import/类型系统表达，只能靠两边注释互相指向——改任一个数字前先看另一个：把 runner 心跳
// 从 10s 调到接近或超过 30s 而这里不同步调大，会让正常在线的 runner 被误判掉线。见 TODO.md
//「runner 心跳间隔与 manager 掉线判定阈值」。
export const HEARTBEAT_OFFLINE_MS = 30_000

// 【#109 EXECUTION_LOST 竞态护栏】assigned 是瞬态：manager 在响应 `GET /v1/jobs/next` 时就把
// job 置成 assigned，但 runner 要等 HTTP 响应回到本地、`run_job` 真正跑起来才把它插进
// `activeJobs`——这个窗口（HTTP 往返 + runner 处理，亚秒级）内若恰好发一次心跳，job 的
// executionId 不在 activeJobs 里，会被 `handleHeartbeat` ②的"execution 消失"误判成
// EXECUTION_LOST（#38 压测实测 18 次里 1 次，窗口 72ms）。给 assigned 状态 2 个心跳周期
// （20s）的宽限：窗口内缺席不算数，超过才判死。running 状态不享受这个宽限——running 意味着
// runner 已经上报过"开始执行"，此时缺席 activeJobs 就是真丢（容器真没了 / runner 没登记）。
export const ASSIGNED_GRACE_MS = 20_000

// ─────────────────────────────────────────────
// 构造
// ─────────────────────────────────────────────

export function createModel(now = 0): Model {
  return {
    now,
    jobs: new Map(),
    runners: new Map(),
    emitted: [],
  }
}

export interface ReduceDeps {
  pickRunner: PickRunnerFn
  /** 可选：reducer 里需要「留痕但不改变状态」的异常情况（如 replaceJobId 跨 project）经此上报。 */
  warn?: (message: string) => void
}

// ─────────────────────────────────────────────
// 内部小工具：全部返回"新 model"，不原地修改传入的 model（不变量 10 的基础）
// ─────────────────────────────────────────────

function cloneModel(model: ReducerModel): ReducerModel {
  // 展开保留 picker-only 的只读视图，但 reducer 不按字段名读取它；状态迁移仍只 clone
  // jobs/runners 两张状态 Map，避免把额外视图变成状态机副作用来源。
  return {
    ...model,
    jobs: new Map(model.jobs),
    runners: new Map(model.runners),
    emitted: model.emitted,
  }
}

function withJob(model: ReducerModel, job: Job): ReducerModel {
  const m = cloneModel(model)
  m.jobs.set(job.id, job)
  return m
}

function withRunner(model: ReducerModel, runner: Runner): ReducerModel {
  const m = cloneModel(model)
  m.runners.set(runner.id, runner)
  return m
}

function emit(model: ReducerModel, event: DomainEvent): ReducerModel {
  const m = cloneModel(model)
  m.emitted = [...m.emitted, event]
  return m
}

function accepted(model: ReducerModel, jobId?: JobId): TransitionResult {
  return { kind: 'accepted', accepted: true, model, jobId }
}

function rejected(model: ReducerModel, code: string, jobId?: JobId): TransitionResult {
  return { kind: 'rejected', accepted: false, code, model, jobId }
}

function stale(model: ReducerModel, jobId?: JobId): TransitionResult {
  return { kind: 'stale', accepted: false, code: 'STALE', model, jobId }
}

function idempotent(model: ReducerModel, jobId?: JobId): TransitionResult {
  return { kind: 'idempotent', accepted: true, model, jobId }
}

function empty(model: ReducerModel): TransitionResult {
  return { kind: 'empty', accepted: true, model }
}

function findActiveJob(model: ReducerModel, runnerId: string | null, project: string): Job | undefined {
  for (const job of model.jobs.values()) {
    if (job.runnerId === runnerId && job.project === project && ACTIVE_JOB_STATUSES.has(job.status)) {
      return job
    }
  }
  return undefined
}

function jobsOnRunner(model: ReducerModel, runnerId: string, statuses: JobStatus[]): Job[] {
  const set = new Set(statuses)
  return [...model.jobs.values()].filter((j) => j.runnerId === runnerId && set.has(j.status))
}

/** 幂等对比用的指纹：相同输入必须产生相同指纹，输入不同（哪怕只差一个字段）就必须不同。
 *  导出给持久化层用（manager/src/db/model-bridge.ts）：manager/01 的 jobs 表没有专门的
 *  fingerprint 列，重启后要能重新推导出与重启前一致的指纹（从已经落库的 status/error/
 *  errorCode/artifactsResult 反推），否则重启窗口内的幂等判定会失真——用同一个函数才能保证
 *  推导结果和当初写入时一致，不是照着同一个逻辑抄一份第二次实现。 */
export function resultFingerprint(result: JobResult): string {
  return JSON.stringify({
    status: result.status,
    error: result.error ?? null,
    errorCode: result.errorCode ?? null,
    artifacts: result.artifacts.map((a) => ({ index: a.index, sha256: a.sha256, size: a.size })),
  })
}

// ─────────────────────────────────────────────
// onJobTerminal：任一 job 进入终态后必须做的收尾（manager/03 同名函数）
// ─────────────────────────────────────────────

// ⚠️ 实现注意（第三处"把异步当同步"，docs-lander 排查文档时发现）：这个模型把
// releaseReservation（reservation 的释放）当成与 job 终态同一个事务内即时发生的——
// 在**这个纯状态机模型层面**确实如此（manager 的事务边界就是这里）。但真实系统里，
// runner 侧的 reservation 真正被清除要等**下一次心跳**（≤10s），这个窗口不在 job 状态机
// 的建模范围内（reservation 在 runner 本地的生命周期是 runner 的 workspace 子系统状态，
// 不是这里的 Job.reservationId/reservedVersion 字段）。
// 结论是不改机制——manager 侧的提升本来就不能等 runner 心跳，否则提升本身被拖成异步的；
// 被提升 job 的 client 若在这个 ≤10s 窗口内向 runner 发 reserve，会撞 409 ALREADY_RESERVED，
// 这个退避重试语义要在 client 侧实现，不是这个模型该管的事，这里只留一句注释供将来对齐。
function onJobTerminal(model: ReducerModel, deps: ReduceDeps, terminatedJob: Job): ReducerModel {
  let m = model
  m = emit(m, { type: 'status', jobId: terminatedJob.id, status: terminatedJob.status, errorCode: terminatedJob.errorCode })
  m = emit(m, { type: 'done', jobId: terminatedJob.id, status: terminatedJob.status, errorCode: terminatedJob.errorCode })

  // 【BLOCKER 修复】"这个 job 进了终态" 不等于 "这个 job 腾出了活跃槽"——一个从来没占过槽的
  // waiting job 被直接 Cancel，也会走到这里；如果不加这条检查，onJobTerminal 会误以为
  // "有个位置空出来了"，把另一条 waiting 提升，而实际上原来占槽的那个 job（如果有）还在跑。
  // 判定标准只有一个：写完这次终态之后，这个 (runnerId,project) 上**是否仍然存在活跃 job**——
  // 不是"terminatedJob 之前处于什么状态"（那个信号不可靠，见下面 handleSubmit 里 replace
  // 分支必须先取消更老 waiting、再取消活跃 job 本身的顺序要求，两处修法缺一不可）。
  // 身份模型改造（决策 2）：按 (runnerId,project) 判——同一台 runner 的共享 workspace 只有一个写者。
  if (findActiveJob(m, terminatedJob.runnerId, terminatedJob.project)) {
    return m
  }

  // 提升最老的一条 waiting（同一收尾流程里完成，避免两次终态各提升一条 —— races.test.ts 5.1）
  // waiting job 尚未选定 runner，按 project 维度取（不筛 runnerId）。
  const waitingJobs = [...m.jobs.values()]
    .filter(
      (j) =>
        j.project === terminatedJob.project && j.status === 'waiting',
    )
    .sort((a, b) => a.createdAt - b.createdAt)
  const next = waitingJobs[0]
  if (!next) return m

  const picked = deps.pickRunner(m, next.project, next.requiredCapabilities, next.tags, next.workspaceTag)
  if (!picked) return m // 无可用 runner：保持 waiting，下次终态/心跳再试

  const promoted: Job = {
    ...next,
    status: 'leased',
    runnerId: picked.id,
    promotedAt: m.now,
    leaseExpiresAt: m.now + LEASE_MS,
    allocationStats: { sticky: picked.sticky, coldStart: picked.coldStart, candidateCount: picked.candidateCount, preferredRunnerId: picked.preferredRunnerId ?? null, allocationReason: picked.allocationReason ?? null },
  }
  m = withJob(m, promoted)
  m = emit(m, { type: 'allocated', jobId: promoted.id, runnerId: picked.id, leaseUntil: m.now + LEASE_MS })
  m = emit(m, { type: 'status', jobId: promoted.id, status: 'leased' })
  return m
}

function failJob(model: ReducerModel, deps: ReduceDeps, job: Job, errorCode: 'RUNNER_RESTARTED' | 'EXECUTION_LOST'): ReducerModel {
  const updated: Job = {
    ...job,
    status: 'failed',
    finishedAt: model.now,
    error: errorCode === 'RUNNER_RESTARTED' ? 'runner restarted mid-execution' : 'execution lost',
    errorCode,
    uncertainSince: null, // 终态必须清掉（不变量 7），避免刚被 markUncertain 标记又被这里判死时撞车
  }
  let m = withJob(model, updated)
  m = onJobTerminal(m, deps, updated)
  return m
}

// ─────────────────────────────────────────────
// 惰性检查：租约过期 + 心跳超时标 uncertain（manager/03「惰性检查」的哲学——
// 没有 setInterval，谁来问就顺手推进一次）。在 reduce() 顶部对每个事件统一跑一遍。
// ─────────────────────────────────────────────

function runLazyChecks(model: ReducerModel, deps: ReduceDeps): ReducerModel {
  let m = model

  // 租约过期：leased/syncing 且 leaseExpiresAt < now
  const deadLeases = [...m.jobs.values()].filter(
    (j) => (j.status === 'leased' || j.status === 'syncing') && j.leaseExpiresAt !== null && j.leaseExpiresAt < m.now,
  )
  for (const j of deadLeases) {
    const updated: Job = { ...j, status: 'expired', finishedAt: m.now, error: 'lease expired', errorCode: 'LEASE_EXPIRED' }
    m = withJob(m, updated)
    m = onJobTerminal(m, deps, updated)
  }

  // 心跳超时：assigned/running 所在 runner 距上次心跳 > 30s 且尚未标 uncertain
  for (const runner of m.runners.values()) {
    if (runner.lastHeartbeatAt === null) continue
    if (m.now - runner.lastHeartbeatAt <= HEARTBEAT_OFFLINE_MS) continue
    for (const j of jobsOnRunner(m, runner.id, ['assigned', 'running'])) {
      if (j.uncertainSince !== null) continue
      const updated: Job = { ...j, uncertainSince: m.now }
      m = withJob(m, updated)
      m = emit(m, { type: 'uncertain', jobId: updated.id, uncertainSince: m.now })
    }
  }

  return m
}

// ─────────────────────────────────────────────
// 各事件的处理函数
// ─────────────────────────────────────────────

// jobId 由调用方随事件传入（跟 Assign 事件的 executionId 是同一个模式，manager/01 里定义
// 的生成方式是 'job_' + nanoid(12)）——reducer 自己不生成任何 id。早期版本用 Model 内部的
// 单调计数器（nextIds.job）自己生成，看起来"纯"，但持久化层要拿它当 DB 主键，而计数器的
// 种子只能从"当前表里有多少行"这类查询里猜，job 一旦被删除过（未来的归档/清理）这个猜测
// 就会倒退，产生撞号——两条不同的构建拿到同一个 jobId。改成调用方生成后这个问题结构性
// 不存在：nanoid 的碰撞概率不取决于表里还剩多少行。
function handleSubmit(
  model: ReducerModel,
  deps: ReduceDeps,
  event: Extract<Event, { type: 'Submit' }>,
): TransitionResult {
  let m = model
  const jobId = event.jobId

  // 【2026-08-26 真机回归，已修】replaceJobId 曾经只在"没有空闲 runner"分支里才被处理——
  // 之前这里先 pickRunner，找到空闲 runner 就直接 return，replaceJobId 那段代码整段
  // 永远不会被执行到。生产环境常态是"总有台 runner 空着"（这次 5 台机器平时都空闲），
  // 所以旧顺序下 --replace 在日常场景里等于完全不工作——用户的心智模型是"只跑最新的"，
  // 不是"没位置才腾位置"，必须无条件先处理 replaceJobId，不能拿"有没有空闲 runner"当前提。
  //
  // 提前之后不会引入新的排队/卡住场景：`cancelForReplace` 对 `assigned`/`running` 只设
  // `cancelRequestedAt`（异步取消，不改状态），`pickRunner`/`busyWithProject` 不看这个
  // 字段——取消请求发没发出，都不影响"这台 runner 现在忙不忙"的判断。所以：
  //   - 目标 job 在别的 runner 上跑、还有其它空闲 runner：新 job 照样去那台空闲 runner
  //     （不受这次取消影响），只是现在目标 job 会同时收到取消请求——这正是要修的那部分。
  //   - 目标 job 占着唯一的空闲 runner、取消还没生效：`pickRunner` 依然挑不出空位，落
  //     `waiting` 排队——这跟改动前"没有空闲 runner"分支里"取消后重新 pick 仍然失败、
  //     一样落 waiting"的结果完全一致，不是这次改动新引入的退化。
  if (event.replaceJobId) {
    const target = m.jobs.get(event.replaceJobId)
    if (target && target.project === event.project) {
      m = cancelForReplace(m, deps, target, event.jobId)
    } else if (target) {
      // 跨 project 保护：这条安全方向原样保留，只是现在在"有空闲 runner"时也会被检查到
      // （改动前只有走到"没有空闲 runner"分支才会检查）——replaceJobId 存在但属于别的
      // project，client 只会传自己记下的 id，正常绝不该发生。结果同「普通提交」（安全
      // 失败方向：绝不误取消别人的 job），但要留痕可查（与「找不到」的良性静默区分开）。
      deps.warn?.(`replaceJobId ${event.replaceJobId} 属于 project ${target.project}，与本次 ${event.project} 不符，忽略替换、按普通提交处理`)
    }
    // target undefined = 上次那个已经跑完，良性，静默继续。
  }

  // 选 runner（picker 跳过已在跑这个 project 的 runner）——保证「先选一台没在跑这个 project
  // 的 runner、再建 job」的顺序成立（不变量 (runnerId, project) ≤ 1）。有空闲 runner 就立即
  // lease（不同机器可并发派到不同 runner），全部 runner 都在跑这个 project（或离线，或刚
  // 请求取消的目标还没真正腾出来）时落到 queue。
  const picked = deps.pickRunner(m, event.project, event.requiredCapabilities ?? [], event.tags ?? [], event.workspaceTag ?? null)

  if (picked) {
    const job = newJob(jobId, event, m.now)
    const leased: Job = {
      ...job,
      status: 'leased',
      runnerId: picked.id,
      leaseExpiresAt: m.now + LEASE_MS,
      allocationStats: { sticky: picked.sticky, coldStart: picked.coldStart, candidateCount: picked.candidateCount, preferredRunnerId: picked.preferredRunnerId ?? null, allocationReason: picked.allocationReason ?? null },
    }
    return accepted(withJob(m, leased), jobId)
  }

  // 无空闲 runner（全部在跑这个 project / 离线 / replace 后 cancel 是异步的）：queue 等待。
  // executorKind 只收窄 v1 picker 的候选集，不能改变既有 v1 Submit 的 waiting 语义；v1 client
  // 仍可等待 Docker runner 稍后注册/恢复，native runner 则永远不会被 v1 `/jobs/next` 领取。
  const job = newJob(jobId, event, m.now)
  const waiting: Job = { ...job, status: 'waiting' }
  return accepted(withJob(m, waiting), jobId)
}

function newJob(id: JobId, event: Extract<Event, { type: 'Submit' }>, now: number): Job {
  return {
    id,
    projectId: event.projectId,
    project: event.project,
    workspaceTag: event.workspaceTag ?? null,
    runnerId: null,
    status: 'waiting', // 调用方随后立即覆盖为 waiting 或 leased
    clientEndpointId: event.clientEndpointId ?? null,
    submittedByHostname: event.submittedByHostname ?? null,
    transport: event.transport ?? null,
    createdAt: now,
    promotedAt: null,
    readyAt: null,
    assignedAt: null,
    startedAt: null,
    finishedAt: null,
    leaseExpiresAt: null,
    reservationId: null,
    reservedVersion: null,
    runnerEpoch: null,
    executionId: null,
    uncertainSince: null,
    cancelRequestedAt: null,
    canceledByKind: null,
    canceledBy: null,
    cancelAckAt: null,
    cancelFenced: false,
    error: null,
    errorCode: null,
    artifacts: [],
    resultFingerprint: null,
    allocationStats: null,
    syncStats: null,
    executionStats: null,
    requiredCapabilities: event.requiredCapabilities ?? [],
    tags: event.tags ?? [],
  }
}

/** replace 策略下取消"当前活跃 job"：有 runner 在执行则落 cancelRequestedAt（不改状态），
 *  否则直接置 canceled（manager/03 allocate() 内对 requestCancel 的描述）。
 *
 *  🔴 终态守卫（2026-09-03 真机事故修复）：下面 else 分支原来对"非 assigned/running"
 *  一律置 canceled，隐含假设是「不是 assigned/running ⇒ 还没跑完」——但这个假设只在
 *  target 恰好处于 waiting/leased/syncing/queued 时成立。`routes/builds.ts` 加载
 *  replaceJobId 指向的 target 时**有意**不筛状态（active 判断 + replace 策略都要看到
 *  全集），已终态的 job 同样会走到这里：一个真正 succeeded、产物已经回传的 job 被
 *  直接改写成 canceled（cancelAckAt 被设成 model.now——走的是"直接终态"分支；
 *  cancelRequestedAt 却仍是 null——没走"请求取消"分支，两个字段的这个组合正是真机上
 *  三条 job 观察到的确切症状）。
 *  已终态的 job 被 replaceJobId 指向，语义上等价于 handleSubmit 顶部那句「target
 *  undefined = 上次那个已经跑完，良性，静默继续」——理应同样不产生任何写入，直接原样
 *  返回，让调用方按普通提交处理（跟"根本找不到 target"是同一种"良性、静默"）。 */
function cancelForReplace(model: ReducerModel, deps: ReduceDeps, job: Job, replacementJobId: JobId): ReducerModel {
  if (isTerminal(job.status)) return model
  if (job.status === 'assigned' || job.status === 'running') {
    // ⚠️ 这条路径的 canceledBy 存的是**替换它的那个新 job id**，不是 token id——它的"发起方"
    // 就是同一个 project token（信息量为零），而"被哪个构建替换掉了"才是排查时真正想知道的。
    // 有意的不对称，见迁移 0017 的说明。
    return withJob(model, {
      ...job,
      cancelRequestedAt: model.now,
      canceledByKind: 'replace',
      canceledBy: replacementJobId,
    })
  }
  // 🔴 这条分支**直接把 job 打成终态 canceled**（不是"请求取消"），同样要记发起方——
  // 少记它的话，这条路径产生的 canceled 就是 canceledBy=NULL，跟"改动之前的历史行"同形。
  const canceled: Job = {
    ...job,
    status: 'canceled',
    finishedAt: model.now,
    cancelAckAt: model.now,
    canceledByKind: 'replace',
    canceledBy: replacementJobId,
  }
  let m = withJob(model, canceled)
  m = onJobTerminal(m, deps, canceled)
  return m
}

function handleRenewLease(model: ReducerModel, event: Extract<Event, { type: 'RenewLease' }>): TransitionResult {
  const job = model.jobs.get(event.jobId)
  if (!job) return rejected(model, 'JOB_NOT_FOUND', event.jobId)

  if (job.status === 'leased') {
    const updated: Job = { ...job, status: 'syncing', leaseExpiresAt: model.now + LEASE_MS }
    return accepted(withJob(model, updated), job.id)
  }
  if (job.status === 'syncing') {
    const updated: Job = { ...job, leaseExpiresAt: model.now + LEASE_MS }
    return accepted(withJob(model, updated), job.id)
  }
  return rejected(model, 'WRONG_STATE', job.id)
}

function handleRegisterReservation(
  model: ReducerModel,
  event: Extract<Event, { type: 'RegisterReservation' }>,
): TransitionResult {
  const job = model.jobs.get(event.jobId)
  if (!job) return rejected(model, 'JOB_NOT_FOUND', event.jobId)
  // 状态检查排在 runnerId 归属检查之前：一个 waiting job 的 runnerId 恒为 null，
  // 此时"这不是你的 job"（WRONG_RUNNER）不如"这个 job 根本还没到能登记 reservation 的阶段"
  // （WRONG_STATE）更准确——WRONG_STATE 是通用的"当前状态不支持这个操作"信号，应优先判定。
  if (job.status !== 'leased' && job.status !== 'syncing') return rejected(model, 'WRONG_STATE', job.id)
  if (job.runnerId !== event.runnerId) return rejected(model, 'WRONG_RUNNER', job.id)

  const updated: Job = { ...job, reservationId: event.reservationId, reservedVersion: event.manifestVersion }
  return accepted(withJob(model, updated), job.id)
}

function handleReady(model: ReducerModel, event: Extract<Event, { type: 'Ready' }>): TransitionResult {
  const job = model.jobs.get(event.jobId)
  if (!job) return rejected(model, 'JOB_NOT_FOUND', event.jobId)
  if (job.status !== 'leased' && job.status !== 'syncing') return rejected(model, 'WRONG_STATE', job.id)
  if (!event.reservationId || event.manifestVersion === null || event.manifestVersion === undefined) {
    return rejected(model, 'RESERVATION_REQUIRED', job.id)
  }
  // 不变量 2：必须与 RegisterReservation 登记的精确版本一致，否则拒绝——
  // 这也是"reservation 与预同步竞争"里 reserve 先/changeset 后 两种顺序的分界点。
  if (job.reservationId !== event.reservationId || job.reservedVersion !== event.manifestVersion) {
    return rejected(model, 'RESERVATION_MISMATCH', job.id)
  }

  // ready 是瞬态：同一步直接落到 queued（manager/01「ready 是瞬态」）
  const updated: Job = { ...job, status: 'queued', readyAt: model.now, syncStats: event.syncStats }
  let m = withJob(model, updated)
  m = emit(m, { type: 'status', jobId: job.id, status: 'queued' })
  m = emit(m, { type: 'queue', jobId: job.id, workspaceQueuePosition: null, runnerQueuePosition: runnerQueuePosition(m, updated) })
  return accepted(m, job.id)
}

function runnerQueuePosition(model: ReducerModel, job: Job): number {
  if (job.runnerId === null || job.readyAt === null) return 0
  return [...model.jobs.values()].filter(
    (j) => j.runnerId === job.runnerId && j.status === 'queued' && j.readyAt !== null && j.readyAt < job.readyAt!,
  ).length
}

function handleAssign(model: ReducerModel, event: Extract<Event, { type: 'Assign' }>): TransitionResult {
  const runner = model.runners.get(event.runnerId)
  if (!runner) return rejected(model, 'RUNNER_NOT_FOUND')

  const candidates = jobsOnRunner(model, event.runnerId, ['queued']).sort(
    (a, b) => (a.readyAt ?? 0) - (b.readyAt ?? 0),
  )
  const job = candidates[0]
  if (!job) return empty(model) // 204：没有可领的活，合法的空转

  const updated: Job = {
    ...job,
    status: 'assigned',
    assignedAt: model.now,
    runnerEpoch: runner.epoch,
    // executionId 由调用方生成传入（对应真实系统 long-poll handler 里的 newId('exe_')）——
    // reducer 本身不产生随机数/新 ID；job id 现在也是同一个模式（见 handleSubmit 顶部注释），
    // 不再是例外。
    executionId: event.executionId,
  }
  let m = withJob(model, updated)
  m = emit(m, { type: 'status', jobId: job.id, status: 'assigned' })
  return accepted(m, job.id)
}

function handleRunnerStatus(model: ReducerModel, event: Extract<Event, { type: 'RunnerStatus' }>): TransitionResult {
  const job = model.jobs.get(event.jobId)
  if (!job) return rejected(model, 'JOB_NOT_FOUND', event.jobId)
  // job.executionId === null 时不能算"匹配"，即便 event.executionId 也恰好是 null/undefined——
  // 协议上 executionId 永远是非空字符串，一个还没被 assign 过的 job 不可能合法收到这类上报。
  if (job.executionId === null || job.executionId !== event.executionId) {
    return stale(model, job.id)
  }
  if (job.status === 'assigned') {
    const updated: Job = { ...job, status: 'running', startedAt: model.now }
    let m = withJob(model, updated)
    m = emit(m, { type: 'status', jobId: job.id, status: 'running' })
    return accepted(m, job.id)
  }
  if (job.status === 'running') {
    return idempotent(model, job.id) // 重复的 running 状态上报（保活性质的 ping）
  }
  return rejected(model, 'WRONG_STATE', job.id)
}

function handleRunnerResult(model: ReducerModel, deps: ReduceDeps, event: Extract<Event, { type: 'RunnerResult' }>): TransitionResult {
  const job = model.jobs.get(event.jobId)
  if (!job) return rejected(model, 'JOB_NOT_FOUND', event.jobId)

  const execMatches = job.executionId !== null && job.executionId === event.executionId

  // manager/02「迟到 result 的处理规则」列了两条独立的 fence 检查——executionId 与 runnerEpoch，
  // 不能只查其中一个：epoch 对账（B5 reconcile 的 RUNNER_RESTARTED）不会改 job.executionId，
  // 只改 job.status/errorCode，所以"同一个 executionId 但 runnerEpoch 已经是旧值"这种情况，
  // 必须靠单独比对 runnerEpoch 才能识别为 stale，否则会被误判成"内容不同的重复终态"
  // （ALREADY_TERMINAL）而不是"旧进程的迟到结果"（stale）——两者对 client 的含义完全不同。
  const runner = job.runnerId ? model.runners.get(job.runnerId) : undefined
  const epochMatches = !runner || job.runnerEpoch === null || job.runnerEpoch === runner.epoch
  const fenced = !execMatches || !epochMatches

  if (isTerminal(job.status)) {
    if (job.cancelFenced) return stale(model, job.id) // B5 + MAJOR1：fence 之后一律 stale，绝不回改
    if (fenced) return stale(model, job.id) // 旧 attempt / 旧 epoch 的迟到结果
    const fp = resultFingerprint(event.result)
    if (job.status === event.result.status && job.resultFingerprint === fp) {
      return idempotent(model, job.id)
    }
    return rejected(model, 'ALREADY_TERMINAL', job.id)
  }

  if (job.status !== 'assigned' && job.status !== 'running') return rejected(model, 'WRONG_STATE', job.id)
  if (fenced) return stale(model, job.id)

  // 用户的取消意图优先于晚到的执行结果（manager/02：迟到 result 的处理规则）
  const cancelRequested = job.cancelRequestedAt !== null

  // 合法迁移矩阵（testing/02 §2）里 assigned 行没有 succeeded 这条边——容器还没启动就不可能
  // "成功"，succeeded 只能从 running 到达。cancelRequested 已经会把 finalStatus 强改为
  // canceled，那条边两个状态都合法，不受这条检查影响，所以放在 cancelRequested 判断之后。
  if (!cancelRequested && event.result.status === 'succeeded' && job.status === 'assigned') {
    return rejected(model, 'WRONG_STATE', job.id)
  }

  const finalStatus: JobStatus = cancelRequested ? 'canceled' : event.result.status
  const updated: Job = {
    ...job,
    status: finalStatus,
    finishedAt: model.now,
    error: cancelRequested ? null : event.result.error,
    errorCode: cancelRequested ? null : event.result.errorCode,
    artifacts: cancelRequested ? [] : event.result.artifacts,
    executionStats: event.result.executionStats,
    resultFingerprint: resultFingerprint(event.result),
    cancelAckAt: cancelRequested ? model.now : job.cancelAckAt,
    // 终态必须清掉 uncertainSince——否则一个曾经 uncertain 又靠正常 result 收敛的 job 会
    // 违反不变量 7（uncertainSince 非空要求 slot 仍被占用，而终态已经不占槽）。
    uncertainSince: null,
  }
  let m = withJob(model, updated)
  m = onJobTerminal(m, deps, updated)
  return accepted(m, job.id)
}

function handleHeartbeat(model: ReducerModel, deps: ReduceDeps, event: Extract<Event, { type: 'Heartbeat' }>): TransitionResult {
  const runner = model.runners.get(event.runnerId)
  if (!runner) return rejected(model, 'RUNNER_NOT_FOUND')

  let m = model
  let effectiveEpoch = runner.epoch

  // ① 新 epoch 首次心跳 = reconciliation barrier
  if (event.epoch > runner.epoch) {
    for (const j of jobsOnRunner(m, runner.id, ['assigned', 'running'])) {
      if (j.runnerEpoch !== null && j.runnerEpoch < event.epoch) {
        m = failJob(m, deps, j, 'RUNNER_RESTARTED')
      }
    }
    effectiveEpoch = event.epoch
    m = withRunner(m, { ...runner, epoch: event.epoch, lastHeartbeatAt: m.now })
  } else {
    m = withRunner(m, { ...runner, lastHeartbeatAt: m.now })
  }

  // ② 同 epoch 内 execution 消失
  const alive = new Set(event.activeJobs.map((a) => a.executionId))
  for (const j of jobsOnRunner(m, runner.id, ['assigned', 'running'])) {
    if (j.runnerEpoch === effectiveEpoch && j.executionId !== null && !alive.has(j.executionId)) {
      // #109：assigned 缺席 activeJobs 可能只是"manager 已下发、runner 还没登记"的窗口，
      // 给 ASSIGNED_GRACE_MS 宽限；running 缺席才是真的 EXECUTION_LOST，立即判死。
      if (j.status === 'assigned' && j.assignedAt !== null && m.now - j.assignedAt < ASSIGNED_GRACE_MS) {
        continue
      }
      m = failJob(m, deps, j, 'EXECUTION_LOST')
    }
  }

  // ③ 心跳恢复：清掉 uncertain 标记（心跳收到即代表 runner 与 manager 重新连通）
  for (const j of jobsOnRunner(m, runner.id, ['assigned', 'running'])) {
    if (j.uncertainSince !== null) {
      m = withJob(m, { ...j, uncertainSince: null })
    }
  }

  return accepted(m)
}

function handleCancel(model: ReducerModel, deps: ReduceDeps, event: Extract<Event, { type: 'Cancel' }>): TransitionResult {
  const job = model.jobs.get(event.jobId)
  if (!job) return rejected(model, 'JOB_NOT_FOUND', event.jobId)

  if (isTerminal(job.status)) {
    if (job.status === 'canceled') return idempotent(model, job.id) // 幂等友好（manager/02）
    return rejected(model, 'ALREADY_TERMINAL', job.id)
  }

  if (job.status === 'assigned' || job.status === 'running') {
    if (job.cancelRequestedAt !== null) return idempotent(model, job.id)
    // actor 跟 cancelRequestedAt 在同一次写入里落下——分开写会出现"有时间戳没发起方"的中间态，
    // 而那个组合无法区分"还没记"和"记不到"。
    return accepted(
      withJob(model, { ...job, cancelRequestedAt: model.now, canceledByKind: event.actor.kind, canceledBy: event.actor.id }),
      job.id,
    )
  }

  // waiting/leased/syncing/queued：无 runner 在执行，直接置 canceled
  //
  // 🔴 **这条分支同样要记发起方**（2026-09-04 复核抓到：第一版漏了）。它比上面那条更要紧
  // ——`waiting/leased/syncing` 恰恰是现实里最常被取消的状态（还没轮到执行就撤销），
  // 漏了它等于"这个功能在最常见的路径上是空的"，而查出来是空的比没有这个功能更误导人。
  // ⚠️ 参照实现就在本文件的 `cancelForReplace`：它的**两个分支都记了**，而紧挨着的
  // `handleCancel` 只记了活跃那条（§67：同一个动作的 N 处必须一样——这次 N 处里做对的
  // 那一个就在隔壁，同一个作者、同一个提交）。
  const canceled: Job = {
    ...job,
    status: 'canceled',
    finishedAt: model.now,
    cancelAckAt: model.now,
    canceledByKind: event.actor.kind,
    canceledBy: event.actor.id,
  }
  let m = withJob(model, canceled)
  m = onJobTerminal(m, deps, canceled)
  return accepted(m, job.id)
}

function handleForceRelease(model: ReducerModel, deps: ReduceDeps, event: Extract<Event, { type: 'ForceRelease' }>): TransitionResult {
  const job = model.jobs.get(event.jobId)
  if (!job) return rejected(model, 'JOB_NOT_FOUND', event.jobId)

  // ⚠️ 与 docs/testing/02 §3 表格标注的 `WRONG_STATE` 不一致：manager/02-API设计.md「页面写操作」
  // 明确给了更具体的码 `NOT_UNCERTAIN`（"force-release 一个状态并非「未知」的 job"）。
  // 两处文档在这一个错误码上互相矛盾，已 SendMessage 汇报，这里先按 manager/02（更具体、
  // 且与协议 schema 里已冻结的 ERROR_HTTP_STATUS.NOT_UNCERTAIN 一致）实现。
  if (job.uncertainSince === null) return rejected(model, 'NOT_UNCERTAIN', job.id)

  const canceled: Job = {
    ...job,
    status: 'canceled',
    finishedAt: model.now,
    cancelFenced: true,
    cancelAckAt: model.now,
    uncertainSince: null,
    // 🔴 强制释放同样产出 canceled ⇒ 同样要记发起方。**第一版实现漏了这里**——
    // 事件上加了 actor、handleCancel 用了、这里没用，而**类型系统看不出来**
    // （多带一个字段不用不是错误）。是 canceled-by.test.ts 那条 ForceRelease 用例抓到的：
    // `{kind:null, by:null}`。⇒ 少记它 = force-release 出来的 job 跟历史行同形（§㉟）。
    canceledByKind: event.actor.kind,
    canceledBy: event.actor.id,
  }
  let m = withJob(model, canceled)
  m = onJobTerminal(m, deps, canceled)
  return accepted(m, job.id)
}

function handleRegisterRunner(model: ReducerModel, event: Extract<Event, { type: 'RegisterRunner' }>): TransitionResult {
  const runner: Runner = {
    id: event.runnerId,
    epoch: event.epoch,
    maxConcurrent: event.maxConcurrent,
    online: true,
    // 注册响应尚未携带 #58 header；真实 DB 投影会按观测值覆盖。模型层把新注册 runner
    // 视作 unknown/不兼容，使 enforce 不会在它首次 heartbeat 前抢先派活。
    protocolCompatible: false,
    // #74：同样，注册时还没收到 capability header，能力集合为空——需要能力的 job 不会在它
    // 首次 heartbeat 上报能力前被派给它。
    capabilities: [],
    executorKind: 'docker',
    // 注册事件（纯模型层）本身不携带 tags——真实值由 model-bridge 从 DB 行的 `tags` 列投影，
    // 这里跟 capabilities 一样先给空数组占位。⚠️ docs/design/39 阶段 1 之后 tags 只由
    // PATCH 写，注册请求体里带的 tags 已被忽略、不落库。
    tags: [],
    // T6 / docs/design/32 §4.3：注册事件本身不携带磁盘读数（磁盘只随心跳到达）⇒ 规范状态是
    // 「注册后尚无磁盘记录」= unknown(never-observed) ⇒ 当前值缺席，投影成 null。
    // 这里曾经是 `100`（乐观回退），会让刚注册、还没上报过的机器在磁盘 tiebreak 里排最前。
    // 【合并记录】main 09-09（`2f01414`）也把这里改成了 null，结论一致；差异只是我们多写了理由。
    diskFreePct: null,
    logicalCores: null,
    totalMemoryBytes: null,
    idleCpuCapacity: null,
    idleMemoryBytes: null,
    lastHeartbeatAt: model.now,
  }
  return accepted(withRunner(model, runner))
}

// ─────────────────────────────────────────────
// 入口
// ─────────────────────────────────────────────

export function createReducer(deps: ReduceDeps) {
  return function reduce(model: ReducerModel, event: Event): TransitionResult {
    if (event.type === 'AdvanceTime') {
      if (event.to < model.now) {
        return rejected(model, 'TIME_MUST_MOVE_FORWARD')
      }
      const advanced = cloneModel(model)
      advanced.now = event.to
      const settled = runLazyChecks(advanced, deps)
      return accepted(settled)
    }

    const m = runLazyChecks(model, deps)

    switch (event.type) {
      case 'Submit':
        return handleSubmit(m, deps, event)
      case 'RenewLease':
        return handleRenewLease(m, event)
      case 'RegisterReservation':
        return handleRegisterReservation(m, event)
      case 'Ready':
        return handleReady(m, event)
      case 'Assign':
        return handleAssign(m, event)
      case 'RunnerStatus':
        return handleRunnerStatus(m, event)
      case 'RunnerResult':
        return handleRunnerResult(m, deps, event)
      case 'Heartbeat':
        return handleHeartbeat(m, deps, event)
      case 'Cancel':
        return handleCancel(m, deps, event)
      case 'ForceRelease':
        return handleForceRelease(m, deps, event)
      case 'RegisterRunner':
        return handleRegisterRunner(m, event)
      default: {
        const _exhaustive: never = event
        throw new Error(`unhandled event: ${JSON.stringify(_exhaustive)}`)
      }
    }
  }
}

export const defaultReduce = createReducer({ pickRunner: () => null })
