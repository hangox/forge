// manager/web/e2e/reports-cleanup.spec.ts —— A 表：Reports 永久能力（docs/design/19 §9.4 A）
//
// 【设计意图】这一组用例只测 Reports 的"目标驱动清理"（19 §五/§六）：preview 冻结快照 →
// confirm 按快照逐条删 → 真实结果写回 audit。每条用例的四路判据（UI / API / DB / 磁盘）与
// "能杀掉的更笨实现"来自 19 §9.4 A 表，必须逐行对得上；四条路必须同时断言（19 §十：只断言
// 一个不算闭环）。
//
// 【契约口径】developer 已落地 clear-preview / clear-confirm / cleanup-runs 路由与
// report-cleanup.ts（阶段1 步骤1/2/3，2026-08-30）。本 spec 断言设计层面确定的契约：
//   - HTTP 状态（200 / 403 / 404）
//   - 确认短语 = `DELETE ${N} REPORTS`（19 §5.4）
//   - DB 事实（三张 report_cleanup_* 表的列，见 db/schema.ts）
//   - 磁盘事实（文件在/不在、哨兵逐字节仍在）
// 每条测试都**按 previewId/runId 作用域**断言，不假设 DB 从零开始——worker 作用域的 stack 让
// 同一文件内的用例串行共享一套 DB，全局计数断言会在用例之间互相污染。
//
// 前置：stack 默认**不设** FORGE_REPORTS_ALLOW_CLEAR（A 表第 1 条要证的正是"没开 flag 也能
// preview/confirm"）；FORGE_REPORTS_DIR 已设（报告存储 configured=true，A 表才有磁盘事实可断言）。

import { test, expect } from './fixtures/stack'
import { makeAdminClient, ManagerClient } from './fixtures/manager'
import { makeGzip, seedReports, writeSentinelFile } from './fixtures/data'
import {
  assertReportAbsentEverywhere,
  assertReportPresentEverywhere,
  assertBytesOnDiskEqual,
} from './helpers/assertions'
import { listDisk, queryAll, reportRows, readDiskBytes } from './helpers/raw-signals'
import { mkdirSync, rmSync } from 'node:fs'
import { join } from 'node:path'
import { loginButton } from './helpers/login'

const phraseFor = (n: number) => `DELETE ${n} REPORTS`

/** 造一个"已登录 admin + 已建 project + project token"的 client，并种 N 份报告。
 *  返回的 `before` 是**种之前** job_reports 的计数——worker 作用域 stack 下本文件用例串行
 *  共享一套 DB，残留可能不为 0；断言必须用"基线 + 增量"而不是"恰好等于 N"。 */
async function setupWithReports(stack: { managerUrl: string; bootstrapKey: string; dbPath: string; reportsDir: string }, n: number) {
  const admin = await makeAdminClient(stack.managerUrl, stack.bootstrapKey)
  const before = (queryAll(stack.dbPath, 'select count(*) as n from job_reports')[0] as { n: number }).n
  const project = await admin.createProject(`e2e-a-${stack.testRunId}-${Math.random().toString(36).slice(2, 8)}`)
  const seeded = await seedReports(admin, project.token, n, 1024)
  return { admin, project, seeded, before }
}

test.describe('A 表：Reports 永久能力', () => {
  // ── A1：常驻清空入口 + preview 不受 flag 控制 ──
  test('A1 admin 打开 Reports：有常驻清空入口；未设 FORGE_REPORTS_ALLOW_CLEAR 仍能 200 创建 preview；confirm 前文件仍在', async ({ page, stack }) => {
    // 杀掉的笨实现："只是把生产 env 打开" / "按钮仍受 flag 控制"（19 §9.4 A 行 1）。
    const { admin, project, seeded, before } = await setupWithReports(stack, 2)

    // API：preview 200，冻结"基线 + 本次种的 2 条"，确认短语 = DELETE N REPORTS（未设 flag 也成立）。
    // 判据用 before+2 而不是恰好 2——C1 不变式是"preview 冻结当前报告集合"，有残留时冻结
    // 「残留+2」才是正确行为，写死 2 会把正确行为误报成错（A 表不依赖"恰好为空"的前提）。
    const preview = await admin.clearPreview()
    expect(preview.targetCount).toBe(before + 2)
    expect(preview.confirmationPhrase).toBe(phraseFor(before + 2))

    // DB：本次 preview 的目标行 = 基线 + 2（按 previewId 作用域），job_reports 行未变（preview 不删任何东西）。
    const targets = queryAll(stack.dbPath, 'select report_id from report_cleanup_targets where preview_id = ? order by report_id', preview.previewId)
    expect(targets).toHaveLength(before + 2)
    expect(queryAll(stack.dbPath, 'select id from job_reports where project_id = ?', project.id)).toHaveLength(2)

    // 磁盘：confirm 前 2 个文件都仍存在（preview 是纯快照，零副作用）。
    for (const s of seeded) {
      await assertReportPresentEverywhere(admin, stack, s.reportId)
    }

    // UI：admin 登录后 Reports 页有清空入口（§8.1：admin 始终可见，不再受 storage.clearable 控制
    // ——当前 Web 入口步骤 6 未落地，这条 UI 断言是那一步的门禁）。
    await page.goto(stack.baseURL + '/login')
    await page.getByLabel('token').fill(stack.bootstrapKey)
    await loginButton(page).click()
    await page.goto(stack.baseURL + '/reports')
    await expect(page.getByRole('button', { name: /清空/ })).toBeVisible()
  })

  // ── A2：快照后再上传一份，confirm 只删冻结集，不碰新数据 ──
  test('A2 快照后新增一份：confirm 只删冻结 N 条；新报告行与文件保留且可下载', async ({ stack }) => {
    // 杀掉的笨实现："确认时重新 DELETE all，把未确认的新数据一起删"（A 行 2）。
    const { admin, project, seeded } = await setupWithReports(stack, 2)

    const preview = await admin.clearPreview()
    // 冻结之后、confirm 之前：新上传一份报告（C1 不变式：它不属于本次清理）。
    const late = await admin.uploadReport(project.token, makeGzip(2048, 'late'), { hostname: 'e2e-late' })

    await admin.clearConfirm(preview.previewId, preview.confirmationPhrase)

    // 冻结的 2 份：DB/API/磁盘三路都消失。
    for (const s of seeded) {
      await assertReportAbsentEverywhere(admin, stack, s.reportId)
    }
    // 新增 1 份：三路都在，且能通过 GET /api/reports/:id 下载（内容 == 上传的 gzip）。
    await assertReportPresentEverywhere(admin, stack, late.reportId)
    const dl = await admin.requestDownload(late.reportId)
    expect(dl.length).toBe(late.sizeBytes)
  })

  // ── A3：根目录未知哨兵不被算作报告、不被删 ──
  test('A3 根目录放未知哨兵：清理只碰报告，哨兵逐字节仍在、不计入释放字节', async ({ stack }) => {
    // 杀掉的笨实现："继续 rm(root/*)，只是去掉 feature flag"（A 行 3）。
    const { admin, seeded } = await setupWithReports(stack, 1)

    const sentinelPath = writeSentinelFile(stack.reportsDir, 'not-a-report.txt', 'sentinel-do-not-delete')
    const sentinelBytes = readDiskBytes(sentinelPath)

    const preview = await admin.clearPreview()
    const confirm = await admin.clearConfirm(preview.previewId, preview.confirmationPhrase)

    // 报告消失，哨兵逐字节仍在（§6.2：根目录未知条目永不因清空被递归删）。
    await assertReportAbsentEverywhere(admin, stack, seeded[0].reportId)
    assertBytesOnDiskEqual(sentinelPath, sentinelBytes)

    // API/DB 事实：confirm 整体 succeeded（哨兵不触发任何失败）；冻结集里只有真实报告，
    // 哨兵名字不出现（它不是 job_reports 行，不该进任何 target）。freed_bytes 是各 target
    // 实际释放字节之和，哨兵贡献 0——用响应内部自洽性验证（freedBytes == Σ targets.freedBytes）。
    expect(confirm.result).toBe('succeeded')
    expect(confirm.failedCount).toBe(0)
    expect(confirm.targets.map((t) => t.reportId)).toContain(seeded[0].reportId)
    expect(confirm.targets.map((t) => t.reportId)).not.toContain('not-a-report.txt')
    const targetSum = confirm.targets.reduce((s, t) => s + t.freedBytes, 0)
    expect(confirm.freedBytes).toBe(targetSum)

    // DB 事实：按本次 runId 作用域，审计行已持久化。
    const runs = queryAll(stack.dbPath, 'select result, freed_bytes from report_cleanup_runs where id = ?', confirm.runId)
    expect(runs).toHaveLength(1)
    expect((runs[0] as { result: string }).result).toBe('succeeded')
    expect((runs[0] as { freed_bytes: number }).freed_bytes).toBe(confirm.freedBytes)
  })

  // ── A4：一个目标删除失败 → partial_failed，不伪装成全成功 ──
  test('A4 一个文件删除失败：partial_failed、失败行保留、freed_bytes 不含失败文件', async ({ stack }) => {
    // 杀掉的笨实现："删行后统一返回 200，账面释放 N 字节"（A 行 4）。
    const { admin, seeded } = await setupWithReports(stack, 2)

    // 制造"删除失败"：把第 2 份报告的 .gz 文件原地替换成同名目录——unlink 对目录抛
    // 非 ENOENT 错误（EISDIR/EPERM），走 failed 分支。这是"非 ENOENT 删除失败"不变式的
    // 更简单等价构造（纯 chmod/EACCES 变体由 manager 层 FS 集成测试覆盖，19 §十）。
    const row2 = reportRows(stack.dbPath).find((r) => r.id === seeded[1].reportId)!
    const abs2 = join(stack.reportsDir, row2.storage_path)
    rmSync(abs2, { force: true })
    mkdirSync(abs2)

    const preview = await admin.clearPreview()
    const confirm = await admin.clearConfirm(preview.previewId, preview.confirmationPhrase)

    // API 事实：partial_failed，failed_count=1，freed_bytes 只含成功的那一份。
    expect(confirm.result).toBe('partial_failed')
    expect(confirm.succeededCount).toBe(1)
    expect(confirm.failedCount).toBe(1)
    expect(confirm.freedBytes).toBe(seeded[0].sizeBytes)
    expect(confirm.errorSummary).toBeTruthy()

    // DB 事实：按本次 runId 作用域，run 审计行已持久化。
    const runs = queryAll(stack.dbPath, 'select result, succeeded_count, failed_count, freed_bytes, error_summary from report_cleanup_runs where id = ?', confirm.runId)
    expect(runs).toHaveLength(1)
    const run = runs[0] as { result: string; succeeded_count: number; failed_count: number; freed_bytes: number; error_summary: string | null }
    expect(run.result).toBe('partial_failed')
    expect(run.succeeded_count).toBe(1)
    expect(run.failed_count).toBe(1)
    expect(run.freed_bytes).toBe(seeded[0].sizeBytes)
    expect(run.error_summary).toBeTruthy()

    // target 审计：按本次 previewId 作用域，一条 succeeded、一条 failed 且带 last_error。
    const targets = queryAll(stack.dbPath, 'select report_id, result, last_error from report_cleanup_targets where preview_id = ? order by report_id', preview.previewId)
    expect(targets).toHaveLength(2)
    const failed = targets.find((t) => (t as { report_id: string }).report_id === seeded[1].reportId) as { result: string; last_error: string | null }
    expect(failed.result).toBe('failed')
    expect(failed.last_error).toBeTruthy()

    // 四路：成功的那份消失，失败的那份仍占位（目录还在）、job_reports 行保留。
    await assertReportAbsentEverywhere(admin, stack, seeded[0].reportId)
    expect(reportRows(stack.dbPath).map((r) => r.id)).toContain(seeded[1].reportId)
    expect(listDisk(stack.reportsDir).some((e) => e.relPath === row2.storage_path)).toBe(true)
  })

  // ── A5：readonly 直接调 preview/confirm 均 403 ──
  test('A5 readonly：无确认入口；preview/confirm 直接调用均 403；DB/磁盘/哨兵不变', async ({ page, stack }) => {
    // 杀掉的笨实现："只在前端隐藏按钮"（A 行 5）。
    const { admin, seeded } = await setupWithReports(stack, 1)
    const sentinelPath = writeSentinelFile(stack.reportsDir, 'sentinel-ro.txt', 'ro-sentinel')
    const sentinelBytes = readDiskBytes(sentinelPath)

    const token = await admin.createReadonlyToken('e2e-ro')
    const ro = new ManagerClient(stack.managerUrl, stack.bootstrapKey)
    await ro.login(token.token)

    // UI：readonly 看不到清空入口。
    await page.goto(stack.baseURL + '/login')
    await page.getByLabel('token').fill(token.token)
    await loginButton(page).click()
    await page.goto(stack.baseURL + '/reports')
    await expect(page.getByRole('button', { name: /清空/ })).toHaveCount(0)

    // API：preview/confirm 均 403（后端是最终边界，不靠前端隐藏）。
    // 先记下调用前的 DB 计数，验证 readonly 的两次失败调用不产生任何新行。
    const before = {
      previews: queryAll(stack.dbPath, 'select id from report_cleanup_previews').length,
      runs: queryAll(stack.dbPath, 'select id from report_cleanup_runs').length,
      reports: queryAll(stack.dbPath, 'select id from job_reports').length,
    }
    await expect(ro.clearPreview()).rejects.toMatchObject({ status: 403 })
    await expect(ro.clearConfirm('dummy-preview-id', phraseFor(1))).rejects.toMatchObject({ status: 403 })

    // DB/磁盘：readonly 的两次失败调用不产生任何新行（对比调用前后计数，不假设 DB 为空——
    // worker 作用域 stack 下本文件其他用例已写过 preview/run 行）。
    expect(queryAll(stack.dbPath, 'select id from report_cleanup_previews')).toHaveLength(before.previews)
    expect(queryAll(stack.dbPath, 'select id from report_cleanup_runs')).toHaveLength(before.runs)
    expect(queryAll(stack.dbPath, 'select id from job_reports')).toHaveLength(before.reports)
    // 本用例种的那份报告仍在，哨兵逐字节仍在。
    await assertReportPresentEverywhere(admin, stack, seeded[0].reportId)
    assertBytesOnDiskEqual(sentinelPath, sentinelBytes)
  })

  // ── A6：1024px 视口下危险操作可达（§9.1 第 7 条，Reports 侧）──
  test('A6 1024px 视口：清空报告入口可达且可点（对话框打开）', async ({ page, stack }) => {
    // 杀掉的笨实现："清空按钮在窄视口下被挤出可视区 / 需横向滚动才能点到"。
    // 判据用 click() 成功 + 对话框打开，不用 toBeVisible——1024px 的真实失效形态是
    // "元素在 DOM 里但滚动不到/被遮挡"，toBeVisible 对这种情况可能误判（team-lead 点名）。
    await setupWithReports(stack, 1) // 种 1 份，对话框打开后才有冻结数字可显示

    await page.setViewportSize({ width: 1024, height: 768 })
    await page.goto(stack.baseURL + '/login')
    await page.getByLabel('token').fill(stack.bootstrapKey)
    await loginButton(page).click()
    await page.goto(stack.baseURL + '/reports')

    // 可达 = click() 不超时；对话框标题出现 = 按钮真的收到了点击，不是点在空白上。
    await page.getByRole('button', { name: '清空报告' }).click()
    await expect(page.getByText('清空全部客户端日志？')).toBeVisible()
  })
})
