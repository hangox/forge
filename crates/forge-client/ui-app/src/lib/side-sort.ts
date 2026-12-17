import type { Job } from './types'

/**
 * 侧栏「排序」这条判据的**唯一实现**——PC（`components/Sidebar.tsx`）与移动端
 * （`mobile/HomeLists.tsx` / `mobile/useMobileModel.ts`）共用。
 *
 * ## 为什么收在一处
 * 14 号 §4.1 那条：同一个判断写两遍，迟早一边改、另一边没改，而现象是
 * **"同一个列表在电脑上是最近的在前、手机上还是按项目分的"**——两边各自看都正常。
 * 这次新增的是两态切换（`recent` 平铺 / `project` 分组）+ 一条持久化 + 三处由模式派生的
 * 显示判据，正好是最容易分叉的形状（颜色/顺序/折叠条件各写一份）。
 *
 * ## 设计稿出处（两端各自那一份）
 * - PC：`design-src/Client Web 新设计 v2.dc.html` `:90-96`（分段控件）、`:582-587`（逻辑+状态）、
 *   `:111`（行内项目名小字）；
 * - 移动：`design-src/Client-Web-移动端.dc.html` `:83-88`（标题行右侧）、`:358-364`（逻辑+状态）。
 * 两端的**判据**逐字一致，只有尺寸不同（PC 按钮 20px / 移动 22px），所以尺寸留在各自那边。
 */

export type SideSort = 'recent' | 'project'

/** 默认模式（设计稿的 `localStorage.getItem(...) || 'recent'`）。 */
export const SIDE_SORT_DEFAULT: SideSort = 'recent'

/**
 * 持久化的键。
 * ⚠️ 设计稿原文写的是 `forge.sideSort`，**改成 `forge.ui.sideSort`**（裁定 C6）：
 * 与既有 `forge.ui.theme` / `forge.ui.notify` 同一命名空间——同一个页面写进 localStorage 的
 * 键各自为政时，清理/迁移时没人说得清哪些属于本页。
 */
export const SIDE_SORT_KEY = 'forge.ui.sideSort'

export const SIDE_SORT_VALUES: readonly SideSort[] = ['recent', 'project']

/** 两个按钮的文案与 title（**设计稿逐字**，两端一致）。 */
export const SIDE_SORT_LABEL: Record<SideSort, string> = { recent: '最近活动', project: '按项目' }
export const SIDE_SORT_TITLE: Record<SideSort, string> = {
  recent: '按最近一次构建时间平铺排序',
  project: '按 git 项目分组',
}

/**
 * 分段控件两态的外观（设计稿 `:586` 的 `segOn`/`segOff`）。
 * 两端共用同一对 class ⇒「选中的那个看起来一样」不靠两边各自记。
 */
export const SEGMENT_ON = 'bg-background text-foreground shadow-[0_1px_2px_rgba(0,0,0,.08)]'
export const SEGMENT_OFF = 'bg-transparent text-muted-foreground shadow-none'

/** 供分段按钮取自己那一态的 class。 */
export function segmentClass(on: boolean): string {
  return on ? SEGMENT_ON : SEGMENT_OFF
}

export function isSideSort(v: unknown): v is SideSort {
  return v === 'recent' || v === 'project'
}

/**
 * 读记忆的模式。**读失败 / 值不合法 ⇒ 默认 `recent`**（不猜、不报错）——
 * 与 `hooks/useTheme.ts` 的 `readStoredTheme` 同一条口径：隐私模式/配额满时
 * `localStorage` 会**抛异常**（不是返回 null），而这两种降级都不该让任何东西报错。
 */
export function readSideSort(storage: Pick<Storage, 'getItem'> = window.localStorage): SideSort {
  try {
    const v = storage.getItem(SIDE_SORT_KEY)
    return isSideSort(v) ? v : SIDE_SORT_DEFAULT
  } catch {
    return SIDE_SORT_DEFAULT
  }
}

/** 写回。失败时**吞掉**：本次会话照常生效，只是下次打开回到默认。 */
export function writeSideSort(mode: SideSort, storage: Pick<Storage, 'setItem'> = window.localStorage): void {
  try {
    storage.setItem(SIDE_SORT_KEY, mode)
  } catch {
    /* 存储被禁用：本次会话仍然生效 */
  }
}

/**
 * `cwd` → 目录名（basename）。**这是那条统一口径的规范实现**（`mobile/contracts.ts` 的文件头
 * 与 PC 侧几处内联写法都指向同一条规则：去掉尾斜杠后取最后一段）。
 */
export function folderOf(cwd: string | null | undefined): string {
  return (cwd || '').replace(/\/+$/, '').split('/').pop() || (cwd || '')
}

/** 一个目录桶：键（PC 用完整 cwd、移动端用文件夹名）+ 它下面的 job（保持传入顺序）。 */
export interface WorkspaceBucket<T> {
  key: string
  jobs: T[]
}

/**
 * 把 job 按**目录**分桶并排序。
 *
 * 🔴 **调用方必须传"按时间新→旧"的列表**（服务端 `/api/jobs` 就是这个顺序，
 * `visible` 也保持它）——函数内部不再按 `startedAt` 重排，因为两端要的"位置"定义不同：
 * PC 是"该目录在**当前筛选结果**里的位置"、移动端是"该目录在**全量列表**里的位置"。
 * 于是排序语义由调用方把合适的列表传进来决定，函数只保证**分桶 + 保持该顺序 + 折叠结构一致**。
 *
 * ⚠️ 只产出**真的有 job 的目录**：调用方传"当前筛选下可见的 job"时，
 * 没有可见记录的目录压根不会出现——这正是裁定 C4（PC 平铺模式不要把空目录塞进来）靠的那一点。
 */
export function orderedWorkspaces<T>(jobs: T[], keyAt: (j: T) => string): Array<WorkspaceBucket<T>> {
  const out: Array<WorkspaceBucket<T>> = []
  const at = new Map<string, number>()
  for (const j of jobs) {
    const key = keyAt(j)
    if (!key) continue
    const i = at.get(key)
    if (i == null) {
      at.set(key, out.length)
      out.push({ key, jobs: [j] })
    } else {
      out[i].jobs.push(j)
    }
  }
  return out
}

/** 平铺模式（`recent`）下目录行的键：所有目录挤在**一个**组里。 */
export const FLAT_GROUP_KEY = '__recent'

/** 该模式是否显示项目组头（设计稿 `showHead: !byRecent`）。 */
export function showsGroupHead(mode: SideSort): boolean {
  return mode === 'project'
}

/** 该模式是否在行内显示所属项目名的小字（设计稿 `showProject: byRecent`）。 */
export function showsProjectLine(mode: SideSort): boolean {
  return mode === 'recent'
}

/**
 * 平铺模式下**组内第一行**不画上边框（设计稿的 `topBd`）：
 * 第一行上面就是容器边缘，再画一条会与卡片的边撞成双线。
 */
export function isBorderlessRow(mode: SideSort, indexInGroup: number): boolean {
  return mode === 'recent' && indexInGroup === 0
}

/** 便捷：一个目录名 → 它是否排在**平铺组的第一位**（调用方按 `orderedWorkspaces` 的顺序遍历时用）。 */
export function borderlessAt(mode: SideSort, index: number): boolean {
  return isBorderlessRow(mode, index)
}

/** 给 PC 的分组用：按项目把桶再分一层（移动端的 `ProjectGroup` 是同一形状）。 */
export function groupByProject<T>(
  buckets: Array<WorkspaceBucket<T>>,
  projectAt: (j: T) => string,
  mode: SideSort,
  unknownProject: string,
): Array<{ project: string; buckets: Array<WorkspaceBucket<T>> }> {
  if (!showsGroupHead(mode)) {
    return [{ project: FLAT_GROUP_KEY, buckets }]
  }
  const out: Array<{ project: string; buckets: Array<WorkspaceBucket<T>> }> = []
  const at = new Map<string, number>()
  for (const b of buckets) {
    const p = projectAt(b.jobs[0]) || unknownProject
    const i = at.get(p)
    if (i == null) {
      at.set(p, out.length)
      out.push({ project: p, buckets: [b] })
    } else {
      out[i].buckets.push(b)
    }
  }
  return out
}

/** 给调用方省一次 `folderOf`：`Job` 的默认键（basename）。PC 侧要完整 cwd 时自己传 `j => j.cwd`。 */
export const folderKey = (j: Job): string => folderOf(j.cwd)
