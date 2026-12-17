import { fmtDuration } from './format'

/**
 * 「本次耗时」与**该目录平均**的对比文案（设计稿 v2 `:332` 的落点、`:621` 的取值规则）。
 *
 * ## 设计稿的两档（去掉 seed 里演示用的硬编码之后）
 * ```js
 * durCompare: j.status === 'succeeded' && j.folder === 'A1_1'   // ← seed 的演示条件
 *   ? '比该目录平均快 6 秒'                                      // ← seed 的固定文案
 *   : isRunning ? '该目录平均 ' + WS.find(w => w.folder === j.folder).avg : ''
 * ```
 * ⇒ 真实规则两条：
 * - **终态成功** ⇒ 与该目录平均比（快/慢 + 差多少）；
 * - **进行中** ⇒ 只报该目录平均（还没有结果可比）；
 * - 其余（失败/取消/还没开始）⇒ **不显示**（设计稿给的就是空串）。
 *
 * ## 三处"拿不到就不说"（§5.11：不得有前端编造的占位值）
 * ① `durationMs == null`（缺 `finishedAt`/`startedAt`）⇒ null；
 * ② `folderAvgMs == null`（该目录**一条已结论的构建都没有**）⇒ null；
 * ③ **`folderAvgSamples < 2` ⇒ null**：只有一个样本时"平均"就是它自己，
 *    说出来必然是「比该目录平均快 0 秒」——一句正确但没有任何信息量的话，
 *    还会让人以为系统在做对比。样本数由 `workspaceStats().avgSamples` 给（只算成功的）。
 *
 * ⚠️ **差值按"秒"比较**：`fmtDuration` 的粒度是秒，若按毫秒判方向再格式化，
 * 会渲染出「比该目录平均快 0 秒」。差到不了 1 秒时**不显示**（设计稿只有"快/慢"两档，
 * "几乎一样"没有对应文案——编一句就是新文案，宁可不说）。
 */
export interface DurCompareInput {
  /** 权威状态（`derive.jobStatusOf()` 的口径：事件流优先、meta 兜底）。 */
  status: string | null
  /** 该条构建的耗时（ms）；拿不到 = null。 */
  durationMs: number | null
  /** 它所在**目录**的平均耗时（`workspaceStats` 的 `avgDurationMs`）。 */
  folderAvgMs: number | null
  /** 那个平均数的样本数（`workspaceStats` 的 `avgSamples`）。 */
  folderAvgSamples: number
  /** 进行中（决定用哪一档）。 */
  live: boolean
}

/**
 * 那三个**数字**（`DurCompareInput` 去掉两个状态派生字段）。
 * 外壳（`App.tsx`）只算得出这三个——`status`/`live` 要用事件流优先的 `jobStatusOf`，
 * 那是详情页那一层的事。**形状只在这里定义一次**：两端各写一份的话，
 * 加一个字段时写的那一份会编译失败、另一份不会。
 */
export type DurCompareInputs = Omit<DurCompareInput, 'status' | 'live'>

export function durCompareText(i: DurCompareInput): string | null {
  if (i.folderAvgMs == null || i.folderAvgSamples < 2) return null
  const avg = fmtDuration(i.folderAvgMs)

  // 进行中：还没有结果，只报目录平均。
  if (i.live) return `该目录平均 ${avg}`

  if (i.status !== 'succeeded' || i.durationMs == null) return null
  // 差值取整到秒（与 `fmtDuration` 同一粒度）；不足 1 秒 ⇒ 不显示（见文件头）。
  const diffSec = Math.round((i.folderAvgMs - i.durationMs) / 1000)
  if (diffSec === 0) return null
  return diffSec > 0
    ? `比该目录平均快 ${fmtDuration(diffSec * 1000)}`
    : `比该目录平均慢 ${fmtDuration(-diffSec * 1000)}`
}

/**
 * 「这个 job 所在的目录」里都有哪些 job——**平均数的样本口径**。
 *
 * 🔴 键由调用方给（`keyAt`），因为两端对"目录"的定义本来就不同，而**这个差别是有意的**：
 * - **PC**：桶键是**完整 `cwd`**（`components/Sidebar.tsx` 的分组键就是它）⇒ `/x/A1_1` 与
 *   `/y/A1_1` **不合并**。**详情页必须用与它所在那张卡完全相同的键**，否则会出现
 *   「侧栏卡片写着 4 分 12 秒、点进去说比平均慢 1 分钟」——两个数字都对，来自两个不同的集合。
 * - **移动端**：桶键是目录名（`side-sort.ts` 的 `folderKey`）。
 *
 * ⚠️ 找不到这个 job 本身时返回**空数组**（不是"只有一个元素的数组"）：那样 `avgSamples`
 * 会是 1，而 `durCompareText` 对 `< 2` 一律不显示——两条路都通向"不说"，但空数组把
 * "这条记录不在手里"这个事实交了出去，调用方还能据此决定不渲染整行。
 */
export function folderCohort<T>(jobs: T[], target: T, keyAt: (j: T) => string): T[] {
  const key = keyAt(target)
  if (!key) return []
  return jobs.filter((j) => keyAt(j) === key)
}
