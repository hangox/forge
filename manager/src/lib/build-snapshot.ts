// manager/src/lib/build-snapshot.ts
//
// jobs 表整行 → BuildSnapshot JSON（`manager/schema/entities.ts` 的 `buildSnapshotBase`）。
// 从 routes/builds.ts 抽出来（原来只有 `GET /v1/builds/{id}` 一个调用点，注释曾写"等第二个
// 调用点出现再抽"——`GET /api/jobs/:id`、`GET /api/jobs/:id/events` 的 SSE snapshot 帧都是
// 第二/第三个调用点，现在抽出来）。

import { eq } from 'drizzle-orm'
import type { ArtifactResultItem } from '../../schema/entities.ts'
import type { Db } from '../db/client.ts'
import { jobs as jobsTable, runners as runnersTable } from '../db/schema.ts'
import { etaSecondsFromMedian, medianDurationForRunner, medianDurationForWaiting, runnerQueuePosition, workspaceQueuePosition } from './queue.ts'

export interface BuildSnapshotOptions {
  /**
   * jobSecret 只在"请求者就是这个 job 的归属 project"时才带（`/v1/builds/{id}` 的语义）。
   * `/api/*` 一侧永远不带——**已定**，manager 对产物零职责，页面不该持有能下载产物的凭据
   * （docs/manager/02-API设计.md 第三组「BuildSnapshot 经 /api 返回时不带 jobSecret」）。
   * 传 `false` 或不传都是"不带"，只有显式传 `true` 才会带上（默认选最安全的一侧）。
   */
  includeJobSecret?: boolean
  /** 完整有效配置可能含 env 值，只向项目授权客户端开放，不进管理页/列表默认投影。 */
  includeInvocation?: boolean
}

export function buildSnapshotJson(db: Db, row: typeof jobsTable.$inferSelect, options: BuildSnapshotOptions = {}) {
  const runner = row.runnerId ? db.select().from(runnersTable).where(eq(runnersTable.id, row.runnerId)).get() : null
  if (row.runnerId && !runner) {
    throw new Error(`buildSnapshotJson: runnerId=${row.runnerId} 但 runners 表里查不到这一行（外键应该已经防住这种情况）`)
  }

  // 两个位次的规则（docs/manager/02:171-172）：workspaceQueuePosition 仅 waiting 时非
  // null，runnerQueuePosition 仅 queued 时非 null——两者互斥，其余状态两个都是 null。
  // A2（2026-09-04）：位次/样本一律带 `row.projectId`（就是这一行 job 自己的列，权威且不需
  // 要信请求）——只按名字传，同名重建的新租户会在快照里看到上一个租户的位次与 ETA 样本。
  let wqp: number | null = null
  let rqp: number | null = null
  let etaSeconds: number | null = null
  if (row.status === 'waiting') {
    wqp = workspaceQueuePosition(db, row.projectId, row.project, row.createdAt)
    etaSeconds = etaSecondsFromMedian(medianDurationForWaiting(db, row.projectId, row.project), wqp)
  } else if (row.status === 'queued') {
    if (!row.runnerId || row.readyAt === null) {
      throw new Error(`buildSnapshotJson: job ${row.id} status=queued 但缺 runnerId/readyAt（不应该发生）`)
    }
    rqp = runnerQueuePosition(db, row.runnerId, row.readyAt)
    etaSeconds = etaSecondsFromMedian(medianDurationForRunner(db, row.runnerId, row.projectId, row.project), rqp)
  }

  const artifactsResult = (row.artifactsResult ?? []) as ArtifactResultItem[]
  const artifacts = artifactsResult.map((a) => {
    if (!runner) {
      throw new Error(`buildSnapshotJson: job ${row.id} 有产物但没有 runner（不应该发生——产物只可能由 runner 上报）`)
    }
    return {
      index: a.index,
      name: a.name,
      relativePath: a.relativePath,
      size: a.size,
      sha256: a.sha256,
      downloadUrl: `${runner.httpUrl}/v1/jobs/${row.id}/artifacts/${a.index}`,
    }
  })

  return {
    jobId: row.id,
    project: row.project,
    command: row.command,
    executionPlan: row.config.executionPlan,
    invocation: options.includeInvocation
      ? { command: row.command, artifacts: row.artifacts, imageTag: row.imageTag, config: row.config }
      : undefined,
    status: row.status,
    runner: runner ? { id: runner.id, name: runner.name, httpUrl: runner.httpUrl } : null,
    workspaceQueuePosition: wqp,
    runnerQueuePosition: rqp,
    etaSeconds,
    timeline: {
      createdAt: row.createdAt,
      promotedAt: row.promotedAt,
      readyAt: row.readyAt,
      assignedAt: row.assignedAt,
      startedAt: row.startedAt,
      finishedAt: row.finishedAt,
    },
    artifacts,
    ...(options.includeJobSecret ? { jobSecret: row.jobSecret } : {}),
    jobSecretExpiresAt: row.jobSecretExpiresAt,
    uncertainSince: row.uncertainSince,
    error: row.error,
    errorCode: row.errorCode,
    allocationStats: row.allocationStats,
    syncStats: row.syncStats,
    executionStats: row.executionStats,
    runnerPhase: row.phase,
    // 提交来源三件套（可信度各不相同，见 schema/entities.ts buildSnapshotBase 的注释）：
    // 前两个提交时写入、不被改写；clientEndpointId 会被任何一次 pull 覆盖，语义是
    // 「最近谁申请过凭据」而不是「谁提交的」。原样透传，判断留给消费方按注释里的语义做。
    submittedByHostname: row.submittedByHostname,
    workspaceTag: row.workspaceTag,
    clientEndpointId: row.clientEndpointId,
    // 2026-09-04：机器维度真正的"谁提交的"。跟 clientEndpointId 一起返回而不是替换它——
    // 后者仍有独立用途（管理页「机器」下拉按它筛"最近谁碰过这个 job"），两者语义不同，
    // 抹平成一个字段会让其中一个用途悄悄失真。
    submittedByEndpointId: row.submittedByEndpointId,
    // 客户端环境诊断六件套（迁移 0032，2026-09-16）。逐列手写透传——**这不是冗余**：
    // 本函数是逐字段投影，`buildSnapshotBase` 里声明了但这里没写 = zod 在出口静默 strip，
    // 消费方永远看不到（`entities.ts` 里 `canceledByKind` 那条注释记的就是这个坑的原型事故）。
    // 🔴 六个值**原样透传，不在 manager 侧做任何加工**：它们是"客户端自报的现场"，manager
    // 没有能力也没有必要去修正它（比如不要把 null 归一成 false、不要把 40 位 sha 截短——
    // 截短是展示层的事，截在这里就等于把完整值永久丢掉了，而排障时可能需要完整 sha 去对 commit）。
    clientVersion: row.clientVersion,
    clientPlatform: row.clientPlatform,
    clientOsVersion: row.clientOsVersion,
    clientGitCommit: row.clientGitCommit,
    clientGitDirty: row.clientGitDirty,
    clientInvokedVia: row.clientInvokedVia,
    // 传输通道（2026-09-16 补投影）：这一列一直在库里、`jobSummary` 也一直在返回，只有
    // 详情页这条链漏了。语义见 `entities.ts` 里 `transport` 那段——**是"声明的模式"，
    // 不是"实际走的通道"**，页面措辞不要写成"这次用的是 iroh"。
    transport: row.transport,
    // 取消发起方——只落库不返回的话，受害者仍然查不出是谁，这个功能就白做了。
    canceledByKind: row.canceledByKind,
    canceledBy: row.canceledBy,
  }
}
