// manager/src/routes/jobs.ts —— POST /v1/jobs/:id/status、POST /v1/jobs/:id/result

import { eq } from 'drizzle-orm'
import { zValidator } from '@hono/zod-validator'
import { Hono } from 'hono'
import { z } from 'zod'
import { postJobResult, postJobStatus } from '../../schema/api.ts'
import { loadModelSlice, persistTransition } from '../db/model-bridge.ts'
import { jobs as jobsTable } from '../db/schema.ts'
import type { AppDeps } from '../deps.ts'
import { runnerAuth, type AuthVariables } from '../middleware/auth.ts'
import { ARTIFACT_RETENTION_MS } from '../lib/constants.ts'
import { ApiError, invalidBody } from '../lib/errors.ts'
import { throwJobRejection } from '../lib/job-rejection.ts'
import { normalizeRunnerPhase } from '../lib/runner-phase.ts'
import { now } from '../lib/time.ts'

export function jobsRoute(deps: AppDeps) {
  const { db } = deps
  const app = new Hono<{ Variables: AuthVariables }>()

  app.post('/:id/status', runnerAuth(db), zValidator('json', postJobStatus.req, invalidBody), (c) => {
    const { runnerId } = c.get('runner')
    const jobId = c.req.param('id')
    const body = c.req.valid('json')
    const t = now()

    if (body.status === 'assigned') {
      // 【为什么这个分支不走 reduce()】core/model/types.ts 的 Event 联合类型里 RunnerStatus
      // 只建模了 status:'running' 一种取值——status=assigned 是"镜像准备中"的纯展示态 ping
      // （manager/02：页面据此显示「准备镜像」），job 早在 Assign 事件时就已经是 assigned，
      // 这次上报不产生任何状态迁移。这里只做 fencing 校验（executionId/runnerId/当前状态
      // 是否仍然匹配），不调用 reduce()/persistTransition。
      const jobRow = db.select().from(jobsTable).where(eq(jobsTable.id, jobId)).get()
      const stale =
        !jobRow || jobRow.runnerId !== runnerId || jobRow.executionId !== body.executionId || jobRow.status !== 'assigned'
      if (stale) return c.json({ stale: true })
      // T7：runnerPhase 是展示列（状态机不读它），不进 Model——跟 heartbeat 里的 diskFreePct
      // 同一个道理，直接原地更新。superRefine 已保证 assigned 必带 phase。未知值（滚动升级
      // 混部期新 runner 上报新值，或 typo）由 normalizeRunnerPhase 记 info 日志后归一化为 null。
      db.update(jobsTable)
        .set({ phase: normalizeRunnerPhase(body.phase!, 'POST /status status=assigned') })
        .where(eq(jobsTable.id, jobId))
        .run()
      deps.jobEventBus.emit(jobId)
      return c.json({})
    }

    // status === 'running'
    // 【Selector 选择：byJobId，用于 RunnerStatus】model-bridge.ts 把 RunnerStatus 归在
    // byJobId 组：只锚定单个 job。
    const before = loadModelSlice(db, { kind: 'byJobId', jobId }, t, deps.telemetrySampleStore)
    const job = before.jobs.get(jobId)
    // 不是这个 runner 名下的 job：按不存在处理，不泄露归属信息（同 routes/builds.ts 的取舍）。
    if (!job || job.runnerId !== runnerId) throw new ApiError('JOB_NOT_FOUND')

    const result = deps.reduce(before, { type: 'RunnerStatus', jobId, executionId: body.executionId, status: 'running' })
    const normalizedPhase = normalizeRunnerPhase(body.phase, 'POST /status status=running')
    // T7：将展示列 phase 合并进同一 BEGIN IMMEDIATE 事务（postWrite），避免同请求两次写事务。
    persistTransition(db, before, result, {
      postWrite:
        result.accepted
          ? (tx) => tx.update(jobsTable).set({ phase: normalizedPhase }).where(eq(jobsTable.id, jobId)).run()
          : undefined,
    })

    if (result.kind === 'stale') return c.json({ stale: true })
    if (!result.accepted) throwJobRejection(result, jobId)
    // 保活 ping（idempotent 分支）时 changedJobs 为空，手动通知一次以同步 phase 变更（如 running→collecting）。
    if (result.kind === 'idempotent') deps.jobEventBus.emit(jobId)
    return c.json({})
  })

  app.post('/:id/result', runnerAuth(db), zValidator('json', postJobResult.req, invalidBody), (c) => {
    const { runnerId } = c.get('runner')
    const jobId = c.req.param('id')
    const body = c.req.valid('json')
    const t = now()

    // 【Selector 选择：byJobId，用于 RunnerResult】同上；RunnerResult 触发的 onJobTerminal
    // 提升逻辑需要的"所属 (projectId,project) 的 waiting 同伴"也在 byJobId 的加载范围内
    // （见 db/model-bridge.ts 的 loadJobAndItsWaitingPeers）。
    const before = loadModelSlice(db, { kind: 'byJobId', jobId }, t, deps.telemetrySampleStore)
    const job = before.jobs.get(jobId)
    if (!job || job.runnerId !== runnerId) throw new ApiError('JOB_NOT_FOUND')

    const result = deps.reduce(before, {
      type: 'RunnerResult',
      jobId,
      executionId: body.executionId,
      result: {
        status: body.status,
        artifacts: body.artifacts,
        error: body.error,
        errorCode: body.errorCode ?? null,
        executionStats: body.executionStats,
      },
    })

    // job_secret 的有效期：manager/01「job_secret 的有效期」——终态后设 finishedAt+保留期，
    // 这一列是内容列（不在 Model 里，见 db/model-bridge.ts 文件头）。
    //
    // 【reviewer 的失败路径审计发现，已修】这条更新原来在 persistTransition 之后单独跑一条
    // 事务外的 UPDATE、没有任何失败处理——瞬时失败能靠 runner 重试自愈（幂等分支），但持续
    // 失败会让 job 停在"已终态但 jobSecretExpiresAt 仍是 null"这个本不该出现的组合。改成通过
    // persistTransition 的 postWrite 参数塞进同一个事务，跟 job 行的状态更新原子生效——只在
    // `result.accepted` 时才可能有 finishedAt，用它而不是落库后再查一次 result.model。
    const updated = result.accepted ? result.model.jobs.get(jobId) : undefined
    persistTransition(db, before, result, {
      postWrite:
        updated?.finishedAt != null
          ? (tx) =>
              tx
                .update(jobsTable)
                .set({ jobSecretExpiresAt: updated.finishedAt! + ARTIFACT_RETENTION_MS })
                .where(eq(jobsTable.id, jobId))
                .run()
          : undefined,
    })

    if (result.kind === 'stale') {
      // 迟到结果：manager/02「迟到 result 的处理规则」——accepted:false + 当前真正的终态。
      const finalStatus = result.model.jobs.get(jobId)?.status
      return c.json({ accepted: false, stale: true, finalStatus } satisfies z.infer<typeof postJobResult.res>)
    }
    if (!result.accepted) throwJobRejection(result, jobId) // 主要是 ALREADY_TERMINAL（内容不同的重复上报）

    // 告警钩子（docs/design/46）：仅在本次状态迁移真实落库（accepted）时触发评估，幂等重放不重复触发。
    if (result.kind === 'accepted' && updated) {
      deps.alertWatcher.onJobTerminal({ job: updated, runnerId, timestamp: t })
    }

    return c.json({ accepted: true } satisfies z.infer<typeof postJobResult.res>)
  })

  return app
}
