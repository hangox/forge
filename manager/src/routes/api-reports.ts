// manager/src/routes/api-reports.ts —— 管理页的客户端日志（2026-08-27）
//   GET    /api/reports?jobId=&projectId=   列表
//   GET    /api/reports/:id                 下载（原样 gzip）
//   DELETE /api/reports/:id                 删除（sessionAuth + requireAdmin）
//   DELETE /api/reports                     一键清空全部（旧路由，opt-in 开关，2026-08-29）
//   POST   /api/reports/clear-preview       清空预览（冻结快照，2026-08-30 docs/design/19）
//   POST   /api/reports/clear-confirm       清空确认（按快照逐条删 + 写 run 审计）
//   GET    /api/reports/cleanup-runs        最近清理记录（readonly 可读）
//   GET    /api/reports/cleanup-runs/:id    单次清理审计明细
//
// 跟 /v1/reports 的区别跟 /api/jobs vs /v1/builds 完全一致：这里是 admin 视角，**不做
// project 归属过滤**——任何已登录的管理会话能看到任何 project 的报告（readonly 会话仍然
// 只能看，删除被 requireAdmin() 挡在门外）。真正的隔离边界在 /v1 那一侧（project token）。
//
// 列表额外回一个 `storage` 摘要（已用/上限/单份上限/保留天数）：磁盘写满这类事故的特征是
// "只有到写满那一刻才有人知道"，把用量放在这个页面上，是让它在日常点开时就能被看见。

import { desc, eq } from 'drizzle-orm'
import { zValidator } from '@hono/zod-validator'
import { Hono } from 'hono'
import { z } from 'zod'
import { jobReports } from '../db/schema.ts'
import type { AppDeps } from '../deps.ts'
import { ApiError, invalidBody } from '../lib/errors.ts'
import { confirmCleanup, createCleanupPreview, getCleanupRun, listCleanupRuns } from '../lib/report-cleanup.ts'
import {
  assertClearableRoot,
  clearAllReports,
  deleteReport,
  openReportStream,
  reportFilter,
  reportLimits,
  reportsRoot,
  usedReportBytes,
} from '../lib/report-store.ts'
import { now } from '../lib/time.ts'
import { requireAdmin, sessionAuth, type SessionVariables } from '../middleware/session-auth.ts'

const clearConfirmBody = z.object({
  previewId: z.string().min(1),
  confirmationPhrase: z.string().min(1),
})

export function apiReportsRoute(deps: AppDeps) {
  const { db, config } = deps
  const app = new Hono<{ Variables: SessionVariables }>()

  app.get('/', sessionAuth(db, config), (c) => {
    const jobId = c.req.query('jobId')
    const projectId = c.req.query('projectId')
    const limits = reportLimits(config)

    const rows = db
      .select()
      .from(jobReports)
      .where(reportFilter({ projectId, jobId }))
      .orderBy(desc(jobReports.createdAt), desc(jobReports.id))
      .all()

    return c.json({
      items: rows.map((r) => ({
        reportId: r.id,
        jobId: r.jobId,
        projectId: r.projectId,
        clientEndpointId: r.clientEndpointId,
        hostname: r.hostname,
        sizeBytes: r.sizeBytes,
        // 包内 meta.json 的连通性自诊断结论（T5，2026-09-14）。**NULL 有确切含义**：包里
        // 没有这个字段（更早版本的 CLI 打的报告）——页面必须把"旧版本没这项记录"与"有记录"
        // 分开说，不能都显示成"暂无诊断"。空串不会出现在这里：写入侧已把空串规范化成 NULL
        //（见 lib/report-store.ts 的 parseNetworkDiagnosis）。
        networkDiagnosis: r.networkDiagnosis,
        createdAt: r.createdAt,
        expiresAt: r.expiresAt,
      })),
      storage: {
        // `configured=false` 时列表必然是空的（根本收不到上传）——把这个事实直接告诉页面，
        // 否则"一条都没有"会被读成"大家都没传"，而真实原因是这台 manager 压根没开这个功能。
        configured: reportsRoot(config) !== null,
        // 清空开关是否打开——前端据此显示/隐藏「清空全部」按钮，与路由注册的口径同源
        //（config.reportsAllowClear），两端口径不一致时按钮会 404，那正是要避免的形态。
        clearable: config.reportsAllowClear === true,
        usedBytes: usedReportBytes(db),
        capBytes: limits.totalCapBytes,
        maxBytes: limits.maxBytes,
        retentionMs: limits.retentionMs,
      },
    })
  })

  // ─── Reports 同步清理（docs/design/19 §五，2026-08-30）───
  // 两个写端点都在 admin 门槛之内；两个审计查询端点 readonly 也能读（§8.1）。
  // 注意：`/clear-preview` `/cleanup-runs` 必须注册在 `/:id` 之前，否则 `GET /cleanup-runs`
  // 会被 `/:id` 吞成 reportId='cleanup-runs' 的 404。

  app.post('/clear-preview', sessionAuth(db, config), requireAdmin(), (c) => {
    if (!reportsRoot(config)) {
      throw new ApiError('REPORT_STORAGE_UNCONFIGURED', 'manager 未配置 FORGE_REPORTS_DIR，没有可清空的报告存储')
    }
    return c.json(createCleanupPreview(db, now()))
  })

  app.post(
    '/clear-confirm',
    sessionAuth(db, config),
    requireAdmin(),
    zValidator('json', clearConfirmBody, invalidBody),
    async (c) => {
      const root = reportsRoot(config)
      if (!root) {
        throw new ApiError('REPORT_STORAGE_UNCONFIGURED', 'manager 未配置 FORGE_REPORTS_DIR，没有可清空的报告存储')
      }
      const { previewId, confirmationPhrase } = c.req.valid('json')
      // §5.2：page token 用名字；bootstrap 登录没有名字，明确记 'bootstrap'（§13.1）。
      const requestedBy = c.get('session').name ?? 'bootstrap'
      const result = await confirmCleanup(db, root, { previewId, confirmationPhrase, requestedBy }, now())
      console.log(
        JSON.stringify({
          event: 'reports_cleared',
          runId: result.runId,
          result: result.result,
          targetCount: result.targetCount,
          succeeded: result.succeededCount,
          alreadyAbsent: result.alreadyAbsentCount,
          failed: result.failedCount,
          freedBytes: result.freedBytes,
          by: requestedBy,
        }),
      )
      return c.json(result)
    },
  )

  app.get('/cleanup-runs', sessionAuth(db, config), (c) => {
    const limit = Number(c.req.query('limit') ?? '20')
    return c.json({ items: listCleanupRuns(db, Number.isFinite(limit) && limit > 0 && limit <= 100 ? limit : 20) })
  })

  app.get('/cleanup-runs/:id', sessionAuth(db, config), (c) => {
    const run = getCleanupRun(db, c.req.param('id'))
    if (!run) throw new ApiError('NOT_FOUND', `清理记录不存在: ${c.req.param('id')}`)
    return c.json(run)
  })

  app.get('/:id', sessionAuth(db, config), async (c) => {
    const root = reportsRoot(config)
    if (!root) throw new ApiError('REPORT_STORAGE_UNCONFIGURED', 'manager 未配置 FORGE_REPORTS_DIR，没有可下载的报告存储')
    const id = c.req.param('id')

    const row = db.select().from(jobReports).where(eq(jobReports.id, id)).get()
    if (!row) throw new ApiError('NOT_FOUND', `report 不存在: ${id}`)

    const opened = await openReportStream(root, row.storagePath)
    if (!opened) throw new ApiError('NOT_FOUND', `report ${id} 的文件已不在存储目录中（可能被手工删除或存储目录变更）`)

    return new Response(opened.stream, {
      status: 200,
      headers: {
        'Content-Type': 'application/gzip',
        'Content-Length': String(opened.sizeBytes),
        'Content-Disposition': `attachment; filename="${id}.gz"`,
      },
    })
  })

  // 一键清空（2026-08-29）：**真删，不是软删**——报告是诊断日志包，没有身份/权限含义，
  // 不像 relay/机器注册表那样需要审计留痕或后悔药（删错了重新 POST 加回）；留着只是占
  // 磁盘。路径故意不带尾段（DELETE /api/reports vs /api/reports/:id）：一个是"全部"，一个是
  // 单条，语义不同不复用。
  //
  // 🔴 opt-in 开关（复核采纳的主防线）：不设 FORGE_REPORTS_ALLOW_CLEAR=true 时这条路由
  // **根本不注册**（404，不是 403）——"这个目录可以被整目录清空"是运维必须显式接受的
  // 语义；默认部署里这个破坏性端点不存在，误配 reportsDir 也不会经由它扩大成灾难。
  // 第二道兜底（明显误配的 root 直接拒绝）在 clearAllReports 内部。前端按钮同样按
  // 开关显隐（storage.clearable），两端口径一致。
  // 不开开关 = 不注册 = 任何调用方（含 WebUI）得到 404。刻意不用 403：403 会让人以为
  // "我没权限，找有权限的人来点就好了"，而事实是"这台部署没开这个功能"——两者的下一步
  // 动作不同（§㉞：错误提示必须指向正确的下一步）。
  //
  // 2026-08-30 阶段 1（步骤 4）：递归扫删已拆掉，clearAllReports 变成目标驱动（只删 DB 行
  // 指向的文件，孤儿/未知条目不再被顺带扫掉）；这条旧路由在阶段 1 步骤 8 移除，新交互走
  // 上面的 clear-preview / clear-confirm。
  if (config.reportsAllowClear === true) {
    app.delete('/', sessionAuth(db, config), requireAdmin(), async (c) => {
      const root = reportsRoot(config)
      if (!root) throw new ApiError('REPORT_STORAGE_UNCONFIGURED', 'manager 未配置 FORGE_REPORTS_DIR，没有可清空的报告存储')
      // 前置拒绝清单（/、$HOME、顶级目录）：在 store 的兜底防线之外先挡一道，并把原因
      // 翻译进 ApiError——handleError 对非 ApiError 的 500 会吞掉原始消息（"internal
      // error"），调用方就看不到"为什么拒绝"了。
      try {
        await assertClearableRoot(root)
      } catch (err) {
        throw new ApiError('REPORT_STORAGE_UNCONFIGURED', err instanceof Error ? err.message : String(err))
      }

      const result = await clearAllReports(db, root)
      const operator = c.get('session').name ?? 'bootstrap'
      console.log(JSON.stringify({ event: 'reports_cleared', ...result, by: operator }))
      return c.json(result)
    })
  }

  app.delete('/:id', sessionAuth(db, config), requireAdmin(), async (c) => {
    const root = reportsRoot(config)
    if (!root) throw new ApiError('REPORT_STORAGE_UNCONFIGURED', 'manager 未配置 FORGE_REPORTS_DIR，没有可删除的报告存储')
    const id = c.req.param('id')

    const row = db.select().from(jobReports).where(eq(jobReports.id, id)).get()
    if (!row) throw new ApiError('NOT_FOUND', `report 不存在: ${id}`)

    const outcome = await deleteReport(db, root, { id: row.id, storagePath: row.storagePath })
    // 非 ENOENT 失败：DB 行已由 deleteReport 保留（可重试），这里把失败显式抛给调用方——
    // 不能回 200 装成功，否则调用方（页面行内删除按钮）会以为删掉了而实际还在（§㉞）。
    if (outcome.kind === 'failed') {
      throw new ApiError('REPORT_DELETE_FAILED', `删除报告文件失败（DB 行已保留可重试）: ${outcome.error}`)
    }
    console.log(
      JSON.stringify({
        event: 'report_deleted',
        reportId: id,
        jobId: row.jobId,
        result: outcome.kind,
        freedBytes: outcome.kind === 'deleted' ? outcome.freedBytes : 0,
        by: 'admin',
      }),
    )
    return c.json({ result: outcome.kind })
  })

  return app
}
