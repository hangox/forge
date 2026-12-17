// manager/src/routes/runners.ts —— POST /v1/runners/register、POST /v1/runners/heartbeat、
// GET /v1/runners/jobs/next（长轮询）。

import { and, asc, eq, inArray, isNull } from 'drizzle-orm'
import { zValidator } from '@hono/zod-validator'
import { z } from 'zod'
import { Hono } from 'hono'
import { heartbeat as heartbeatSchema, registerRunner, reportWorkspace, runnerShuttingDown } from '../../schema/api.ts'
import { jobSpec as jobSpecSchema, type JobSpec } from '../../schema/entities.ts'
import { loadModelSlice, persistTransition } from '../db/model-bridge.ts'
import { jobs as jobsTable, runners as runnersTable, tokens as tokensTable, workspaces as workspacesTable } from '../db/schema.ts'
import { clampWaitSeconds, nextJob } from '../core/longpoll.ts'
import { HEARTBEAT_OFFLINE_MS } from '../core/model/reducer.ts'
import { SLOT_OCCUPYING_STATUSES } from '../core/model/types.ts'
import type { AppDeps } from '../deps.ts'
import { bootstrapAuth, projectAuth, runnerAuth, type AuthVariables } from '../middleware/auth.ts'
import { ApiError, invalidBody } from '../lib/errors.ts'
import { activeReservationsFor, diskDecision, NO_DISK_DECISION, pendingCancels, pickLruWorkspaces, type DiskDecision } from '../lib/heartbeat.ts'
import { normalizeHeartbeatDisk, normalizeStoredDisk, storedDiskColumns } from '../lib/disk-observation.ts'
import { graceClearPatchOnHeartbeat, isRunnerInDeployGrace } from '../lib/runner-grace.ts'
import { newExecutionId, newRunnerId, newRunnerToken, newTokenId } from '../lib/id.ts'
import { MAX_ARTIFACT_BYTES } from '../lib/constants.ts'
import { observeRunnerProtocol, readRunnerCapabilities, readRunnerProtocol, readRunnerTunnelWireVersion } from '../lib/protocol.ts'
import { normalizeRunnerPhase } from '../lib/runner-phase.ts'
import { now } from '../lib/time.ts'
import { hashToken } from '../lib/token.ts'
import { workspacePath } from '../lib/workspace-path.ts'

/**
 * long-poll 领活的核心：一次完整的、以数据库为准的领取尝试。
 *
 * 【Selector 选择：byRunnerId，用于 Assign】
 * model-bridge.ts 的注释表已经把 Assign 归在 byRunnerId 组——它只需要"这台 runner 上最老的
 * 一个 queued job"，不涉及其它 (projectId,project) 的 waiting 同伴（Assign 事件本身不触发
 * onJobTerminal，job 到 assigned 还早着呢，没有任何 job 在这一步进终态）。用 byRunnerId 而
 * 不是 all，是因为 Assign 只读/写这台 runner 名下的 job，其它 runner 的 job 与本次决策无关。
 */
function tryAssign(deps: AppDeps, runnerId: string): JobSpec | null {
  const t = now()
  const before = loadModelSlice(deps.db, { kind: 'byRunnerId', runnerId }, t, deps.telemetrySampleStore)
  const executionId = newExecutionId()
  const result = deps.reduce(before, { type: 'Assign', runnerId, executionId })

  if (result.kind === 'empty') return null // 204：没有可领的活，合法空转（manager/03）
  if (!result.accepted || !result.jobId) return null // RUNNER_NOT_FOUND 等防御性兜底

  // 出口校验失败必须回滚Assign，不能把坏记录留成assigned并占用执行槽。
  return deps.db.transaction(() => {
    persistTransition(deps.db, before, result)
    return buildJobSpec(deps.db, result.jobId!)
  })
}

/** Assign 落库后，job 行的内容列（command/config/...）已经齐全，拼出 runner 要的 JobSpec。 */
function buildJobSpec(db: AppDeps['db'], jobId: string): JobSpec {
  const jobRow = db.select().from(jobsTable).where(eq(jobsTable.id, jobId)).get()
  if (!jobRow || !jobRow.runnerId || !jobRow.executionId || !jobRow.reservationId) {
    // Assign 事件的落库结果理应总是带全这几个字段（handleAssign 同一步写的）——到这里还缺，
    // 说明 persistTransition 与 Model 的契约被破坏了，这是编程错误，不是可预期的业务分支。
    throw new Error(`buildJobSpec: job ${jobId} 缺少 Assign 后必须具备的 runnerId/executionId/reservationId`)
  }
  const runnerRow = db.select().from(runnersTable).where(eq(runnersTable.id, jobRow.runnerId)).get()
  if (!runnerRow) throw new Error(`buildJobSpec: runner ${jobRow.runnerId} 不存在`)

  const candidate = {
    jobId: jobRow.id,
    executionId: jobRow.executionId,
    jobSecret: jobRow.jobSecret,
    projectId: jobRow.projectId,
    project: jobRow.project,
    workspaceTag: jobRow.workspaceTag,
    workspace: workspacePath(runnerRow.workspaceRoot, jobRow.projectId, jobRow.project, jobRow.workspaceTag),
    reservationId: jobRow.reservationId,
    // 🔴 `none` 分支没有 `tag` 字段（没有镜像就没有可解析的 tag）——不能像其余三个分支那样
    // 无条件 `{...config.image, tag: imageTag}`：那会往 `{source:'none'}` 上多塞一个
    // `tag: null`，而 runner 侧 typify 生成的 `JobSpecImage::None` 变体不接受这个多余字段
    // （discriminated union 的每个分支各自 `deny_unknown_fields`），会导致 runner 反序列化
    // JobSpec 直接失败——这正是 §㊾ 记录过的那类"看起来无害的合并，实际打破另一层校验"。
    image: jobRow.config.image.source === 'none' ? { source: 'none' as const } : { ...jobRow.config.image, tag: jobRow.imageTag! },
    command: jobRow.command,
    executionPlan: jobRow.config.executionPlan,
    artifacts: jobRow.artifacts,
    mounts: jobRow.config.mounts,
    dockerArgs: jobRow.config.dockerArgs,
    env: jobRow.config.env,
    limits: { maxArtifactBytes: MAX_ARTIFACT_BYTES },
    relay: jobRow.config.relay,
  } satisfies JobSpec
  const validated = jobSpecSchema.safeParse(candidate)
  if (!validated.success) {
    // 只报字段与规则，不把env/argv中的潜在凭据写进错误响应。
    const fields = validated.error.issues.map((issue) => issue.path.join('.') || 'JobSpec').join(', ')
    throw new ApiError('JOB_SPEC_INVALID', `存储的JobSpec违反执行协议约束（job=${jobId}，字段=${fields}）；未分配执行，请检查command/executionPlan等快照数据`)
  }
  // 校验不重写旧记录的缺省字段，避免仅加出口守卫就改变既有wire形态。
  return candidate
}

export function runnersRoute(deps: AppDeps) {
  const { db, config } = deps
  const app = new Hono<{ Variables: AuthVariables }>()

  app.post('/register', bootstrapAuth(config), zValidator('json', registerRunner.req, invalidBody), (c) => {
    const body = c.req.valid('json')
    const t = now()

    // name 唯一（runners_name_uq）：先查一次给出干净的 409，DB 唯一索引兜底真正的并发安全网
    // （manager/03「互斥锁」：单事件循环 + 这里全程没有 await，check 和写之间没有让出窗口）。
    const existing = db.select({ id: runnersTable.id }).from(runnersTable).where(eq(runnersTable.name, body.name)).get()
    if (existing) throw new ApiError('NAME_TAKEN')

    const runnerId = newRunnerId()
    const runnerToken = newRunnerToken()
    const tokenId = newTokenId()

    // 【Selector 选择：byRunnerId，用于 RegisterRunner】
    // 这是一次全新 runnerId 的注册，byRunnerId 加载到的 job 集合天然为空（还没有任何 job 引用
    // 它）——RegisterRunner 事件本来就不读写任何 job，jobs 部分加载什么都不影响正确性。
    // runners 表按 model-bridge.ts 的约定始终整体加载，与 selector.kind 无关。
    const before = loadModelSlice(db, { kind: 'byRunnerId', runnerId }, t, deps.telemetrySampleStore)
    const result = deps.reduce(before, { type: 'RegisterRunner', runnerId, epoch: 0, maxConcurrent: body.maxConcurrent })
    persistTransition(db, before, result, {
      newRunnerContent: new Map([
        [
          runnerId,
          {
            name: body.name,
            hostname: body.hostname,
            httpUrl: body.httpUrl,
            workspaceRoot: body.workspaceRoot,
            labels: body.labels,
            // 🔴 docs/design/39 阶段 1（方案 (a)）：注册请求体里的 `tags` **收下但不落库**
            // ——新机器的 tags 由人在管理页配。zod 侧保留该字段纯粹是为了旧 runner 二进制
            // 注册时不被 400 拒绝（拒绝 = 新机器装不上）。
            //
            // ⚠️ **不要顺手把 `tags: body.tags` 加回来**，也不要因为"zod 里有这个字段而路由
            // 不读它"就认为这是个 bug —— 注册侧与心跳侧的"顺手修复"**触发条件完全相同**
            // （都是 zod 有字段、路由不读它），两处都是【故意不读】。心跳侧有一段同样形态的
            // 反向告警（见本文件 heartbeat 分支），两处必须保持一致（§67：同一个动作有 N 个
            // 调用点时，形态要一致；只在一处留告警，下一个人只会看到不在的那一半）。
            //
            // 🔴 而且加回这一行**运行时没有任何效果**（model-bridge 的 INSERT 也不读它），
            // 所以它连"行为变了"这个信号都不会产生；要真正复发，得有人同时把 model-bridge
            // 那行也改回去。这正是它比心跳侧更需要一条反向告警的原因。
            // 回归入口：`src/__tests__/api-main-path.test.ts` 的
            // 「注册请求体里带 tags 被忽略：runners.tags 落库为空数组，字段仍被接受」——
            // 实测把两处一起改回会让它变红（红在 tags 列断言上）。
          },
        ],
      ]),
    })

    db.insert(tokensTable)
      .values({ id: tokenId, kind: 'runner', role: 'admin', hash: hashToken(runnerToken), runnerId, createdAt: t })
      .run()

    // register 是首次观测的机会；后续二进制原地升级不会重新注册，runnerAuth 内的 heartbeat
    // 观察才是持续权威来源。
    observeRunnerProtocol(
      db,
      runnerId,
      readRunnerProtocol((name) => c.req.header(name)),
      readRunnerTunnelWireVersion((name) => c.req.header(name)),
      readRunnerCapabilities((name) => c.req.header(name)),
    )

    return c.json({ runnerId, runnerToken } satisfies z.infer<typeof registerRunner.res>)
  })

  app.post('/heartbeat', runnerAuth(db), zValidator('json', heartbeatSchema.req, invalidBody), (c) => {
    const { runnerId } = c.get('runner')
    const body = c.req.valid('json')
    const t = now()

    // 【Selector 选择：byRunnerId，用于 Heartbeat】
    // model-bridge.ts 明确把 Heartbeat 归在 byRunnerId 组：一个 runner（maxConcurrent>1 时）
    // 可能同时跑多个不同 (projectId,project) 的活跃 job，reconcile 失败其中任一个都要走
    // onJobTerminal 的提升逻辑，必须按"该 runner 的活跃 job + 各自所属 workspace 的 waiting
    // 同伴"分组加载——用 byJobId 只覆盖单个 job 的那一组，不够；用 all 会把全库 job 都拖进来，
    // 心跳是最高频的请求（10s 一次），代价不该由它来付。byRunnerId 恰好是这次 diff 需要的最小集合。
    const before = loadModelSlice(db, { kind: 'byRunnerId', runnerId }, t, deps.telemetrySampleStore)
    const result = deps.reduce(before, {
      type: 'Heartbeat',
      runnerId,
      epoch: body.epoch,
      activeJobs: body.activeJobs.map((j) => ({ jobId: j.jobId, executionId: j.executionId })),
    })
    if (!result.accepted) {
      // RUNNER_NOT_FOUND：runnerAuth 已经确认这个 token 对应的 tokens 行存在且 runnerId 非空，
      // 但 runners 表里找不到这一行——数据不一致，如实报 404 而不是掩盖成 500。
      throw new ApiError('NOT_FOUND', 'runner 记录不存在（token 与 runners 表不一致）')
    }
    // 【T6 / docs/design/32 §4.3】把这次心跳的磁盘读数规范化一次，**写库与回收判断共用同一个
    // 结果**——两处各自解读一遍 `body.diskFreePct` 正是下面那个数据丢失缺陷的来源形态。
    const disk = normalizeHeartbeatDisk(body.diskFreePct, body.diskTotalBytes)
    const diskCols = storedDiskColumns(disk, body.diskTotalBytes)

    // 将状态机迁移、activeJobs.phase 校准与磁盘读数合并进单个 BEGIN IMMEDIATE 事务，
    // 消除单次心跳 3~N 次独立写事务的锁争用与多次 fsync 开销。
    const phaseUpdates = body.activeJobs.map((j) => ({
      jobId: j.jobId,
      executionId: j.executionId,
      phase: normalizeRunnerPhase(j.phase, 'heartbeat activeJobs'),
    }))
    persistTransition(db, before, result, {
      postWrite: (tx) => {
        for (const u of phaseUpdates) {
          tx.update(jobsTable)
            .set({ phase: u.phase })
            .where(and(eq(jobsTable.runnerId, runnerId), eq(jobsTable.executionId, u.executionId)))
            .run()
        }
        const currentRunner = tx
          .select({
            maintenanceUntil: runnersTable.maintenanceUntil,
            maintenanceReason: runnersTable.maintenanceReason,
            maintenanceStartEpoch: runnersTable.maintenanceStartEpoch,
            gracefulShutdownUntil: runnersTable.gracefulShutdownUntil,
            gracefulShutdownEpoch: runnersTable.gracefulShutdownEpoch,
          })
          .from(runnersTable)
          .where(eq(runnersTable.id, runnerId))
          .get()
        const graceClear = currentRunner ? graceClearPatchOnHeartbeat(currentRunner, body.epoch, t) : {}
        tx.update(runnersTable).set({ ...diskCols, ...graceClear }).where(eq(runnersTable.id, runnerId)).run()
      },
    })
    if (phaseUpdates.length > 0) {
      deps.jobEventBus.emitMany(phaseUpdates.map((u) => u.jobId))
    }

    // 🔴 心跳【不再写 tags】（docs/design/39 阶段 1）：tags 的唯一写入点是
    // `PATCH /api/runners/:id`。`body.tags` 仍在 wire 上被接受（旧 runner 二进制还在发），
    // 但这里【故意不读它】——删掉这段判断等于让旧 runner 的上报静默失效，这是设计意图。
    //
    // ⚠️ 不要"顺手"把 `body.tags` 接回来，也不要因为"zod 里有这个字段而路由不读它"就
    // 认为这是个 bug：那会把两个写入源重新引入，正是这次改造要消灭的东西。
    // 曾经的 `if (body.tags !== undefined) { … reportedTags / tags … }` 在这里，
    // 连同 `tagsManagedByManager` 的接管判断一并删除。
    //
    // 想在本地快速确认这条纪律还成立：`src/__tests__/api-main-path.test.ts` 的
    // "旧 runner 发来带 tags 的心跳 ⇒ 200 且 runners.tags 列不变" 那条用例，把它接回来
    // 会让那条【变红】（红在 tags 列断言上，不是返回码断言上）。

    // 🔴 【T6 安全修复 —— 这是**改变行为**的修复，不是"只是加了个展示"，见下面注释与 commit message】
    // 只有**真实 Observed** 的读数才允许进入低水位判断。修复前这里是直接
    // `diskDecision(body.diskFreePct)`：旧 wire 用 `freePct=0, totalBytes=0` 表示"测不出磁盘"
    // （磁盘总量不可能是 0，是既有的失败哨兵语义），而 `0 < 10` ⇒ emergency/wanted 双双为 true
    // ⇒ 立刻返回 reclaimTargets 让 runner 去删工作区。**把"测不出"当成了"快满了"，会删数据。**
    // 现在 Unknown / Stale（含旧哨兵、未观测、陈旧）一律不触发回收、不调用 pickLruWorkspaces。
    // 阈值常量（DISK_EMERGENCY_PCT / DISK_RECLAIM_WANTED_PCT）没有动，这里加的只是
    // "这个读数到底可不可信"的前置门。
    //
    // 【合并记录】main 09-09 的 `2f01414` 曾在同一处加过一道过渡期门（`effectiveDiskFreePct`
    // + 可空 `diskDecision`）；按本分支的四态终态合并时那道门被 `disk-observation.ts` 取代
    // （main 自己的注释就写着"接入四态后删除该过渡判断"）。门槛语义两边一致，没有丢失。
    const decision: DiskDecision = disk.status === 'observed' ? diskDecision(disk.freePct) : NO_DISK_DECISION
    const reclaimTargets = decision.wanted ? pickLruWorkspaces(db, runnerId, t) : []
    if (decision.emergency && reclaimTargets.length === 0) {
      // alert(DISK_CRITICAL_NO_TARGET,...)：manager/03 说这要上页面红条，T9 不做 UI，
      // 先落一条结构化日志，不吞掉这个信号。
      // `decision.emergency` 为 true ⇒ 上面只可能走 observed 分支 ⇒ 这里的值是合法满盘读数。
      console.warn(`[manager] DISK_CRITICAL_NO_TARGET runnerId=${runnerId} diskFreePct=${body.diskFreePct}`)
    }
    // markRunnerUnschedulable 未实现：见 lib/heartbeat.ts 文件头的已知简化说明。

    // 告警钩子（docs/design/46）：在状态机与磁盘列落库之后同步评估并异步入队，绝不阻塞心跳响应。
    for (const nextJob of result.model.jobs.values()) {
      if (nextJob.runnerId !== runnerId) continue
      const prevJob = before.jobs.get(nextJob.id)
      if (
        prevJob &&
        prevJob.status !== 'failed' &&
        nextJob.status === 'failed' &&
        (nextJob.errorCode === 'RUNNER_RESTARTED' || nextJob.errorCode === 'EXECUTION_LOST')
      ) {
        deps.alertWatcher.onRunnerFault({
          runnerId,
          faultKind: nextJob.errorCode,
          jobId: nextJob.id,
          project: nextJob.project,
          error: nextJob.error,
          errorCode: nextJob.errorCode,
          timestamp: t,
        })
      }
    }
    deps.alertWatcher.onHeartbeat({
      runnerId,
      disk,
      reclaimTargetsCount: reclaimTargets.length,
      timestamp: t,
    })

    // 🔴 `satisfies` 不是装饰，它是这条响应唯一的编译期防线。
    // 2026-08-27 生产缺陷（reclaimTargets 的 deviceId/projectId 分叉，生产刷了 353 次）能潜伏
    // 两天，正是因为这里是一个**裸对象字面量**：契约在 schema/api.ts、实现在这里，两边没有
    // 任何东西绑住。runner 侧的类型是从契约生成的（必然一致），**唯一能漂的就是这个手写对象**。
    // 加上之后，字段名写错/漏字段是 `tsc` 报错——反证过：把契约改回 `deviceId`，tsc 立刻报
    // `Property 'deviceId' is missing`，也就是说这行若早存在，那个缺陷根本提交不上来。
    // ⚠️ 别换成 `as`：`as` 是断言（会闭嘴），`satisfies` 是校验（会报错）。
    return c.json({
      cancelJobIds: pendingCancels(db, runnerId),
      reclaimWanted: decision.wanted,
      reclaimTargets,
      // 全量列表，不是增量（评审后删除了 releasedReservations 字段）：runner 侧"在列表里的续期，
      // 不在列表里的直接清除"。activeReservationsFor 是独立查询、不是从 byRunnerId 加载的
      // slice 派生——这点必须保持，否则全量语义会不完整（reviewer 已核实这条依赖关系）。
      activeReservations: activeReservationsFor(db, runnerId, t),
    } satisfies z.infer<typeof heartbeatSchema.res>)
  })

  app.get('/jobs/next', runnerAuth(db), async (c) => {
    const { runnerId } = c.get('runner')
    const waitParam = c.req.query('wait')
    const waitSeconds = clampWaitSeconds(waitParam ? Number(waitParam) : 30)
    const signal = c.req.raw.signal

    const spec = await nextJob(runnerId, waitSeconds, signal, () => tryAssign(deps, runnerId))
    if (!spec) return c.body(null, 204)
    return c.json(spec)
  })

  app.post('/shutting-down', runnerAuth(db), zValidator('json', runnerShuttingDown.req, invalidBody), (c) => {
    const { runnerId } = c.get('runner')
    const body = c.req.valid('json')
    const t = now()
    const existing = db
      .select({
        id: runnersTable.id,
        epoch: runnersTable.epoch,
        retiredAt: runnersTable.retiredAt,
        gracefulShutdownUntil: runnersTable.gracefulShutdownUntil,
      })
      .from(runnersTable)
      .where(eq(runnersTable.id, runnerId))
      .get()
    if (!existing) throw new ApiError('NOT_FOUND', 'runner 不存在')

    const graceSec = body.graceSeconds ?? 180
    if (existing.retiredAt === null && body.epoch >= existing.epoch) {
      const graceUntil = t + graceSec * 1000
      db.update(runnersTable)
        .set({
          gracefulShutdownUntil: graceUntil,
          gracefulShutdownEpoch: body.epoch,
        })
        .where(eq(runnersTable.id, runnerId))
        .run()
      deps.alertWatcher.onRunnerDeployGraceStarted(runnerId, t)
      return c.json({ graceUntil } satisfies z.infer<typeof runnerShuttingDown.res>)
    }

    return c.json({ graceUntil: existing.gracefulShutdownUntil ?? t } satisfies z.infer<typeof runnerShuttingDown.res>)
  })

  return app
}

/**
 * POST /v1/workspaces/report —— runner 上报 workspace 台账（docs/manager/02「workspaces/report」）。
 * 这是 `workspaces` 表唯一的写入方——`lib/heartbeat.ts` 的 `pickLruWorkspaces`（磁盘水位回收
 * 候选扫描）和调度侧的 LRU/亲和逻辑都读这张表，它空着时那些逻辑走各自的 fallback 分支。
 * `bytes = 0` 表示该 workspace 已不存在（回收执行后上报删除），manager 删行；否则 upsert
 *（复合主键 runnerId+projectId+workspaceTag 冲突时覆盖）。
 *
 * 【为什么独立成 route、不塞在 runnersRoute 里】文档规范路径是 `/v1/workspaces/report`（docs/
 * manager/02 §POST /v1/workspaces/report），而 runnersRoute 挂在 `/v1/runners` 前缀下——把这段
 * 塞进去会让实际路径变成 `/v1/runners/workspaces/report`，跟 runner 侧 `report_workspace` 调的
 * `/v1/workspaces/report` 对不上（404，workspaces 表永远空，issue_workspace_capability 的「最近
 * runner」随之永远 NO_RUNNER）。这是 T20 relay-only 真实环回暴露的挂载错误（#92 遗留，之前没人
 * 真正跑过 workspaces/report 的端到端链路）。独立挂 `/v1/workspaces` 前缀，路由路径用 `/report`。
 */
export function workspacesReportRoute(deps: AppDeps) {
  const { db } = deps
  const app = new Hono<{ Variables: AuthVariables }>()

  app.post('/report', runnerAuth(db), zValidator('json', reportWorkspace.req, invalidBody), (c) => {
    const { runnerId } = c.get('runner')
    const body = c.req.valid('json')

    if (body.bytes === 0) {
      db.delete(workspacesTable)
        .where(
          and(
            eq(workspacesTable.runnerId, runnerId),
            eq(workspacesTable.projectId, body.projectId),
            eq(workspacesTable.workspaceTag, body.workspaceTag),
            eq(workspacesTable.project, body.project),
          ),
        )
        .run()
      return c.json({})
    }

    db.insert(workspacesTable)
      .values({
        runnerId,
        projectId: body.projectId,
        workspaceTag: body.workspaceTag,
        project: body.project,
        bytes: body.bytes,
        lastBuildAt: body.lastBuildAt,
        syncedCommit: body.syncedCommit ?? null,
        syncRulesHash: body.syncRulesHash,
        manifestVersion: body.manifestVersion,
      })
      .onConflictDoUpdate({
        target: [workspacesTable.runnerId, workspacesTable.projectId, workspacesTable.workspaceTag],
        set: {
          bytes: body.bytes,
          lastBuildAt: body.lastBuildAt,
          syncedCommit: body.syncedCommit ?? null,
          syncRulesHash: body.syncRulesHash,
          manifestVersion: body.manifestVersion,
        },
      })
      .run()

    return c.json({})
  })

  return app
}

/**
 * GET /v1/runners —— 供 projectAuth 客户端（`forge runners`）只读查询池内 v1 runner 与 tags。
 *
 * 🔴 仅返回脱敏摘要（id / name / state / online / tags / activeJobs / maxConcurrent / diskFreePct），
 * 严禁透出 httpUrl / hostname / irohEndpointAddr / workspaceRoot / labels 等运维拓扑字段。
 * 🔴 独立挂载在 `/v1/runners` 下，与管理面 `/api/runners` 及机密控制面路由完全隔离。
 */
export function projectRunnersRoute(deps: AppDeps) {
  const { db } = deps
  const app = new Hono<{ Variables: AuthVariables }>()

  app.get('/', projectAuth(db), (c) => {
    const t = now()
    const rows = db
      .select()
      .from(runnersTable)
      .where(and(isNull(runnersTable.retiredAt), eq(runnersTable.executorKind, 'docker')))
      .orderBy(asc(runnersTable.name))
      .all()

    const activeRows = db
      .select({ runnerId: jobsTable.runnerId })
      .from(jobsTable)
      .where(inArray(jobsTable.status, [...SLOT_OCCUPYING_STATUSES]))
      .all()
    const activeCountByRunner = new Map<string, number>()
    for (const row of activeRows) {
      if (!row.runnerId) continue
      activeCountByRunner.set(row.runnerId, (activeCountByRunner.get(row.runnerId) ?? 0) + 1)
    }

    const items = rows.map((row) => {
      const online =
        row.state === 'active' &&
        !isRunnerInDeployGrace(row, t) &&
        row.lastHeartbeatAt !== null &&
        t - row.lastHeartbeatAt <= HEARTBEAT_OFFLINE_MS
      const disk = normalizeStoredDisk(
        { diskFreePct: row.diskFreePct, diskTotalBytes: row.diskTotal, lastHeartbeatAt: row.lastHeartbeatAt },
        t,
      )
      const diskFreePct = disk.status === 'observed' ? disk.freePct : disk.status === 'stale' ? disk.lastFreePct : null

      return {
        id: row.id,
        name: row.name,
        state: row.state,
        online,
        tags: row.tags,
        activeJobs: activeCountByRunner.get(row.id) ?? 0,
        maxConcurrent: row.maxConcurrent,
        diskFreePct,
      }
    })

    return c.json({ items })
  })

  return app
}
