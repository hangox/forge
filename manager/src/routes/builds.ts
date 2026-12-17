// manager/src/routes/builds.ts —— POST /v1/builds、PUT /v1/builds/:id/lease、
// POST /v1/builds/:id/ready、GET /v1/builds/:id、GET /v1/builds、
// DELETE /v1/builds/:id、POST /v1/builds/:id/force-release

import { and, desc, eq, isNull, or, sql, type SQL } from 'drizzle-orm'
import { zValidator } from '@hono/zod-validator'
import { Hono } from 'hono'
import { z } from 'zod'
import { createBuild, listBuilds, postArtifactPullObservations, postReady, putLease } from '../../schema/api.ts'
import { loadModelSlice, persistTransition } from '../db/model-bridge.ts'
import { jobs as jobsTable, runners as runnersTable } from '../db/schema.ts'
import { wakeRunner } from '../core/longpoll.ts'
import { HEARTBEAT_OFFLINE_MS } from '../core/model/reducer.ts'
import type { AppDeps } from '../deps.ts'
import { projectAuth, type AuthVariables } from '../middleware/auth.ts'
import { LIST_BUILDS_DEFAULT_LIMIT, LIST_BUILDS_MAX_LIMIT } from '../lib/constants.ts'
import { ApiError, invalidBody } from '../lib/errors.ts'
import { proxyRunnerRawDownload } from '../lib/log-proxy.ts'
import { buildSnapshotJson } from '../lib/build-snapshot.ts'
import { performCancel, performForceRelease } from '../lib/job-actions.ts'
import { throwJobRejection } from '../lib/job-rejection.ts'
import { jobRowToSummary } from '../lib/job-summary.ts'
import { recordPullObservation } from '../lib/pull-observations.ts'
import { newJobId, newJobSecret } from '../lib/id.ts'
import { checkBuildPolicy } from '../lib/policy.ts'
import {
  etaSecondsFromMedian,
  medianDurationForRunner,
  medianDurationForWaiting,
  runnerQueuePosition,
  workspaceQueuePosition,
} from '../lib/queue.ts'
import { now } from '../lib/time.ts'
import { runnerProtocolStatus } from '../lib/protocol.ts'
import { requiredCapabilities } from '../lib/capabilities.ts'
import { jobTagsFromConfig, runnerSatisfiesJobTags } from '../lib/tags.ts'
import { hashSyncRules, workspacePath } from '../lib/workspace-path.ts'

type RunnerRow = typeof runnersTable.$inferSelect

function isOnlineDockerRunner(runner: RunnerRow, t: number): boolean {
  return (
    runner.executorKind === 'docker' &&
    runner.state === 'active' &&
    runner.lastHeartbeatAt !== null &&
    t - runner.lastHeartbeatAt <= HEARTBEAT_OFFLINE_MS
  )
}

/**
 * enforce 只在“至少有在线 runner，但一个 compatible 候选也没有”时改写 NO_RUNNER 为更准确的
 * RUNNER_PROTOCOL_INCOMPATIBLE。此处复用预加载的 runners 行，不重复扫表，也不会参与状态迁移或产生写入。
 */
function hasOnlineButNoCompatibleRunner(online: readonly RunnerRow[]): boolean {
  return (
    online.length > 0 &&
    online.every(
      (runner) =>
        runnerProtocolStatus({
          digest: runner.controlProtocolDigest,
          revision: runner.controlProtocolRevision,
          minPeerRevision: runner.controlProtocolMinPeerRevision,
        }) !== 'compatible',
    )
  )
}

/**
 * #111：job 声明了能力（如 `relay.enabled` → `job.relay.client.v1`），但没有任何一台在线
 * runner 具备全部所需能力——改写 NO_RUNNER 为更准确的 RUNNER_CAPABILITY_UNSUPPORTED。
 */
function hasOnlineButNoCapableRunner(online: readonly RunnerRow[], requiredCaps: string[]): boolean {
  return (
    online.length > 0 &&
    online.every((runner) => !requiredCaps.every((cap) => (runner.runnerCapabilities ?? []).includes(cap)))
  )
}

/**
 * docs/design/26 准则 3：job 声明了 tags（`.forge/config.toml` 的工程配置），但没有任何
 * 一台在线 runner 的 tags 是它的超集——改写 NO_RUNNER 为更准确的 `RUNNER_TAG_UNSATISFIED`。
 */
function hasOnlineButNoTagCapableRunner(online: readonly RunnerRow[], jobTags: string[]): boolean {
  return online.length > 0 && online.every((runner) => !runnerSatisfiesJobTags(jobTags, runner.tags))
}

/**
 * 给 `RUNNER_TAG_UNSATISFIED` 拼一句**点名哪个 tag**的错误信息——不能只说"tags 不满足"，
 * 那等于什么都没说（用户还是不知道该配哪台机器）。
 *
 * 两种情况分开说，因为它们对应的运维动作不同：
 *   ① 有请求的 tag **在所有在线 runner 上都不存在** ⇒ 点名那个 tag："没有任何在线 runner
 *      具备 tag『X』"——运维要做的是给某台机器加上这个 tag。
 *   ② 每个请求的 tag 都能在某台机器上找到，但**没有一台机器同时具备全部** ⇒ 说清楚这一点，
 *      并列出各在线 runner 现有的 tags，让运维看出该往哪台机器上补——这种情况点名"缺哪个
 *      tag"会产生误导（每个 tag 单独看都不缺，缺的是"同时"）。
 */
function tagUnsatisfiedMessage(jobTags: readonly string[], onlineRunners: { name: string; tags: readonly string[] }[]): string {
  const unionOfOnlineTags = new Set(onlineRunners.flatMap((r) => r.tags))
  const missingEverywhere = jobTags.filter((tag) => !unionOfOnlineTags.has(tag))
  if (missingEverywhere.length > 0) {
    return `没有任何在线 runner 具备 tag：${missingEverywhere.join('、')}（本次构建要求：${jobTags.join('、')}）`
  }
  const perRunner = onlineRunners.map((r) => `${r.name}=[${r.tags.join(',')}]`).join('；')
  return `本次构建要求同时具备 tags：${jobTags.join('、')}——每个 tag 都能在某台在线 runner 上找到，但没有一台同时具备全部。当前在线 runner 各自具备：${perRunner}`
}

/**
 * `jobTags` 为空时命中 `RUNNER_TAG_UNSATISFIED`——跟 `tagUnsatisfiedMessage` 分开一条，
 * 不是因为要指出不同的原因，是因为 `jobTags` 本身是空的，说"本次构建要求 tags：（空）"
 * 没有任何信息量，用户会去检查一个可能根本没有问题的配置文件。
 *
 * 🔴 **只报 manager 确实知道的事实，不猜为什么 `jobTags` 是空的**（2026-09-08 用户拍板
 * 更正）：`jobTags` 为空至少有两种成因——老 client（< v0.10.0）不认识 `tags` 字段、或者
 * 新 client 但这个工程的 `.forge/config.toml` 压根没配 `tags`——manager 手上只有"这个 job
 * 没声明 tags"这一个事实，分不出是哪一种。把"你的客户端可能过旧"写进消息，是把一个
 * **推断**当成**事实**发给用户；真因如果是后者，这句话会把配置问题的人引去升级客户端，
 * 那是 CLAUDE.md §㉞ 的经典形态（不是不说，是说了但说错了）。⇒ 只陈述"没声明 tags"+
 * "在线 runner 都已声明 tags、无匹配目标"这两件 manager 真正核实过的事实，原因留给用户
 * 自己去查（不管真因是哪一种，他都能查到）。
 */
function untaggedJobNoMatchMessage(onlineRunners: { name: string; tags: readonly string[] }[]): string {
  const perRunner = onlineRunners.map((r) => `${r.name}=[${r.tags.join(',')}]`).join('；')
  return `此 job 未声明 tags；当前 ${onlineRunners.length} 台在线 runner 均已声明 tags，无匹配目标。当前在线 runner 各自具备：${perRunner}`
}

export function buildsRoute(deps: AppDeps) {
  const { db } = deps
  const app = new Hono<{ Variables: AuthVariables }>()

  app.post('/', projectAuth(db), zValidator('json', createBuild.req, invalidBody), (c) => {
    const { projectId } = c.get('project')
    const body = c.req.valid('json')
    checkBuildPolicy({ command: body.command, imageTag: body.imageTag, config: body.config })

    const t = now()
    // #74：这次构建所需能力由 config 现算，随事件进状态机——picker 只派给满足的 runner。
    const requiredCaps = requiredCapabilities(body.config)
    // docs/design/26 准则 3：同样从 config 现算，随事件进状态机；picker 只派给
    // tags ⊇ jobTags 的 runner。🔴 2026-09-08 起：空数组（未声明 tags 的 job，通常是
    // < v0.10.0 的旧 client）不再对任何 runner 恒满足，只满足同样没配 tags 的 runner——
    // 见 `lib/tags.ts::runnerSatisfiesJobTags`。
    const jobTags = jobTagsFromConfig(body.config)
    // 单次读取全量 runners：复用同一份快照用于前置门控分类、loadModelSlice 与 leased 响应构建，
    // 消除原本 6 次重复全表扫描。
    const allRunners = db.select().from(runnersTable).all()
    const onlineDockerRunners = allRunners.filter((runner) => isOnlineDockerRunner(runner, t))

    if (deps.config.protocolCompatibility === 'enforce' && hasOnlineButNoCompatibleRunner(onlineDockerRunners)) {
      throw new ApiError('RUNNER_PROTOCOL_INCOMPATIBLE')
    }
    if (requiredCaps.length > 0 && hasOnlineButNoCapableRunner(onlineDockerRunners, requiredCaps)) {
      throw new ApiError('RUNNER_CAPABILITY_UNSUPPORTED')
    }
    if (hasOnlineButNoTagCapableRunner(onlineDockerRunners, jobTags)) {
      const onlineForMessage = onlineDockerRunners.map((r) => ({ name: r.name, tags: r.tags }))
      const message = jobTags.length === 0 ? untaggedJobNoMatchMessage(onlineForMessage) : tagUnsatisfiedMessage(jobTags, onlineForMessage)
      throw new ApiError('RUNNER_TAG_UNSATISFIED', message)
    }

    const jobId = newJobId()
    const jobSecret = newJobSecret()

    // 【Selector 选择：byProjectForSubmit，用于 Submit】传入 replaceJobId / workspaceTag 进行最小化加载，
    // 并复用预加载的 allRunners，将 Submit 的 DB 读取压缩到亚毫秒级。
    const before = loadModelSlice(
      db,
      {
        kind: 'byProjectForSubmit',
        projectId,
        project: body.project,
        replaceJobId: body.replaceJobId ?? null,
        workspaceTag: body.workspaceTag ?? null,
      },
      t,
      deps.telemetrySampleStore,
      allRunners,
    )
    const result = deps.reduce(before, {
      type: 'Submit',
      jobId,
      projectId,
      project: body.project,
      workspaceTag: body.workspaceTag ?? null,
      clientEndpointId: body.clientEndpointId ?? null,
      submittedByHostname: body.submittedByHostname ?? null,
      transport: body.transport ?? null,
      replaceJobId: body.replaceJobId ?? null,
      requiredCapabilities: requiredCaps,
      tags: jobTags,
    })

    if (!result.accepted) {
      // enforce 的“在线但全不兼容”已在进入状态机前 fail fast；到这里的 NO_RUNNER 因此准确
      // 表示根本没有在线 runner。waiting/leased 以外的 Submit 拒绝目前仍只有这一类。
      if (result.code === 'NO_RUNNER') throw new ApiError('NO_RUNNER')
      throwJobRejection(result, jobId)
    }

    persistTransition(db, before, result, {
      newJobContent: new Map([
        [
          jobId,
          {
            command: body.command,
            artifacts: body.artifacts,
            imageTag: body.imageTag,
            config: body.config,
            syncRulesHash: hashSyncRules(body.config.sync),
            jobSecret,
            jobSecretExpiresAt: null, // 终态后才有值，见 routes/jobs.ts 的 result 处理
            workspaceTag: body.workspaceTag ?? null,
            // 客户端环境诊断六列（迁移 0032）——**只接住、原样入库，不校验、不归一化、
            // 不补默认值**，跟上面的 submittedByHostname 同一处理方式（都是纯展示字段，
            // 永不参与鉴权/调度）。旧 client 不发 ⇒ undefined ⇒ `?? null` 落 NULL，
            // 这正是"没记录"而不是"客户端说自己没有版本号"。
            // ⚠️ `clientGitDirty` 的 null/false 不能合并（详情页要区分"未记录"和"干净"），
            // 所以这里也只能 `?? null`，不能写 `?? false`。
            clientVersion: body.clientVersion ?? null,
            clientPlatform: body.clientPlatform ?? null,
            clientOsVersion: body.clientOsVersion ?? null,
            clientGitCommit: body.clientGitCommit ?? null,
            clientGitDirty: body.clientGitDirty ?? null,
            clientInvokedVia: body.clientInvokedVia ?? null,
          },
        ],
      ]),
    })

    const job = result.model.jobs.get(jobId)
    if (!job) throw new Error(`Submit 落库后 model 里找不到 job ${jobId}（persistTransition/reduce 契约被破坏）`)

    if (job.status === 'leased') {
      if (!job.runnerId) throw new Error(`leased 状态的 job ${jobId} 缺 runnerId`)
      const runnerRow = allRunners.find((r) => r.id === job.runnerId)
      if (!runnerRow) throw new Error(`runner ${job.runnerId} 不存在`)
      return c.json({
        jobId,
        status: 'leased' as const,
        runner: { id: runnerRow.id, name: runnerRow.name, httpUrl: runnerRow.httpUrl },
        wsPath: workspacePath(runnerRow.workspaceRoot, projectId, body.project, body.workspaceTag),
        jobSecret,
        leaseUntil: job.leaseExpiresAt,
        workspaceQueuePosition: 0,
        runnerQueuePosition: null,
        etaSeconds: null,
        // 调度可观测性（2026-08-28）： leased 响应带上 allocationStats，client 提交完就能
        // 打印"→ 派给 X（原因）"，不用等轮询。可选字段，旧 client 忽略。
        allocationStats: job.allocationStats,
      })
    }

    // waiting（情形 B）
    // A2（2026-09-04）：位次与 ETA 样本都带上 projectId（鉴权时已解出，且这条 job 的
    // projectId 就是它——Submit 用的就是这个值）。只按名字传 = 同名重建后把上一个租户的
    // 活跃 job 数和本租户的位次混在一起。理由全文见 lib/queue.ts 的函数文档。
    const wqp = workspaceQueuePosition(db, projectId, body.project, job.createdAt)
    const medianMs = medianDurationForWaiting(db, projectId, body.project)
    return c.json({
      jobId,
      status: 'waiting' as const,
      runner: null,
      wsPath: null,
      jobSecret,
      leaseUntil: null,
      workspaceQueuePosition: wqp,
      runnerQueuePosition: null,
      etaSeconds: etaSecondsFromMedian(medianMs, wqp),
    })
  })

  app.put('/:id/lease', projectAuth(db), (c) => {
    const { projectId } = c.get('project')
    const jobId = c.req.param('id')
    const t = now()

    // 【Selector 选择：byJobId，用于 RenewLease】model-bridge.ts 把 RenewLease 归在 byJobId
    // 组：只锚定单个 job，提升逻辑（若这次操作意外触发终态——RenewLease 实际不会，但契约
    // 一视同仁）覆盖它所属 (projectId,project) 的 waiting 同伴即可。
    // 🔴 第 4 参不能省（合并时两侧各改了这一行：main 更新了注释里的键名，我们加了 store 参数）：
    // 漏传 ⇒ 该 slice 的 telemetry 四字段全 null ⇒ 这条路径上的负载覆写被静默关掉。
    const before = loadModelSlice(db, { kind: 'byJobId', jobId }, t, deps.telemetrySampleStore)
    const job = before.jobs.get(jobId)
    // 归属校验：不是这个 job 的 project 来续租——按"不存在"处理，不区分"没有"与"不是你的"，
    // 避免把 jobId 存在性暴露给非归属方（doc 没有为这种情况单独定义 code，此处沿用 404）。
    if (!job || job.projectId !== projectId) throw new ApiError('JOB_NOT_FOUND')

    const result = deps.reduce(before, { type: 'RenewLease', jobId })
    persistTransition(db, before, result)
    if (!result.accepted) throwJobRejection(result, jobId)

    const updated = result.model.jobs.get(jobId)
    // 🔴 这里原来是 `updated?.leaseExpiresAt ?? null`，而契约声明的是 `leaseUntil: number`
    // （非空）。看似"防御性"，实际是把一个**会让对方整条响应解析失败**的值发出去——
    // runner/client 的类型从契约生成，收到 null 就是解析失败，而**报错会出现在它们那边**，
    // 现场却在这一行。这正是 2026-08-27 那个 `reclaimTargets` 缺陷的完整复刻：
    // **错误发生在 A 处，症状出现在 B 处，而 B 处看不出 A**（当时 353 次报错刷在 runner 日志里，
    // 根因在 manager 的一行字段名上）。
    //
    // ⇒ 宁可在这里 500 并说清原因：`RenewLease` 被 accept 之后 `leaseExpiresAt` 必然是
    // `now + LEASE_MS`（reducer.ts handleRenewLease 两个分支都设），为空只可能是 reducer 契约
    // 被破坏，属于"不应该发生"，**发一个坏响应比早失败糟得多**。
    if (!updated || updated.leaseExpiresAt === null) {
      throw new Error(
        `PUT /v1/builds/${jobId}/lease：续租已被 accept，但 job.leaseExpiresAt 为空` +
          `（job 在 model 里${updated ? `存在、status=${updated.status}` : '不存在'}）——` +
          `reducer.handleRenewLease 应保证它非空，这里不发 null 给对端（会让整条响应解析失败），` +
          `见 routes/builds.ts 本行上方注释。`,
      )
    }
    return c.json({ leaseUntil: updated.leaseExpiresAt } satisfies z.infer<typeof putLease.res>)
  })

  app.post('/:id/ready', projectAuth(db), zValidator('json', postReady.req, invalidBody), (c) => {
    const { projectId } = c.get('project')
    const jobId = c.req.param('id')
    const body = c.req.valid('json')
    const t = now()

    // 【Selector 选择：byJobId，用于 Ready】同 RenewLease，理由一致。
    const before = loadModelSlice(db, { kind: 'byJobId', jobId }, t, deps.telemetrySampleStore)
    const job = before.jobs.get(jobId)
    if (!job || job.projectId !== projectId) throw new ApiError('JOB_NOT_FOUND')

    const result = deps.reduce(before, {
      type: 'Ready',
      jobId,
      reservationId: body.reservationId,
      manifestVersion: body.manifestVersion,
      syncStats: body.syncStats,
    })
    persistTransition(db, before, result)
    if (!result.accepted) throwJobRejection(result, jobId)

    const updated = result.model.jobs.get(jobId)
    if (!updated || !updated.runnerId || updated.readyAt === null) {
      throw new Error(`Ready 落库后 job ${jobId} 缺 runnerId/readyAt（不应该发生：handleReady 同一步写 queued）`)
    }

    // 唤醒点：docs/manager/03「唤醒点：POST ready 的事务提交后调用」——先落库再唤醒，
    // 唤醒后的 long-poll 侧会重新走一次 tryAssign 事务，以数据库为准，不依赖这里传的值。
    wakeRunner(updated.runnerId)

    const rqp = runnerQueuePosition(db, updated.runnerId, updated.readyAt)
    // A2（2026-09-04）：窄样本要带 projectId（`job.projectId === projectId` 这条归属校验就在
    // 本路由上面几行，两者必然同值）。见 lib/queue.ts::medianDurationForRunner 的文档。
    const medianMs = medianDurationForRunner(db, updated.runnerId, projectId, job.project)
    return c.json({
      status: 'queued' as const,
      runnerQueuePosition: rqp,
      etaSeconds: etaSecondsFromMedian(medianMs, rqp),
    })
  })

  app.post('/:id/artifact-pull-observations', projectAuth(db), zValidator('json', postArtifactPullObservations.req, invalidBody), (c) => {
    const { projectId } = c.get('project')
    const jobId = c.req.param('id')
    const body = c.req.valid('json')
    // zod superRefine 已保证计数自洽（attempted = succeeded + failed、items.length = attempted）；
    // 归属 + canonical artifact 校验 + 幂等/冲突判定在 lib/pull-observations 的事务里做。
    const { items, ...session } = body
    const result = recordPullObservation(db, jobId, projectId, { session, items })
    return c.json({ pullId: result.pullId, accepted: true, receivedCount: result.receivedCount } satisfies z.infer<typeof postArtifactPullObservations.res>)
  })

  app.get('/:id', projectAuth(db), (c) => {
    const { projectId } = c.get('project')
    const jobId = c.req.param('id')
    const t = now()

    // 【Selector 选择：byJobId，理由同 lease/ready】只锚定单个 job。
    const before = loadModelSlice(db, { kind: 'byJobId', jobId }, t, deps.telemetrySampleStore)
    const job = before.jobs.get(jobId)
    // 归属校验：适用总则的 job 归属校验（docs/manager/02#job-归属校验）——非归属方一律
    // 404，不区分"不存在"与"不是你的"。这是读操作，比 lease/ready 更要紧：不做这层校验
    // 就是把完整 BuildSnapshot 交给任何一个持有效 project token 的调用方。
    if (!job || job.projectId !== projectId) throw new ApiError('JOB_NOT_FOUND')

    // 【惰性过期，team-lead 拍板】GET /:id 是 SSE 断线超过 5 分钟后的降级轮询兜底
    // （docs/client/04「SSE 断线重连」），跟 SSE 建连/keepalive 是同一类"观察状态的路径"
    // （docs/design/03:358），必须先跑一遍惰性检查——否则轮询到的可能是一个租约已经
    // 过期、但还没有任何请求触发清理的旧状态。用 AdvanceTime 而不是别的事件：它是
    // reduce() 里唯一"只推进时间、跑惰性检查，不做别的业务逻辑"的事件类型。这次
    // "读"顺带触发的写不是副作用，是这个系统"没有 setInterval，谁来问谁推进"的设计意图。
    const result = deps.reduce(before, { type: 'AdvanceTime', to: t })
    persistTransition(db, before, result)

    // 惰性检查可能已经把这一行的状态改掉（比如 leased → expired）——重新查一遍完整行，
    // 不用 model 里的 Job（它只有状态机字段，没有 command/jobSecret 等内容列，见
    // model-bridge.ts 文件头「Model 与 DB 行之间的一个关键不对称」）。
    const row = db.select().from(jobsTable).where(eq(jobsTable.id, jobId)).get()
    if (!row) throw new Error(`GET /v1/builds/${jobId}：归属校验通过后查不到这一行了（不应该发生）`)

    if (row.config.executionPlan !== undefined && c.req.header('X-Forge-Execution-Plan-Read-Version') !== '1') {
      throw new ApiError('CLIENT_EXECUTION_PLAN_UNSUPPORTED', '该构建包含多步骤执行计划，请升级 forge 客户端后查看；不能把计划当成空命令')
    }
    return c.json(buildSnapshotJson(db, row, { includeJobSecret: true, includeInvocation: c.req.query('includeInvocation') === '1' }))
  })

  // GET /v1/builds/:id/logs —— `forge logs <job_id>`（#78）的数据源。跟 `/api/jobs/:id/logs`
  // （Web UI 管理页，sessionAuth）走同一条隧道优先 + 直连兜底的日志代理路径，但鉴权用
  // `projectAuth`（Bearer project token）、且**做 job 归属校验**——这条是给 CLI 用的，每个
  // project 只能读自己 project 的日志，不能像管理页那样"任何会话看任何 job"。
  //
  // 归属校验沿用总则（docs/manager/02#job-归属校验，跟 GET /:id / lease / ready / delete
  // 同一条规则）：非归属方一律 404，不区分"不存在"与"不是你的"，避免把 jobId 存在性泄露
  // 给非归属方。这是读操作，比续租/ready 更要紧——不做这层校验，任何一个持有效 project
  // token 的调用方都能读任意其它 project 的构建日志。
  app.get('/:id/logs', projectAuth(db), async (c) => {
    const { projectId } = c.get('project')
    const jobId = c.req.param('id')

    // 【Selector 选择：byJobId，理由同 lease/ready/get】只锚定单个 job。
    const before = loadModelSlice(db, { kind: 'byJobId', jobId }, now(), deps.telemetrySampleStore)
    const job = before.jobs.get(jobId)
    if (!job || job.projectId !== projectId) throw new ApiError('JOB_NOT_FOUND')

    // 归属校验通过后重新读完整行——`runnerId`/`jobSecret` 是内容列，不在 model 的 Job 里
    // （model-bridge.ts「Model 与 DB 行之间的一个关键不对称」），日志代理要用这两个字段。
    const row = db.select().from(jobsTable).where(eq(jobsTable.id, jobId)).get()
    if (!row) throw new Error(`GET /v1/builds/${jobId}/logs：归属校验通过后查不到这一行了（不应该发生）`)
    if (!row.runnerId) throw new ApiError('JOB_NOT_FOUND', '这个 job 还没有分配 runner，没有日志可看')
    const runner = db.select().from(runnersTable).where(eq(runnersTable.id, row.runnerId)).get()
    if (!runner) throw new Error(`GET /v1/builds/${jobId}/logs：runnerId=${row.runnerId} 但 runners 表查不到`)

    // #80：透传客户端的 `?tail=N`——`forge logs --tail N` 只要尾部 N 行，runner 侧
    // `?raw=1&tail=N` 只返回尾部 N 行，不把全量正文经 manager 代理传回（大日志省网络）。
    const tail = c.req.query('tail')
    const tailQuery = tail !== undefined && tail !== '' ? `&tail=${encodeURIComponent(tail)}` : ''
    // `job`（status+startedAt）喂给三支判定（lib/log-proxy.ts classifyLogsAbsence）：还没开始
    // 执行 / 开始执行前就终态的 job 直接短路成 LOGS_NOT_STARTED / LOGS_NEVER_PRODUCED，
    // 不去问 runner——`forge logs` 对一个 syncing 中的 job 得到的提示应该是"还没开始、
    // 稍后再看"，不是"日志没了"。跟 Web 管理页那条 SSE 路径（routes/api-jobs.ts）共用
    // 同一份判定，§㉞：同一事实在两条路径上「能不能重试」必须一致。
    return proxyRunnerRawDownload(
      deps,
      { id: runner.id, httpUrl: runner.httpUrl },
      jobId,
      `/v1/jobs/${jobId}/logs?raw=1${tailQuery}`,
      { 'X-Forge-Job-Secret': row.jobSecret },
      { status: row.status, startedAt: row.startedAt },
    )
  })

  app.delete('/:id', projectAuth(db), (c) => {
    const { projectId } = c.get('project')
    const jobId = c.req.param('id')
    const t = now()

    // 【Selector 选择：byJobId】只做归属校验用；真正推进状态机的部分见 lib/job-actions.ts
    // 的 performCancel（与 DELETE /api/jobs/:id 共用同一实现，docs/manager/02:525）。
    const before = loadModelSlice(db, { kind: 'byJobId', jobId }, t, deps.telemetrySampleStore)
    const job = before.jobs.get(jobId)
    // 归属校验：适用总则的 job 归属校验（docs/manager/02#job-归属校验）——这里防的是
    // "写破坏不是读泄露"（不做校验的后果是任何 project token 都能取消其它 project 的构建），跟
    // GET /:id 校验的理由不同，结论一致：非归属方一律 404，不区分"不存在"与"不是你的"。
    if (!job || job.projectId !== projectId) throw new ApiError('JOB_NOT_FOUND')

    // 取消发起方（迁移 0017）：projectAuth 已经把 tokenId 放在 context 上了，之前只是没往下传。
    // ⇒ 记「入口 = project-token」+「身份 = 哪个 token」。同一 project 下多台机器共用一个
    // token 时 tokenId 区分不了具体是哪台——**这是已知的分辨率上限，不是这一列没用**：
    // 至少能区分"CLI 取消"和"管理页取消"，而在此之前受害者什么都查不到。
    const { tokenId } = c.get('project')
    const result = performCancel(deps, jobId, { kind: 'project-token', id: tokenId })
    return c.json({ ...result, jobId })
  })

  app.post('/:id/force-release', projectAuth(db), (c) => {
    const { projectId } = c.get('project')
    const jobId = c.req.param('id')
    const t = now()

    // 【Selector 选择：byJobId】只做归属校验用；真正推进状态机的部分见
    // lib/job-actions.ts 的 performForceRelease（与 POST /api/jobs/:id/force-release
    // 共用同一实现）。
    const before = loadModelSlice(db, { kind: 'byJobId', jobId }, t, deps.telemetrySampleStore)
    const job = before.jobs.get(jobId)
    if (!job || job.projectId !== projectId) throw new ApiError('JOB_NOT_FOUND')

    // 第 4 个调用点——**是"先 grep 全部 N 处看它们一不一样"这条纪律找出来的**（§67）：
    // 我按记忆只改了三处（CLI cancel、管理页 cancel、管理页 force-release），漏了 CLI 侧的
    // `forge cancel --force`。逐个判断"每处对不对"发现不了它；发现"它们不一样"才会。
    const { tokenId: forceTokenId } = c.get('project')
    const result = performForceRelease(deps, jobId, { kind: 'project-token', id: forceTokenId })
    return c.json(result)
  })

  app.get('/', projectAuth(db), (c) => {
    const { projectId } = c.get('project')
    const rawLimit = c.req.query('limit')
    const limit = resolveLimit(rawLimit)
    // 2026-09-03：`?workspaceTag=` 按提交时的工作目录过滤（`wst_` + sha256(工作目录绝对
    // 路径) 前 12 位，client 侧 `state.rs` 派生、随 POST /v1/builds 带入）。
    //
    // 🔴 **必须在 SQL 的 WHERE 里过滤，不能让客户端拿回来再筛**：`limit` 是在过滤**之前**
    // 应用的，取 20 条回来本地筛很可能一条自己的都没有——而用户会把它读成"我没有构建过"。
    // 那是一个不出声的错（§㉞：不是没显示，是显示了但说错了）。
    //
    // 空串/未提供都当"不过滤"（不做 400）：跟 `resolveLimit` 对非法输入的处理同一套风格
    // ——这个端点没有 req schema，查询参数没有协议层约束，宽松解析 + 不改变语义比报错更
    // 合适（真正会出事的是"过滤了但用户不知道"，那一条由 CLI 的提示负责，见 cli/jobs.rs）。
    const workspaceTag = c.req.query('workspaceTag') || undefined
    // 2026-09-04：`?submittedByEndpointId=` 按**提交机器**过滤（`jobs.submitted_by_endpoint_id`，
    // 迁移 0016）。用这一列而不是 `client_endpoint_id`：后者会被任何一次 capability 签发（pull）
    // 改写成拉取方的值，语义是"最近谁申请过凭据"，不是"谁提交的"——见 network-capabilities.test.ts
    // 那条"两列必须分叉"的契约测试。
    //
    // 解析风格**照抄上面 workspaceTag**：空串/未提供 = 不过滤、不 400（同一个"没有 req schema、
    // 宽松解析"的约定，不发明第二种形态）。两参数同时给出时**不是取交集**——退化规则与为什么不
    // 是交集都写在 listBuildsWhere 的文档里（team-lead 2026-09-04 定 B：语义就是那条 OR）。
    const submittedByEndpointId = c.req.query('submittedByEndpointId') || undefined

    // 本 project 的 JobSummary 倒序列表（docs/manager/02:247-249）。这是一个只读投影，
    // 不涉及状态迁移，不需要过 loadModelSlice/reduce——`loadModelSlice` 的 selector 也没有
    // "某个 projectId+project 名下所有 job"这种 selector（旧函数名 `byDeviceProject` 需要同时给 project，这个
    // 端点没有 project 过滤）。也不触发惰性过期：见 docs/manager/02 该节新增的说明——
    // 这个列表可能比 GET /:id 陈旧（一个已过租约期的 job 这里可能仍显示 leased），是
    // 已知、已写进文档的行为，不是 bug。
    const rows = db
      .select()
      .from(jobsTable)
      .where(listBuildsWhere(projectId, workspaceTag, submittedByEndpointId))
      .orderBy(desc(jobsTable.createdAt), desc(jobsTable.id)) // id 作 tiebreaker：createdAt
      // 不保证唯一（同毫秒并发提交），没有 tiebreaker 时同一批数据两次请求可能返回不同
      // 相对顺序，分页/对照时这种不稳定极难查。
      .limit(limit)
      .all()

    // 本 project 的总条数：**不受 workspaceTag 过滤、也不受 limit 截断影响**。给 CLI 写
    // 「仅显示本工作目录的 N 条；--all 查看全部 M 条」用——用户在另一个 worktree 里看到
    // 列表变短时，能立刻看出是被过滤了、以及被过滤掉多少，而不是以为数据丢了。
    const totalRow = db
      .select({ n: sql<number>`count(*)` })
      .from(jobsTable)
      .where(eq(jobsTable.projectId, projectId))
      .get()

    if (rows.some((row) => row.config.executionPlan !== undefined) && c.req.header('X-Forge-Execution-Plan-Read-Version') !== '1') {
      throw new ApiError('CLIENT_EXECUTION_PLAN_UNSUPPORTED', '列表包含多步骤执行计划，请升级 forge 客户端后查看；不会静默隐藏这些构建')
    }
    return c.json({
      items: rows.map(jobRowToSummary),
      projectTotal: totalRow?.n ?? 0,
    } satisfies z.infer<typeof listBuilds.res>)
  })

  return app
}

/**
 * `GET /v1/builds?limit=` 的 `limit` 解析——`listBuilds`（manager/schema/api.ts）没有
 * `req` schema，这个查询参数完全没有协议层校验，行为由这批实现定（reviewer 报过
 * team-lead 确认，见 `lib/constants.ts` 里两个常量的注释）。
 *
 * 【可以宽容，但不要无声，team-lead 原话】非法输入（缺失、非数字、非整数、≤0）一律回退
 * 默认值，不报错——这是个宽松读端点，没必要为一个查询参数的格式错误让 client 处理一个
 * 新错误码。但静默回退会掩盖 client 自己的 bug（典型场景：client 变量没定义，拼出
 * `?limit=undefined`，服务端安静按默认值处理，client 永远不知道自己传错了）——所以
 * 回退时打一条 warn 日志，留下痕迹，只是不升级成协议错误。
 */
function resolveLimit(raw: string | undefined): number {
  if (raw === undefined) return LIST_BUILDS_DEFAULT_LIMIT
  const parsed = Number(raw)
  if (!Number.isInteger(parsed) || parsed <= 0) {
    console.warn(`[manager] GET /v1/builds 收到非法 limit=${JSON.stringify(raw)}，回退默认值 ${LIST_BUILDS_DEFAULT_LIMIT}`)
    return LIST_BUILDS_DEFAULT_LIMIT
  }
  return Math.min(parsed, LIST_BUILDS_MAX_LIMIT)
}

/**
 * `GET /v1/builds` 的 WHERE 构造（2026-09-04 起有三个可选维度：`projectId` 恒定 + `workspaceTag`
 * + `submittedByEndpointId`）。四种组合，逐条写明是为了让下一个人不必再去推：
 *
 * | 给了什么 | 过滤 |
 * |---|---|
 * | 都没有 | 只按 `projectId`（= `forge jobs --all`，现有行为，一个字节都没变） |
 * | 只给 `workspaceTag` | `projectId ∧ workspaceTag`（现有行为，向后兼容） |
 * | 只给 `submittedByEndpointId` | `projectId ∧ submittedByEndpointId` |
 * | **两个都给** | `projectId ∧ ( submittedByEndpointId = <ep> ∨ ( submittedByEndpointId IS NULL ∧ workspaceTag = <tag> ) )` |
 *
 * 🔴 **两个都给时不是取交集**（team-lead 2026-09-04 定案 B，保持 spec 那条 OR）：机器分支
 * 不受 `workspaceTag` 约束 ⇒ 我在别的目录的新构建照样出现；`workspaceTag` 唯一的职责是把
 * `submitted_by_endpoint_id IS NULL` 的历史行按目录捞回来。看着违反直觉，但改成交集会把我
 * 上周在另一个 worktree 的构建弄丢——那正是上一轮验收里"默认过窄"的病。客户端现在只发
 * `submittedByEndpointId`（不带 tag），这一格保留是给旧调用方/手工调用兜底用。
 *
 * 🔴 **最后那格的退化分支**：`submitted_by_endpoint_id` 是迁移 0016（2026-09-04）新加的列，
 * 生产库 391 条 job 里 366 条（93.6%）是 NULL——迁移**有意不回填**，因为唯一候选数据源
 * `client_endpoint_id` 会被任何一次 pull/credential 签发**改写成拉取方的值**，回填出来的会是
 * "最近谁拉过"却长得像"谁提交的"（生产出一批看起来权威的错误归属，比 NULL 更糟）。
 * ⇒ 历史行只能**退化回目录语义**，不能猜、也不能整批丢弃（丢了用户在旧 worktree 里看不到
 * 自己的构建，那是"不出声的错"）。新 job 有值 ⇒ 走真·按机器那条。
 *
 * ⚠️ 退化分支必须仍然 AND 在 `own`（projectId）之内：`workspaceTag` 只是路径哈希，跨 project
 * 撞值时不带 project 约束会把别的租户的 job 发出去。
 *
 * 每个分支的 `?? own` 只是满足 drizzle `and()` 的返回类型（它把 `undefined` 当合法输出）。
 * 传进来的三个条件在这里都已判过空，运行时走不到那条——真走到了，宁可退化成"只按 project
 * 过滤"，也**不能**返回 `undefined`：`.where(undefined)` 等于没有 WHERE，会把全库 job 发出去。
 */
function listBuildsWhere(
  projectId: string,
  workspaceTag: string | undefined,
  submittedByEndpointId: string | undefined,
): SQL {
  const own = eq(jobsTable.projectId, projectId)

  if (submittedByEndpointId === undefined) {
    if (workspaceTag === undefined) return own
    return and(own, eq(jobsTable.workspaceTag, workspaceTag)) ?? own
  }

  if (workspaceTag === undefined) {
    return and(own, eq(jobsTable.submittedByEndpointId, submittedByEndpointId)) ?? own
  }

  return (
    and(
      own,
      or(
        eq(jobsTable.submittedByEndpointId, submittedByEndpointId),
        and(isNull(jobsTable.submittedByEndpointId), eq(jobsTable.workspaceTag, workspaceTag)),
      ),
    ) ?? own
  )
}
