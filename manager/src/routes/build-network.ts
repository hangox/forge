// manager/src/routes/build-network.ts
//
// D 档 T09：job capability 签发（13-02 §6.4）。挂在 `/v1/builds`。job 归属 project、状态允许
// 的 operation 集合、runner Endpoint 新鲜度三重检查，都挡在签发之前。

import { and, eq } from 'drizzle-orm'
import { zValidator } from '@hono/zod-validator'
import { Hono } from 'hono'
import { issueJobCapability } from '../../schema/network.ts'
import { jobs } from '../db/schema.ts'
import type { AppDeps } from '../deps.ts'
import { ApiError, invalidBody } from '../lib/errors.ts'
import { requireFreshRunnerEndpoint } from '../lib/network-endpoints.ts'
import { JOB_STATE_OPERATIONS, authorizeRequestedOperations } from '../lib/network-policy.ts'
import { now } from '../lib/time.ts'
import { projectAuth, type AuthVariables } from '../middleware/auth.ts'

const DEFAULT_LIMITS = { maxConcurrentStreams: 64, maxBulkStreams: 8, maxRequestBytes: 1_048_576 }

export function buildNetworkRoute(deps: AppDeps) {
  const { db, config } = deps
  const app = new Hono<{ Variables: AuthVariables }>()

  // POST /v1/builds/:id/data-capabilities：job capability（scope=job）。
  app.post(
    '/:id/data-capabilities',
    projectAuth(db),
    zValidator('json', issueJobCapability.req, invalidBody),
    (c) => {
      if (!deps.capabilitySigner) throw new ApiError('CAPABILITY_KEY_UNAVAILABLE', 'capability 未配置')
      const { projectId } = c.get('project')
      const jobId = c.req.param('id')
      const body = c.req.valid('json')

      // 1. 查 job 且归属 project，不符统一 404（不泄露 job 存在性）。
      const job = db
        .select()
        .from(jobs)
        .where(and(eq(jobs.id, jobId), eq(jobs.projectId, projectId)))
        .get()
      if (!job) throw new ApiError('JOB_NOT_FOUND', 'job 不存在或不属于该 device')

      // 2. runnerId 非空（waiting 尚未分配 runner，不发 capability）。
      if (!job.runnerId) throw new ApiError('WRONG_STATE', 'job 尚未分配 runner')

      // 3. clientEndpointId：M1（docs/design/16 §三）信任自报——不再查 networkEndpoints 表
      // 的机器登记行（登记层已下线）。zod 格式校验仍在（issueJobCapability.req 的 64-hex
      // pattern），写回 job 也保留（展示溯源，风险 R-1：clientEndpointId 只是展示列，不再
      // 承载鉴权含义，所以自报的信任边界已从安全决策降级为纯观测）。
      const clientEndpointId = body.clientEndpointId
      if (!clientEndpointId) throw new ApiError('ENDPOINT_NOT_BOUND', 'device Endpoint 未绑定')
      // 机器列保留稳定观测身份；下方签名仍绑定实际传输端点，不能用机器列代替。
      db.update(jobs).set({ clientEndpointId: body.machineEndpointId ?? clientEndpointId }).where(eq(jobs.id, jobId)).run()

      // 4. requested ops 是当前 job 状态允许集合的子集。
      const allowed = JOB_STATE_OPERATIONS[job.status]
      authorizeRequestedOperations(body.operations, allowed)

      const t = now()
      const runnerEndpoint = requireFreshRunnerEndpoint(
        db,
        job.runnerId,
        t,
        (config.endpointAddressTtlSeconds ?? 120) * 1000,
      )

      // 5. 终态 artifact capability 的 expiresAt 不晚于 jobSecretExpiresAt（复用 retention 边界）。
      let ttlSeconds = config.capabilityTtlSeconds ?? 600
      if (job.jobSecretExpiresAt !== null && job.jobSecretExpiresAt !== undefined) {
        const untilSecretExpiry = (job.jobSecretExpiresAt - t) / 1000
        if (untilSecretExpiry < ttlSeconds) ttlSeconds = Math.max(0, untilSecretExpiry)
      }

      const issued = deps.capabilitySigner.issue(
        {
          scope: 'job',
          projectId,
          workspaceTag: null,
          clientEndpointId,
          runnerId: job.runnerId,
          runnerEndpointId: runnerEndpoint.endpointId,
          project: job.project,
          jobId,
          operations: body.operations,
          limits: DEFAULT_LIMITS,
        },
        ttlSeconds,
        t,
      )

      console.log(
        JSON.stringify({
          event: 'job_capability_issued',
          projectId,
          workspaceTag: null,
          jobId,
          runnerId: job.runnerId,
          capabilityId: issued.payload.capabilityId,
          operations: body.operations,
          expiresAt: issued.payload.expiresAt,
        }),
      )

      return c.json({
        capability: issued.token,
        runnerId: job.runnerId,
        runnerEndpoint,
        expiresAt: issued.payload.expiresAt,
      })
    },
  )

  return app
}
