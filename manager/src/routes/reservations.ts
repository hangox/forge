// manager/src/routes/reservations.ts —— POST /v1/reservations/verify
//
// 【范围说明：这个 endpoint 不在 team-lead 给的 8 个主链路 endpoint 清单里，是 T9 实现时
// 发现的一个硬前置依赖，已经 SendMessage 汇报、等待确认，这里先按"属于主链路"实现——
// 详细论证见完成报告，这里只留一句指路】：POST /v1/builds/:id/ready 在清单内，但
// handleReady（core/model/reducer.ts）强制要求 job.reservationId/reservedVersion 与请求
// 一致，这两个字段只能由 RegisterReservation 事件写入，而触发它的唯一入口就是这个
// endpoint（runner 发起，闭环校验 client 自报的身份）。不实现这个 endpoint，ready 永远
// RESERVATION_MISMATCH，curl 主链路走不完整。

import { eq } from 'drizzle-orm'
import { zValidator } from '@hono/zod-validator'
import { Hono } from 'hono'
import { z } from 'zod'
import { verifyReservation } from '../../schema/api.ts'
import { loadModelSlice, persistTransition } from '../db/model-bridge.ts'
import { jobs as jobsTable } from '../db/schema.ts'
import type { AppDeps } from '../deps.ts'
import { runnerAuth, type AuthVariables } from '../middleware/auth.ts'
import { ApiError, invalidBody } from '../lib/errors.ts'
import { throwJobRejection } from '../lib/job-rejection.ts'
import { now } from '../lib/time.ts'

export function reservationsRoute(deps: AppDeps) {
  const { db } = deps
  const app = new Hono<{ Variables: AuthVariables }>()

  app.post('/verify', runnerAuth(db), zValidator('json', verifyReservation.req, invalidBody), (c) => {
    const { runnerId: authedRunnerId } = c.get('runner')
    const body = c.req.valid('json')
    const t = now()

    // jobSecret / runner 归属校验先于状态机（manager/02：401 BAD_JOB_SECRET、409 WRONG_RUNNER）。
    // 直接读 jobs 表原始行——jobSecret 是内容列，不在 Model 里。
    const jobRow = db.select().from(jobsTable).where(eq(jobsTable.id, body.jobId)).get()
    if (!jobRow) throw new ApiError('JOB_NOT_FOUND')
    if (jobRow.jobSecret !== body.jobSecret) throw new ApiError('BAD_JOB_SECRET')
    // body.runnerId 与 token 认证出的 runnerId 必须一致，且必须是 job 当前分配到的 runner——
    // 三者对不上统一按 WRONG_RUNNER 处理（doc 没有为"token 与 body 不一致"单开一个 code）。
    if (body.runnerId !== authedRunnerId || jobRow.runnerId !== body.runnerId) {
      throw new ApiError('WRONG_RUNNER')
    }

    // 【Selector 选择：byJobId，用于 RegisterReservation】model-bridge.ts 把 RegisterReservation
    // 归在 byJobId 组：只锚定单个 job，不触发 onJobTerminal（这一步只是登记 reservation，
    // 不会让任何 job 进终态），所以不需要 waiting 同伴之外更大的加载范围。
    const before = loadModelSlice(db, { kind: 'byJobId', jobId: body.jobId }, t, deps.telemetrySampleStore)
    const result = deps.reduce(before, {
      type: 'RegisterReservation',
      jobId: body.jobId,
      runnerId: body.runnerId,
      reservationId: body.reservationId,
      manifestVersion: body.manifestVersion,
    })
    persistTransition(db, before, result)
    if (!result.accepted) throwJobRejection(result, body.jobId)

    return c.json({ ok: true as const, projectId: jobRow.projectId, project: jobRow.project } satisfies z.infer<typeof verifyReservation.res>)
  })

  return app
}
