// manager/src/routes/reports.ts —— 客户端日志上传（2026-08-27）
//   POST /v1/reports              上传一份 gzip 日志包
//   GET  /v1/reports/:reportId    取回一份（原样 gzip）
//   GET  /v1/jobs/:jobId/reports  某个 job 名下的报告清单
//
// 【先讲意图】今天（2026-08-27）真实发生过一次：一个 job 失败，**任何地方都查不到原因**——
// job 日志 0 字节、runner 日志无错误、`forge logs` 说"还没有输出"，最后是人 SSH 登了三台
// 机器逐台比对用户组才找出根因（runner 进程不在 docker 组）。使用者做不到这件事。
// 构建本身的失败有 `forge logs`；**客户端侧的失败（同步失败、拉产物失败、差量没生效）
// 在此之前日志根本不落盘、也不上传，哪儿都没有**。这三条 endpoint 就是把那一份收上来。
//
// 【为什么传 manager 而不是传 runner】用户拍板：故障本身可能就是 runner 不可达，那时候
// 传到 runner 等于传不上去；manager 是稳定存在的一端。
//
// 【鉴权与隔离】走 `projectAuth`（project token），跟 `/v1/builds` 同一套身份。
// **一个 project token 只能上传/读取它自己 project 的 report**——三条路径各自都要挡：
// 上传时 jobId 必须属于本 project；下载时行的 projectId 必须匹配；按 job 列清单时 job
// 必须属于本 project。不匹配一律回 404（JOB_NOT_FOUND / NOT_FOUND），不回 403：403 会
// 泄露"这个 id 确实存在"，而这里没有任何需要区分"不存在"和"不属于你"的理由。
//
// ⚠️ **不做脱敏**（用户明确要求，见 lib/report-store.ts 文件头）。

import { and, desc, eq } from 'drizzle-orm'
import { Hono } from 'hono'
import { jobReports, jobs as jobsTable } from '../db/schema.ts'
import type { AppDeps } from '../deps.ts'
import { ApiError } from '../lib/errors.ts'
import { newReportId } from '../lib/id.ts'
import {
  deleteReport,
  evictUntilFits,
  openReportStream,
  readNetworkDiagnosis,
  reportLimits,
  reportRelPath,
  reportsRoot,
  sweepExpiredReports,
  writeReportStream,
} from '../lib/report-store.ts'
import { now } from '../lib/time.ts'
import { projectAuth, type AuthVariables } from '../middleware/auth.ts'

/** 未配置 FORGE_REPORTS_DIR 时的统一拒绝——三条路径共用，措辞里直接写出该配什么，
 * 让收到这个错的人（可能是同事的 CLI）不需要翻文档就知道该找运维做什么。 */
function requireRoot(deps: AppDeps): string {
  const root = reportsRoot(deps.config)
  if (!root) {
    throw new ApiError(
      'REPORT_STORAGE_UNCONFIGURED',
      'manager 未配置 FORGE_REPORTS_DIR（客户端日志存储目录，必须指向服务器上的大盘），本次上传/读取无法进行',
    )
  }
  return root
}

/** 本 project 名下的 job；不存在或不属于本 project 一律 JOB_NOT_FOUND（见文件头）。 */
function requireOwnJob(deps: AppDeps, jobId: string, projectId: string) {
  const row = deps.db.select().from(jobsTable).where(eq(jobsTable.id, jobId)).get()
  if (!row || row.projectId !== projectId) throw new ApiError('JOB_NOT_FOUND', `job 不存在或不属于当前 project: ${jobId}`)
  return row
}

export function reportsRoute(deps: AppDeps) {
  const { db, config } = deps
  const app = new Hono<{ Variables: AuthVariables }>()

  // ─── POST /v1/reports ───
  // Content-Type: application/gzip，body 就是包体本身（不是 multipart：客户端是一个 Rust
  // CLI，multipart 只会给两边都增加一层没有收益的编解码）。元信息走 header，因为 body
  // 是流式落盘的，不能先解析出一段 JSON 前缀再决定往哪写。
  app.post('/', projectAuth(db), async (c) => {
    const root = requireRoot(deps)
    const { projectId } = c.get('project')
    const limits = reportLimits(config)
    const t = now()

    const jobIdHeader = c.req.header('x-forge-job-id')?.trim()
    // jobId 可选：`forge register` 失败这类"还没有 job"的场景恰恰最需要日志（见 db/schema.ts
    // jobReports 注释）。给了就必须是本 project 的真 job，不给就挂在 project 名下。
    const jobId = jobIdHeader && jobIdHeader.length > 0 ? jobIdHeader : null
    const job = jobId ? requireOwnJob(deps, jobId, projectId) : null

    const clientEndpointId = c.req.header('x-forge-client-endpoint-id')?.trim() || null
    // hostname 是"给人看"的展示字段（GET /v1/jobs/:id/reports 的响应里有它）。客户端可以
    // 用 `X-Forge-Client-Hostname` 直接给；没给就回落到该 job 提交时记下的 hostname——
    // 契约里没有强制这个 header，回落让"客户端还没实现它"时列表也不是一片空白。
    const hostname = c.req.header('x-forge-client-hostname')?.trim() || job?.submittedByHostname || null

    // 保留期清理挂在上传路径上（另有 index.ts 的定时器兜底）：这样"长期没人上传 → 过期
    // 文件堆着"和"频繁上传 → 每次都先腾地方"两种情形都不会漏。
    await sweepExpiredReports(db, root, t)

    const reportId = newReportId()
    const relPath = reportRelPath(reportId, t)
    const written = await writeReportStream(root, relPath, c.req.raw.body as ReadableStream<Uint8Array> | null, limits.maxBytes)

    if (written.kind === 'too_large') {
      throw new ApiError(
        'REPORT_TOO_LARGE',
        `日志包超过单份上限 ${limits.maxBytes} 字节，未保存——请在客户端截断后重传（重传同样大小不会成功）`,
      )
    }
    if (written.kind === 'empty') {
      throw new ApiError('INVALID_BODY', '日志包为空（0 字节）——没有内容可保存')
    }

    // 先落盘再核算总量（不是先估后写）：只有写完才知道真实大小，`Content-Length` 是客户端
    // 自报的，不能拿它做配额决策。装不下时先清最老的，清到只剩自己还装不下才 507。
    const fit = await evictUntilFits(db, root, { needBytes: written.sizeBytes, capBytes: limits.totalCapBytes, keepId: reportId })
    if (!fit.fits) {
      await deleteReport(db, root, { id: reportId, storagePath: relPath })
      throw new ApiError(
        'REPORT_STORAGE_FULL',
        `报告存储已满（上限 ${limits.totalCapBytes} 字节），清理最老的报告后仍放不下这一份 ${written.sizeBytes} 字节的包`,
      )
    }

    // 解出包内 `meta.json.network_diagnosis`（T5，2026-09-14）：客户端那台机器当时的
    // "本机 → manager/relay 连通性自诊断"结论。**必须在落盘之后**——上面是流式落盘，body
    // 没有第二遍可读；现在文件已在盘上，独立开一步打开它解压解析。
    //
    // 【为什么放在 507 判定之后】`evictUntilFits` 不通过时这一份会被删掉并抛错，
    // 那种情况下解出来的东西没有任何地方可落——放在这里意味着只为"真的会入库的那一份"付
    // 解压扫描的代价（最坏等于把日志解压一遍）。
    //
    // 【失败不影响上传】`readNetworkDiagnosis` 把自己的一切失败都吞成 `null`（见其文档注释），
    // 所以这里不需要 try/catch，也不会因为"包读不懂"而把一次成功的上传变成失败。
    const networkDiagnosis = await readNetworkDiagnosis(root, relPath)

    db.insert(jobReports)
      .values({
        id: reportId,
        projectId,
        jobId,
        clientEndpointId,
        hostname,
        sizeBytes: written.sizeBytes,
        storagePath: relPath,
        networkDiagnosis,
        createdAt: t,
        expiresAt: t + limits.retentionMs,
      })
      .run()

    console.log(
      JSON.stringify({
        event: 'report_uploaded',
        reportId,
        jobId,
        projectId,
        sizeBytes: written.sizeBytes,
        evictedForSpace: fit.evicted,
      }),
    )

    return c.json({ reportId, jobId, sizeBytes: written.sizeBytes, createdAt: t }, 201)
  })

  // ─── GET /v1/reports/:reportId ───
  app.get('/:reportId', projectAuth(db), async (c) => {
    const root = requireRoot(deps)
    const { projectId } = c.get('project')
    const reportId = c.req.param('reportId')

    const row = db
      .select()
      .from(jobReports)
      .where(and(eq(jobReports.id, reportId), eq(jobReports.projectId, projectId)))
      .get()
    if (!row) throw new ApiError('NOT_FOUND', `report 不存在或不属于当前 project: ${reportId}`)

    const opened = await openReportStream(root, row.storagePath)
    // 行还在但文件没了：不是"不存在"那么简单，属于存储漂移（有人手工删了文件 / 挂载点变了）。
    // 对调用方仍然是 404（确实取不到了），但消息里点明这一点，别让人以为是自己 id 写错了。
    if (!opened) throw new ApiError('NOT_FOUND', `report ${reportId} 的文件已不在存储目录中（可能被手工删除或存储目录变更）`)

    return new Response(opened.stream, {
      status: 200,
      headers: {
        'Content-Type': 'application/gzip',
        'Content-Length': String(opened.sizeBytes),
        'Content-Disposition': `attachment; filename="${reportId}.gz"`,
      },
    })
  })

  return app
}

/**
 * `GET /v1/jobs/:jobId/reports` —— 挂 `/v1/jobs` 前缀，跟 routes/jobs.ts（runnerAuth 的
 * job 上报端点）共用路径前缀但鉴权完全不同，所以独立成一个 router 分开挂载（同
 * runnersRoute + tunnelRoute 共用 `/v1/runners` 的既有做法，见 app.ts）。
 */
export function jobReportsRoute(deps: AppDeps) {
  const { db } = deps
  const app = new Hono<{ Variables: AuthVariables }>()

  app.get('/:jobId/reports', projectAuth(db), (c) => {
    const { projectId } = c.get('project')
    const jobId = c.req.param('jobId')
    requireOwnJob(deps, jobId, projectId)

    const rows = db
      .select()
      .from(jobReports)
      .where(and(eq(jobReports.jobId, jobId), eq(jobReports.projectId, projectId)))
      .orderBy(desc(jobReports.createdAt), desc(jobReports.id))
      .all()

    return c.json(
      rows.map((r) => ({ reportId: r.id, sizeBytes: r.sizeBytes, createdAt: r.createdAt, hostname: r.hostname })),
    )
  })

  return app
}
