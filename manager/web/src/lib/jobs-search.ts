// manager/web/src/lib/jobs-search.ts
//
// `/jobs` 的 URL ⇄ 查询参数。**URL 是唯一真相源**（docs/design/31 §十四 批次 1）：
// 组件每次渲染从 `useSearchParams()` 现算，**不设 useState 副本**——那是 `reports.tsx` 的
// 单向同步形态（state→URL），实测在 popstate 下会分叉（地址栏回去了、UI 不动；对照实验见
// 本批 spike：`[浏览器后退] URL=?status=failed 组件显示=succeeded`）。
//
// 三个纯函数各自只干一件事，全部可被 vitest 钉住（`vitest.config.ts` 只收 `web/src/lib/**`）：
//   parseJobsSearch  读：URL → 请求参数 + 两个"非法值"信号
//   applyJobsFilter  写：改筛选（**并归 1 页**，§十七.3）
//   withJobsPage     写：翻页（默认值 1 不进 URL，§九）
//
// 🔴 **为什么非法参数必须在前端响**：后端对非法 `page`/`status` 是 `console.warn` + 回退默认 +
// **HTTP 200**（`manager/src/routes/api-jobs.ts`，reviewer 独立核实）——浏览器侧完全无感。
// 前端若照抄"静默回退"，用户贴了一条错链接会看到另一批数据而页面上什么都不说（§㉞）。

import { jobStatus } from '@schema'
import type { JobStatus } from '@schema'

/** 下拉里代表"不筛选"的哨兵值（不进 URL；进 URL 时表示"删掉这个 key"）。 */
export const JOBS_ALL = '__all__'

export interface ParsedJobsSearch {
  status: JobStatus | undefined
  clientEndpointId: string | undefined
  project: string | undefined
  /** 真正用于请求的页码；URL 里的值非法时回退 1（但**不**改写 URL）。 */
  page: number
  /** URL 里 `status` 的原始值，且它不在协议枚举里；否则 null。 */
  invalidStatus: string | null
  /** URL 里 `page` 的原始值，且它不是正整数；否则 null。 */
  invalidPage: string | null
}

/** 读：`URLSearchParams` → 请求参数 + 非法值信号。**绝不改写 URL**（④要求非法值仍在地址栏）。 */
export function parseJobsSearch(params: URLSearchParams): ParsedJobsSearch {
  const rawStatus = params.get('status')
  const validStatuses = jobStatus.options as readonly string[]
  const invalidStatus = rawStatus !== null && !validStatuses.includes(rawStatus) ? rawStatus : null

  const rawPage = params.get('page')
  let page = 1
  let invalidPage: string | null = null
  if (rawPage !== null) {
    // 只接受**纯数字的正整数**：`Number('2.5')` 是 2.5、`Number('0x2')` 是 2、`Number('')` 是 0
    // ——用正则而不是 Number()，否则 `?page=2.5` 会被悄悄当成第 2 页（又一种"错了但什么都不响"）。
    if (/^[0-9]+$/.test(rawPage) && Number(rawPage) >= 1) page = Number(rawPage)
    else invalidPage = rawPage
  }

  const rawEndpoint = params.get('clientEndpointId')
  const rawProject = params.get('project')
  return {
    // 非法 status 一律**忽略这个筛选**（与后端一致），但地址栏里的值原样留着，由横幅说明
    status: rawStatus !== null && invalidStatus === null ? (rawStatus as JobStatus) : undefined,
    clientEndpointId: rawEndpoint === null || rawEndpoint === '' ? undefined : rawEndpoint,
    project: rawProject === null || rawProject === '' ? undefined : rawProject,
    page,
    invalidStatus,
    invalidPage,
  }
}

export type FilterPatch = {
  /** `null` = 删掉这个筛选；`undefined`/省略 = 不动它。 */
  status?: string | null
  clientEndpointId?: string | null
  project?: string | null
}

/**
 * 写：改筛选。
 *
 * 🔴 **一律把 `page` 归 1**（§十七.3，§66 那个形状）：不改页码的话，在第 3 页把状态改成
 * failed 会 push 出 `?status=failed&page=3`，而结果只有 1 页 ⇒ 页面同时渲染「第 3 页超出
 * 范围（共 1 页）」和「没有匹配的构建」——**把用户自己没做错的事说成"你的 URL 错了"**。
 */
export function applyJobsFilter(current: URLSearchParams, patch: FilterPatch): URLSearchParams {
  const next = new URLSearchParams(current)
  const put = (key: keyof FilterPatch, value: string | null | undefined) => {
    if (value === undefined) return
    if (value === null || value === '') next.delete(key)
    else next.set(key, value)
  }
  put('status', patch.status)
  put('clientEndpointId', patch.clientEndpointId)
  put('project', patch.project)
  next.delete('page') // ← 归 1 页（默认值不进 URL，§九）
  return next
}

/** 写：翻页。`page <= 1` ⇒ 删掉该 key（默认值不进 URL）。 */
export function withJobsPage(current: URLSearchParams, page: number): URLSearchParams {
  const next = new URLSearchParams(current)
  if (page <= 1) next.delete('page')
  else next.set('page', String(page))
  return next
}
