// manager/web/src/lib/projects-search.ts
//
// `/projects` 的 URL ⇄ 查询参数。**URL 是唯一真相源**（docs/design/31 批次 3）：
// 归档勾选框每次渲染从 `useSearchParams()` 现算，不设 `showArchived` 的 useState 副本；
// 写入则统一经过 `applyProjectsArchive`，保留其它未知参数，避免一个筛选器清掉另一个
// 调用方可能加上的参数。

export interface ParsedProjectsSearch {
  showArchived: boolean
}

/** 读：只有 `?archived=1` 表示显示归档；缺失或其它值都按默认值 false。 */
export function parseProjectsSearch(params: URLSearchParams): ParsedProjectsSearch {
  return { showArchived: params.get('archived') === '1' }
}

/** 写：勾选时写入 `archived=1`，取消时删除它；不修改传入的 URLSearchParams。 */
export function applyProjectsArchive(current: URLSearchParams, showArchived: boolean): URLSearchParams {
  const next = new URLSearchParams(current)
  if (showArchived) next.set('archived', '1')
  else next.delete('archived')
  return next
}
