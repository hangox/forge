/**
 * 路由：`/<project>` 项目列表、`/<project>/<jobId>` 单条。
 *
 * 逐字搬自旧页面 `ui/index.html` 的两个纯函数（`parseSegments` / `parseRoute`）+ `jobUrl`。
 * 三个**确定性行为**（别当 bug 修，都有旧注释兜底）：
 * ① 工作目录不进路由——同一工程会在多个 worktree 上构建，jobId 全局唯一，不需要 cwd 定位；
 * ② 先 split 后 decodeURIComponent ⇒ 项目名里的 `%2F`（斜杠）保持单段；
 * ③ 没有项目名的记录用占位段 `-`（不可能与真实项目名冲突，且不用空段——`//x` 会被规范化掉）。
 *
 * ④ `?job=` 与 path 同时出现时 **query 覆盖 path**（实测 /probe/job_a?job=job_b ⇒ 选中 job_b、
 *    URL 自愈成 /probe/job_b）。本条在 App 里靠「先按 path 选中、再用 ?job= 覆盖」的启动顺序实现。
 */

import type { Job } from './types'

/** 未知项目的占位段（见文件头 ③）。 */
export const UNKNOWN_PROJECT_SEG = '-'
/** 侧栏与概览对「没有项目名」的统一展示文案。 */
export const UNKNOWN_PROJECT_LABEL = '（未知项目）'
export const UNKNOWN_CWD_LABEL = '（未知目录）'

/** 纯函数（可测）：先 split 后 decode——`%2F` 因此保持单段（含斜杠项目名的保证）。 */
export function parseSegments(pathname: string): string[] {
  return pathname.split('/').filter(Boolean).map(decodeURIComponent)
}

export interface Route {
  /** null = 全部项目；否则只显示该项目（含 `（未知项目）`）。 */
  project: string | null
  job: string | null
}

export function parseRoute(pathname: string): Route {
  const segs = parseSegments(pathname)
  if (segs.length === 0) return { project: null, job: null }
  const project = segs[0] === UNKNOWN_PROJECT_SEG ? UNKNOWN_PROJECT_LABEL : segs[0]
  return { project, job: segs[1] || null }
}

/** 项目名 → URL 段（未知项目用占位符，其余 encodeURIComponent）。 */
export function projectSeg(project: string): string {
  return project === UNKNOWN_PROJECT_LABEL ? UNKNOWN_PROJECT_SEG : encodeURIComponent(project)
}

/**
 * jobId → 深链。**返回 null 是语义的一部分**，必须与「返回一个占位 URL」区分开：
 * - `jobs` 里查不到 = **还没加载** ⇒ null（不改 URL，等 refreshJobs 自愈）——
 *   否则 `-/` 占位被复制走后会永久像一条无项目的失败记录；
 * - 查到但 project 为空 = **真的没有项目名** ⇒ 才用 `-/` 占位。
 */
export function jobUrl(jobs: Job[], id: string): string | null {
  const j = jobs.find((x) => x.id === id)
  if (!j) return null
  const seg = projectSeg(j.project || UNKNOWN_PROJECT_LABEL)
  return `/${seg}/${encodeURIComponent(id)}`
}

/* ════════════════════════════════════════════════════════════════════════════
 * 视图开关（`?log=max` / `?view=raw`，设计稿 §1「纯前端状态写回 URL」）
 *
 * 两个参数都是**详情页的视图状态**，写进 URL 是为了能分享深链。
 * 🔴 它们与 `?job=` 不是一类东西，处置方式**必须不同**：
 * - `?job=` 是**冗余**的（path 已经带了 jobId）⇒ 导航到深链时应当被丢掉；
 * - `log` / `view` **只能**在 URL 上表达 ⇒ 导航时若被顺手丢掉，用户"全屏看日志时
 *   点一下侧栏另一条构建"就会静默退出全屏（状态与 URL 分叉，而两边各自看都正常）。
 * ════════════════════════════════════════════════════════════════════════════ */

/** 视图开关参数表：`[参数名, 表示"开"的值]`。**加新的开关要同时改这里和 `withViewFlags`。** */
export const VIEW_FLAGS: ReadonlyArray<readonly [string, string]> = [
  ['log', 'max'],
  ['view', 'raw'],
]

/** 读一个开关（`search` 可注入以便单测）。 */
export function readFlagParam(name: string, value: string, search?: string): boolean {
  return new URLSearchParams(search ?? window.location.search).get(name) === value
}

/** 写回一个开关（`on=false` 时删掉它）。**只动这一个参数**，pathname 与其余 query 原样保留。 */
export function writeFlagParam(name: string, value: string, on: boolean): void {
  const url = new URL(window.location.href)
  if (on) url.searchParams.set(name, value)
  else url.searchParams.delete(name)
  const q = url.searchParams.toString()
  window.history.replaceState(null, '', url.pathname + (q ? `?${q}` : '') + url.hash)
}

/**
 * 写回一个**字符串型** query 参数（`value=null` 时删掉它）。**只动这一个参数**，
 * pathname 与其余 query 原样保留。
 *
 * ⚠️ 为什么与 `writeFlagParam` 并存而不是把两者合并：参数类型不同（布尔开关 vs 字符串选择），
 * 而 `writeFlagParam` 目前**没有任何测试覆盖**（`src/` 下找不到引用它的测试）⇒ 在一个没测试
 * 保护、又被 PC 侧共用的函数上做重构，风险大于省这四行。**合并的前提是先给它补测试。**
 *
 * ⚠️ 与 `VIEW_FLAGS` / `withViewFlags` **无关**，别把它加进那张表：那两个是「导航时要保留的
 * 视图开关」，而 `?ws=` 是**第三种** query 参数——它既不能在 path 里表达（`/ws/<folder>`
 * 会让一个叫 `ws` 的项目被误判，见 `Route` 的注释），又**不该**在导航时被保留
 * （导航去 job 就等于离开工作目录页；`navigate()` 传纯 pathname 天然把它丢掉，这是对的）。
 */
export function writeQueryParam(name: string, value: string | null): void {
  const url = new URL(window.location.href)
  if (value == null) url.searchParams.delete(name)
  else url.searchParams.set(name, value)
  const q = url.searchParams.toString()
  window.history.replaceState(null, '', url.pathname + (q ? `?${q}` : '') + url.hash)
}

/**
 * 把一个 path 变成「保留当前视图开关」的 path —— 导航到详情页内的另一个 job 时用。
 *
 * ⚠️ 为什么不能让 `navigate()` 自己保留：`navigate` 目前传的是**纯 pathname**，
 * 于是 `?job=` 会被自然丢掉（这是对的，path 已经表达过了）。这里要保留的是**另一类**
 * 参数，所以必须在调用点显式声明"我要保留哪些"，不能靠 navigate 猜。
 */
export function withViewFlags(path: string): string {
  const cur = new URLSearchParams(window.location.search)
  const out = new URLSearchParams()
  for (const [n, v] of VIEW_FLAGS) if (cur.get(n) === v) out.set(n, v)
  const q = out.toString()
  return q ? `${path}?${q}` : path
}
