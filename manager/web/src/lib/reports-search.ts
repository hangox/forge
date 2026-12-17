// manager/web/src/lib/reports-search.ts
//
// `/reports` 的 URL ⇄ 查询参数。**URL 是唯一真相源**（docs/design/31 批次 3）：
// 搜索结果每次渲染从 `params.get('q')` 派生；写入则只改 `q` 这一个 key，不把筛选状态
// 藏进一个只在挂载时初始化的 useState 副本。
//
// 输入框本身是一个短暂的编辑草稿：它不作为过滤结果的第二份真相，只负责承接连续按键，
// 再通过防抖把最终值写回 URL。URL 改变（包括浏览器前进/后退）时，组件用 `key={query}`
// 重建输入框，从 URL 恢复显示值；这样既避开受控输入 + 异步 URL 更新的逐字覆盖竞态，
// 又不让浏览器回退后地址栏与列表结果分叉。

/** 读：URL 中的 q；缺失时按空字符串（不过滤）。
 *
 * 🔴 这里刻意【不】trim——裁剪只在写 URL 时做（见 `applyReportsQuery`）。保留原始值是为了
 * "输入框显示的就是 URL 里真实写的东西"这个忠实性；`?q=%20job_abc%20` 这类手写链接，
 * 输入框应该原样显示带空格的值，不是被悄悄改写成裁剪后的样子。
 * ⚠️ 2026-09-10 复核者指出一个下游后果：这个不 trim 的原始值如果是【纯空白】
 * （比如 `?q=%20`），会让 `reports.tsx` 里"是否有查询词"的判断把它当成"有值"——
 * 那处判断已经改成显式 `.trim()`，不要在这个函数里加 trim 去将就那一处，
 * 否则会连"忠实还原 URL"这条本来就有单测钉住的行为一起改坏。 */
export function parseReportsQuery(params: URLSearchParams): string {
  return params.get('q') ?? ''
}

/** 写：空字符串删除 q，非空值写入 q；不修改传入的 URLSearchParams。 */
export function applyReportsQuery(current: URLSearchParams, query: string): URLSearchParams {
  const next = new URLSearchParams(current)
  const trimmed = query.trim()
  if (trimmed === '') next.delete('q')
  else next.set('q', trimmed)
  return next
}
