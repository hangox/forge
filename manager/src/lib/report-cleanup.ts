// manager/src/lib/report-cleanup.ts —— Reports 同步清理（docs/design/19 §五/§六，阶段 1）
//
// 【先讲意图】"清空全部报告"从"读库 + readdir 递归扫删"改成**目标驱动的两阶段**：
//   ① preview 冻结一份快照（preview 行 + N 条 target 行，每条定死 report_id / storage_path
//      / expected_bytes）；
//   ② confirm 只对这份冻结快照里的 target 逐条删，把真实结果写回 target + run（审计）。
// 核心不变式 C1（确认集合 = 执行集合）：confirm 不回读 job_reports 全集，所以"确认之后新
// 上传的报告"天然不在本次清理范围。C5（结果数字来自原始事实）：freedBytes 来自 lstat 的
// 实际文件大小，不是 DB 账面 sizeBytes（§6.1）。
//
// Reports 没有远端执行方/离线/reservation 阻塞，所以这里是**同步**模型（preview → confirm
// → succeeded/partial_failed），不建 queued/running/canceled 状态机（§5.1）。
//
// 归属与越界：每条 target 删除走 `report-store.deleteReport`（reportAbsPath 越界守卫 +
// 非 ENOENT 失败保留 DB 行可重试）。**不调用 assertClearableRoot**——主防线是"只删受管
// 路径"，不是"猜目录是否专用"；那条防线降级为旧 DELETE /api/reports 路由的纵深防御（§6.3）。

import { desc, eq } from 'drizzle-orm'
import type { Db } from '../db/client.ts'
import { jobReports, reportCleanupPreviews, reportCleanupRuns, reportCleanupTargets } from '../db/schema.ts'
import { ApiError } from './errors.ts'
import { newCleanupPreviewId, newCleanupRunId, newCleanupTargetId } from './id.ts'
import { deleteReport } from './report-store.ts'

/** 预览有效期（§5.4：确认窗口打开后超过 5 分钟必须重新取快照）。 */
export const CLEANUP_PREVIEW_TTL_MS = 5 * 60 * 1000

/** 服务端生成的确认短语（§5.4：要求输入 `DELETE N REPORTS`）。 */
export function cleanupConfirmationPhrase(targetCount: number): string {
  return `DELETE ${targetCount} REPORTS`
}

export interface CleanupPreviewSnapshot {
  previewId: string
  targetCount: number
  estimatedBytes: number
  confirmationPhrase: string
  expiresAt: number
}

/** 冻结当前全部 job_reports 行为一份 preview + N 条 target。纯 DB 快照，不碰磁盘。 */
export function createCleanupPreview(db: Db, t: number): CleanupPreviewSnapshot {
  const rows = db.select().from(jobReports).all()
  const previewId = newCleanupPreviewId()
  const confirmationPhrase = cleanupConfirmationPhrase(rows.length)
  const estimatedBytes = rows.reduce((sum, r) => sum + r.sizeBytes, 0)
  const expiresAt = t + CLEANUP_PREVIEW_TTL_MS

  db.transaction((tx) => {
    tx.insert(reportCleanupPreviews)
      .values({ id: previewId, confirmationPhrase, targetCount: rows.length, estimatedBytes, createdAt: t, expiresAt })
      .run()
    for (const row of rows) {
      tx.insert(reportCleanupTargets)
        .values({
          id: newCleanupTargetId(),
          previewId,
          reportId: row.id,
          storagePathSnapshot: row.storagePath,
          expectedBytes: row.sizeBytes,
        })
        .run()
    }
  })

  return { previewId, targetCount: rows.length, estimatedBytes, confirmationPhrase, expiresAt }
}

export interface CleanupTargetOutcome {
  reportId: string
  result: 'succeeded' | 'already_absent' | 'failed'
  freedBytes: number
  error: string | null
}

export interface CleanupRunResult {
  runId: string
  result: 'succeeded' | 'partial_failed'
  targetCount: number
  succeededCount: number
  alreadyAbsentCount: number
  failedCount: number
  freedBytes: number
  errorSummary: string | null
  targets: CleanupTargetOutcome[]
}

/**
 * 校验 preview（存在 / 未消费 / 未过期 / 短语匹配）后，逐条删除冻结 target 并写回 run 审计。
 * 任何校验失败都抛 ApiError（§㉞：各失败原因的下一步动作不同，用不同 code 区分）。
 */
export async function confirmCleanup(
  db: Db,
  root: string,
  input: { previewId: string; confirmationPhrase: string; requestedBy: string },
  t: number,
): Promise<CleanupRunResult> {
  const preview = db
    .select()
    .from(reportCleanupPreviews)
    .where(eq(reportCleanupPreviews.id, input.previewId))
    .get()
  if (!preview) throw new ApiError('NOT_FOUND', `清理预览不存在: ${input.previewId}`)
  if (preview.consumedAt !== null) {
    throw new ApiError('CLEANUP_PREVIEW_CONSUMED', '这份预览已经确认过，请重新取快照')
  }
  if (t > preview.expiresAt) {
    throw new ApiError('CLEANUP_PREVIEW_EXPIRED', '清理预览已过期（5 分钟），请重新取快照')
  }
  if (input.confirmationPhrase !== preview.confirmationPhrase) {
    throw new ApiError('CLEANUP_PHRASE_MISMATCH', '确认短语不匹配，未执行任何删除')
  }

  // 先置 consumed（better-sqlite3 同步，此步与删除之间没有并发窗口），
  // 再逐条删——重复 confirm 在进入删除前就被拒绝，不会二次删。
  db.update(reportCleanupPreviews).set({ consumedAt: t }).where(eq(reportCleanupPreviews.id, preview.id)).run()

  const targets = db
    .select()
    .from(reportCleanupTargets)
    .where(eq(reportCleanupTargets.previewId, preview.id))
    .all()

  const runId = newCleanupRunId()
  const outcomes: CleanupTargetOutcome[] = []
  let succeededCount = 0
  let alreadyAbsentCount = 0
  let failedCount = 0
  let freedBytes = 0
  const errors: string[] = []

  for (const target of targets) {
    // 按冻结时的 storage_path_snapshot 删，不回读 job_reports.storagePath（C1：执行集合 = 确认集合）。
    const outcome = await deleteReport(db, root, { id: target.reportId, storagePath: target.storagePathSnapshot })
    if (outcome.kind === 'deleted') {
      succeededCount += 1
      freedBytes += outcome.freedBytes
      db.update(reportCleanupTargets)
        .set({ runId, result: 'succeeded', actualFreedBytes: outcome.freedBytes })
        .where(eq(reportCleanupTargets.id, target.id))
        .run()
      outcomes.push({ reportId: target.reportId, result: 'succeeded', freedBytes: outcome.freedBytes, error: null })
    } else if (outcome.kind === 'already_absent') {
      alreadyAbsentCount += 1
      db.update(reportCleanupTargets)
        .set({ runId, result: 'already_absent', actualFreedBytes: 0 })
        .where(eq(reportCleanupTargets.id, target.id))
        .run()
      outcomes.push({ reportId: target.reportId, result: 'already_absent', freedBytes: 0, error: null })
    } else {
      failedCount += 1
      errors.push(`${target.reportId}: ${outcome.error}`)
      db.update(reportCleanupTargets)
        .set({ runId, result: 'failed', lastError: outcome.error })
        .where(eq(reportCleanupTargets.id, target.id))
        .run()
      outcomes.push({ reportId: target.reportId, result: 'failed', freedBytes: 0, error: outcome.error })
    }
  }

  const result = failedCount === 0 ? 'succeeded' : 'partial_failed'
  const errorSummary = errors.length > 0 ? errors.join('; ') : null
  db.insert(reportCleanupRuns)
    .values({
      id: runId,
      previewId: preview.id,
      requestedBy: input.requestedBy,
      confirmedAt: t,
      result,
      targetCount: targets.length,
      succeededCount,
      alreadyAbsentCount,
      failedCount,
      freedBytes,
      errorSummary,
    })
    .run()

  return {
    runId,
    result,
    targetCount: targets.length,
    succeededCount,
    alreadyAbsentCount,
    failedCount,
    freedBytes,
    errorSummary,
    targets: outcomes,
  }
}

export interface CleanupRunSummary {
  runId: string
  requestedBy: string
  confirmedAt: number
  result: 'succeeded' | 'partial_failed'
  targetCount: number
  succeededCount: number
  alreadyAbsentCount: number
  failedCount: number
  freedBytes: number
  errorSummary: string | null
}

/** 审计查询：最近 N 次清理 run（按确认时间倒序）。readonly 会话也能看（§8.1）。 */
export function listCleanupRuns(db: Db, limit = 20): CleanupRunSummary[] {
  const runs = db
    .select()
    .from(reportCleanupRuns)
    .orderBy(desc(reportCleanupRuns.confirmedAt))
    .limit(limit)
    .all()
  return runs.map((r) => ({
    runId: r.id,
    requestedBy: r.requestedBy,
    confirmedAt: r.confirmedAt,
    result: r.result,
    targetCount: r.targetCount,
    succeededCount: r.succeededCount,
    alreadyAbsentCount: r.alreadyAbsentCount,
    failedCount: r.failedCount,
    freedBytes: r.freedBytes,
    errorSummary: r.errorSummary,
  }))
}

/** 单次 run 的完整审计（run 汇总 + 逐 target 结果）。不存在返回 null。 */
export function getCleanupRun(db: Db, runId: string) {
  const run = db.select().from(reportCleanupRuns).where(eq(reportCleanupRuns.id, runId)).get()
  if (!run) return null
  const targets = db
    .select()
    .from(reportCleanupTargets)
    .where(eq(reportCleanupTargets.runId, runId))
    .orderBy(desc(reportCleanupTargets.id))
    .all()
  return {
    runId: run.id,
    requestedBy: run.requestedBy,
    confirmedAt: run.confirmedAt,
    result: run.result,
    targetCount: run.targetCount,
    succeededCount: run.succeededCount,
    alreadyAbsentCount: run.alreadyAbsentCount,
    failedCount: run.failedCount,
    freedBytes: run.freedBytes,
    errorSummary: run.errorSummary,
    targets: targets.map((t) => ({
      reportId: t.reportId,
      result: t.result,
      actualFreedBytes: t.actualFreedBytes,
      lastError: t.lastError,
    })),
  }
}
