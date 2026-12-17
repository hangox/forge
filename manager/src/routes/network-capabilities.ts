// manager/src/routes/network-capabilities.ts
//
// D 档 T09：workspace capability 签发（13-02 §6.4）。挂在 `/v1/network`。该路径**不调用
// Submit reducer**——不创建 job、不占 slot，只是给 client 一个「预同步」用的短期 capability。

import { and, desc, eq } from 'drizzle-orm'
import { zValidator } from '@hono/zod-validator'
import { Hono } from 'hono'
import { issueWorkspaceCapability } from '../../schema/network.ts'
import { jobs, workspaces } from '../db/schema.ts'
import type { AppDeps } from '../deps.ts'
import { ApiError, invalidBody } from '../lib/errors.ts'
import {
  isRunnerOnlineCompatible,
  pickAnyOnlineCompatibleRunnerId,
  requireFreshRunnerEndpoint,
} from '../lib/network-endpoints.ts'
import { WORKSPACE_OPERATIONS, authorizeRequestedOperations } from '../lib/network-policy.ts'
import { now } from '../lib/time.ts'
import { projectAuth, type AuthVariables } from '../middleware/auth.ts'

// limits 固定默认值（T09 阶段还没有 limits 配置项，先用与 fixture 一致的默认值）。
const DEFAULT_LIMITS = { maxConcurrentStreams: 64, maxBulkStreams: 8, maxRequestBytes: 1_048_576 }

export function networkCapabilitiesRoute(deps: AppDeps) {
  const { db, config } = deps
  const app = new Hono<{ Variables: AuthVariables }>()

  // POST /v1/network/workspace-capabilities：预同步 capability（scope=workspace, jobId=null）。
  app.post(
    '/workspace-capabilities',
    projectAuth(db),
    zValidator('json', issueWorkspaceCapability.req, invalidBody),
    (c) => {
      if (!deps.capabilitySigner) throw new ApiError('CAPABILITY_KEY_UNAVAILABLE', 'capability 未配置')
      const { projectId } = c.get('project')
      const body = c.req.valid('json')

      // operations 只能为 workspace 集合（越界整次 403）。
      authorizeRequestedOperations(body.operations, WORKSPACE_OPERATIONS)

      // clientEndpointId：M1（docs/design/16 §三）信任自报——不再查 networkEndpoints 表的
      // 机器登记行（登记层已下线）。zod 格式校验仍在（issueWorkspaceCapability.req 的 64-hex
      // pattern）。风险 R-1 同 build-network.ts 的注释——自报的信任边界降级为纯观测。
      const clientEndpointId = body.clientEndpointId
      if (!clientEndpointId) throw new ApiError('ENDPOINT_NOT_BOUND', 'device Endpoint 未绑定')

      // 选 runner。带 jobId 时用「调度器在 submit 时选定的那台」（jobs.runnerId），不自己重选——
      // 否则 workspace capability 的启发式重选可能与 job 的 runner 分叉（sync/reserve 落 A、job 记
      // B → WRONG_RUNNER，runner-pool-1 首次构建实锤）。不带 jobId 才走启发式（daemon 将来上 Iroh 前
      // 的兜底，生产 client run.rs 总是带 jobId）。
      const t = now()
      let runnerId: string | null = null
      if (body.jobId !== undefined) {
        // 照 build-network.ts 的「查 job + 校验归属 + runnerId 非空」形状写（不泄露 job 存在性）。
        const job = db
          .select()
          .from(jobs)
          .where(and(eq(jobs.id, body.jobId), eq(jobs.projectId, projectId)))
          .get()
        if (!job) throw new ApiError('JOB_NOT_FOUND', 'job 不存在或不属于该 device')
        if (!job.runnerId) throw new ApiError('WRONG_STATE', 'job 尚未分配 runner')
        // workspace 预同步只在 leased/syncing 有语义；其它状态不该带 jobId 来签 workspace capability。
        if (job.status !== 'leased' && job.status !== 'syncing') {
          throw new ApiError('WRONG_STATE', `job 状态 ${job.status} 不允许 workspace 预同步`)
        }
        runnerId = job.runnerId
        // 持久机器身份仅供展示溯源；下方 capability 仍绑定 clientEndpointId 实际传输公钥。
        db.update(jobs).set({ clientEndpointId: body.machineEndpointId ?? clientEndpointId }).where(eq(jobs.id, job.id)).run()
      } else {
        console.warn(
          '[manager] workspace capability 未带 jobId（走启发式选 runner）——生产 client 应总是带 jobId',
        )
        // 选 preferred runner：优先 workspaces 最近 runner（lastBuildAt 最新，按 (projectId, project)
        // 查、用上对应的 workspace 复合索引）；全新 project/workspace（无任何 workspace 记录）或该
        // runner 已 disabled/离线，则退化成「任一台 online + compatible」的 runner。
        const ws = db
          .select()
          .from(workspaces)
          .where(and(eq(workspaces.projectId, projectId), eq(workspaces.project, body.project)))
          .orderBy(desc(workspaces.lastBuildAt))
          .get()
        runnerId =
          ws && isRunnerOnlineCompatible(db, ws.runnerId, t) ? ws.runnerId : pickAnyOnlineCompatibleRunnerId(db, t)
      }
      if (!runnerId) throw new ApiError('NO_RUNNER', '没有可用 runner')

      // requireFreshRunnerEndpoint 做新鲜度 + capability 检查（stale/optional incompatible 拒绝）。
      const runnerEndpoint = requireFreshRunnerEndpoint(
        db,
        runnerId,
        t,
        (config.endpointAddressTtlSeconds ?? 120) * 1000,
      )

      const issued = deps.capabilitySigner.issue(
        {
          scope: 'workspace',
          projectId,
          workspaceTag: body.workspaceTag ?? null,
          clientEndpointId,
          runnerId,
          runnerEndpointId: runnerEndpoint.endpointId,
          project: body.project,
          jobId: null,
          operations: body.operations,
          limits: DEFAULT_LIMITS,
        },
        config.workspaceCapabilityTtlSeconds ?? 300,
        t,
      )

      // 结构化审计日志（不含 token 全文）。
      console.log(
        JSON.stringify({
          event: 'workspace_capability_issued',
          projectId,
          workspaceTag: body.workspaceTag ?? null,
          runnerId,
          capabilityId: issued.payload.capabilityId,
          operations: body.operations,
          expiresAt: issued.payload.expiresAt,
        }),
      )

      return c.json({
        capability: issued.token,
        runnerId,
        runnerEndpoint,
        expiresAt: issued.payload.expiresAt,
      })
    },
  )

  return app
}
