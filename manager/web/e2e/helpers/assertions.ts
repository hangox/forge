// manager/web/e2e/helpers/assertions.ts —— 四路闭环断言（UI + API + DB + 磁盘）
//
// 【设计意图】19 §十：一条关键清理测试必须**同时**断言 API/页面、持久状态、磁盘事实，只断言
// 其中一个不算闭环。这里把 raw-signals（DB/磁盘原始事实）、fixtures/manager（API 事实）与
// Playwright 的 UI 断言拼起来，每个断言内部先取原始事实、再下结论（§㊺：打印原始事实 + 结论）。
//
// 命名约定：`assertXxx` 带四路事实收集；失败时 expect 的 diff 会展示每一路的原始值。

import { expect, type Page } from '@playwright/test'
import type { ManagerClient } from '../fixtures/manager'
import { listDisk, pageText, readDiskBytes, reportRowById, type DiskEntry } from './raw-signals'

export interface StackHandles {
  dbPath: string
  reportsDir: string
}

/** A 表断言：一份报告在 DB / API / 磁盘三路同时存在，且三路的 id 指向同一对象。 */
export async function assertReportPresentEverywhere(
  client: ManagerClient,
  handles: StackHandles,
  reportId: string,
): Promise<void> {
  const api = await client.reports()
  const dbRow = reportRowById(handles.dbPath, reportId)
  const disk = listDisk(handles.reportsDir).filter((e) => e.relPath.includes(reportId))

  expect(dbRow, `DB 应有该报告行（id=${reportId}）`).toBeTruthy()
  expect(api.items.some((r) => r.reportId === reportId), `API 列表应含该报告（id=${reportId}）`).toBe(true)
  // 磁盘事实：DB 的 storagePath（如 YYYY-MM-DD/<id>.gz）在磁盘上应真实存在。
  if (dbRow) {
    const onDisk = listDisk(handles.reportsDir).some((e) => e.relPath === dbRow.storage_path)
    expect(onDisk, `磁盘应有 DB 记录的 storage_path=${dbRow.storage_path}（相对 reportsDir）`).toBe(true)
  }
  expect(disk.length, `磁盘应有含该 reportId 的文件（原始事实：${JSON.stringify(listDisk(handles.reportsDir))}）`).toBeGreaterThan(0)
}

/** A 表断言：一份报告在 DB / API / 磁盘三路同时消失。 */
export async function assertReportAbsentEverywhere(
  client: ManagerClient,
  handles: StackHandles,
  reportId: string,
): Promise<void> {
  const api = await client.reports()
  const dbRow = reportRowById(handles.dbPath, reportId)
  const diskHits = listDisk(handles.reportsDir).filter((e) => e.relPath.includes(reportId))

  expect(dbRow, `DB 不应再有该报告行（id=${reportId}）`).toBeUndefined()
  expect(api.items.some((r) => r.reportId === reportId), `API 列表不应再含该报告（id=${reportId}）`).toBe(false)
  expect(diskHits, `磁盘不应再有含该 reportId 的文件（原始事实：${JSON.stringify(diskHits)}）`).toHaveLength(0)
}

/** 磁盘上按绝对路径断言"未知哨兵"逐字节仍在（A 表「不碰不属于报告的东西」）。 */
export function assertBytesOnDiskEqual(absPath: string, expected: Buffer): void {
  const actual = readDiskBytes(absPath)
  expect(actual.equals(expected), `磁盘文件 ${absPath} 应逐字节等于期望（len=${expected.length}，实际 ${actual.length}）`).toBe(true)
}

/** 磁盘上含某 relPath 的条目存在性（哨兵仍在 / 报告已消失这类单向断言）。 */
export function diskHas(reportsDir: string, relPath: string): DiskEntry | undefined {
  return listDisk(reportsDir).find((e) => e.relPath === relPath)
}

/** E 表断言：错误态 = 有限时间结束 loading + 出现"加载失败 + 重试"，且不出现"还没有数据"。 */
export async function assertErrorState(page: Page, notEmptyText: string | RegExp): Promise<void> {
  // loading 结束：加载中… 消失（默认 5s 超时，够 vite 代理回 500）。
  await expect(page.getByText('加载中…')).toHaveCount(0, { timeout: 5_000 })
  // 失败文案 + 重试动作同时在页面出现。
  await expect(page.getByText(/加载失败/).first()).toBeVisible()
  await expect(page.getByRole('button', { name: /重试/ }).first()).toBeVisible()
  // 关键负断言：不能把故障误报成空数据。
  await expect(page.getByText(notEmptyText)).toHaveCount(0)
  // §㊺：把页面原始文本打出来，让"说了但说错了"在输出里可见。
  console.log('[assertions] 错误态页面文本快照：\n' + (await pageText(page)))
}


/**
 * 【shell-ready 门】登录之后"应用外壳已经渲染出来"这个**不关心具体哪一页**的等待点。
 *
 * 🔴 为什么是一个**双语 union**而不是某一页的名字：这类断言出现在每个 spec 的登录之后，
 * 意图只是"外壳起来了、可以开始操作了"，**不**表达"我应该在哪一页"。UI 现在走 i18n
 * （`lib/i18n.tsx` 的 `dashboard`/`jobs`/… 键），`playwright.config.ts` 默认 `locale: 'zh-CN'`
 * ⇒ 页标题渲染成中文（「概览」「构建」…），而 e2e 里写死的英文旧词表在默认 locale 下
 * **恒不匹配** ⇒ 每个 spec 的第一道门就红了（2026-09-14：manager Web E2E 80/94 失败，
 * 其中 artifact 一个文件就 17 条卡在同一个门上）。
 *
 * ⚠️ 想断言"我落在了某一页"的用例**不要**用它：那种地方要精确断该页文案（默认 locale 下
 * 就是中文，例 `getByRole('heading', { name: '概览' })`，见 `i18n.spec.ts`）。union 门
 * 选任何一页都通过，用在语义断言上等于把"必须落在首页"放宽成"落在随便哪页都行"。
 *
 * 词表来源：`lib/i18n.tsx` 的 `dashboard|jobs|runners|resources|relays|projects|workspaces|
 * reports|releases|releaseTokens|settings` 两套取值（zh-CN / en-US）。
 */
const SHELL_HEADING = /^(概览|构建|Runner|资源|Relay|项目|工作区|报告|发布|发布凭据|设置|Dashboard|Jobs|Runners|Resources|Relays|Projects|Workspaces|Reports|Releases|Release Tokens|Settings)$/

/** 等到"应用外壳已渲染"（不关心落在哪一页；语义断言请精确断该页文案）。 */
export async function expectApplicationShell(page: Page): Promise<void> {
  await expect(page.getByRole('heading', { name: SHELL_HEADING })).toBeVisible()
}
