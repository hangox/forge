import { useEffect, useMemo, useRef, useState } from 'react'
import { Copy, EyeOff, Play, RotateCw, Search, Trash2 } from 'lucide-react'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { DropdownMenuItem } from '@/components/ui/dropdown-menu'
import { HistoryMenuTrigger } from '@/components/HistoryMenuTrigger'
import { fmtBytes, fmtDuration, fmtRemoteCommand, fmtTime } from '@/lib/format'
import type { HistoryUsage } from '@/lib/types'
import {
  filterCounts,
  jobVisual,
  matchesFilter,
  matchesQuery,
  pickRerunSource,
  SIDEBAR_FILTERS,
  SIDEBAR_FILTER_LABEL,
  statusOf,
  TERMINAL,
  workspaceStats,
  type SidebarFilter,
  type TrendCell,
} from '@/lib/status'
import { UNKNOWN_CWD_LABEL, UNKNOWN_PROJECT_LABEL } from '@/lib/route'
import {
  groupByProject,
  orderedWorkspaces,
  readSideSort,
  segmentClass,
  SIDE_SORT_LABEL,
  SIDE_SORT_TITLE,
  SIDE_SORT_VALUES,
  showsGroupHead,
  showsProjectLine,
  writeSideSort,
  type SideSort,
} from '@/lib/side-sort'
import { LIST_LOADING_TEXT, LIST_UNREACHABLE_TEXT, type JobsPhase } from '@/hooks/useJobs'
import type { PrefsApi } from '@/hooks/usePrefs'
import { hiddenCount, isHiddenJob } from '@/lib/hidden'
import { useCopy } from '@/components/useCopy'
import { clampSidebarWidth, SIDEBAR_WIDTH_KEY } from '@/lib/viewport'
import type { Job } from '@/lib/types'
import type { Confirm } from './Feedback'
import { GroupBuildButton } from './GroupBuildButton'
import { useI18n } from '@/i18n-react'

/* 「这条记录是否已隐藏」原先就写在这里（未导出）。2026-09-15 抽到 `lib/hidden.ts`：
   移动端需要**逐字相同**的那一条判据，两处各写一遍的结果是"同一份 prefs、两端显示不一致"，
   而它不报任何错（CLAUDE.md §67）。语义与归一化口径见那个文件。 */

/**
 * 侧栏（13 号计划阶段 2F）：搜索 → 筛选 chips → 项目分组（吸顶）→ 工作目录卡 → 底栏。
 *
 * 数据**全部**来自 `/api/jobs` 的前端聚合，本组件不发任何请求（唯一例外是
 * `GroupBuildButton` 的重跑，那是用户的显式动作）。
 *
 * 🔴 状态语义一律走 `lib/status.ts` 的 `jobVisual` / `matchesFilter` 等纯函数，
 * 不在这里另写一套判断——本项目已经吃过一次"同一个状态在两处结论相反"的亏
 * （`uncertain` 在 `statusVisual` 里是"结果未知"、在裸 `isStale` 里是"疑似中断"）。
 */

/** 卡片展开后先显示几条，其余折叠（13 号：展开显示最近 N 条，其余折叠）。 */
export const SIDEBAR_RECENT = 8

/**
 * 侧栏**默认**宽度（设计稿给的 280px）。
 *
 * 🔴 抽成常量而不是写在 `useState` 的初始化里，是为了让"设计稿说 280"这件事
 * **可被断言**：写在初始化闭包里时，只有"没存过宽度"的那一次命中它，
 * 而测试/审阅都看不见这个数（visual-qa 2026-09-12 的 M10 就是拿设计稿对着 340 报出来的）。
 */
export const SIDEBAR_DEFAULT_WIDTH = 280

/** 侧栏宽度（持久化到 localStorage，档位钳位见 lib/viewport.ts）。 */
export function useSidebarWidth(): { width: number; setWidth: (w: number) => void } {
  const [width, setWidthState] = useState(() => {
    try {
      const saved = Number(localStorage.getItem(SIDEBAR_WIDTH_KEY))
      if (Number.isFinite(saved) && saved > 0) return clampSidebarWidth(saved, window.innerWidth)
    } catch {
      /* 存储被禁用时用默认宽度 */
    }
    return SIDEBAR_DEFAULT_WIDTH
  })
  const setWidth = (w: number) => {
    const v = clampSidebarWidth(w, window.innerWidth)
    setWidthState(v)
    try {
      localStorage.setItem(SIDEBAR_WIDTH_KEY, String(v))
    } catch {
      /* 存储被禁用时仍可本次拖动 */
    }
  }
  return { width, setWidth }
}

/** 拖拽条：pointer capture + body 上的 resizing 类（拖拽期间光标变 col-resize、禁选中）。 */
export function SidebarResizer({ width, setWidth }: { width: number; setWidth: (w: number) => void }) {
  const { t } = useI18n()
  const dragRef = useRef<{ startX: number; startWidth: number } | null>(null)
  const [dragging, setDragging] = useState(false)

  useEffect(() => {
    document.body.classList.toggle('resizing-sidebar', dragging)
    return () => document.body.classList.remove('resizing-sidebar')
  }, [dragging])

  return (
    <div
      id="sidebar-resizer"
      className="sidebar-resizer"
      role="separator"
      aria-orientation="vertical"
      aria-label={t('调整侧栏宽度')}
      onPointerDown={(e) => {
        dragRef.current = { startX: e.clientX, startWidth: width }
        e.currentTarget.setPointerCapture(e.pointerId)
        setDragging(true)
      }}
      onPointerMove={(e) => {
        const d = dragRef.current
        if (!d) return
        setWidth(d.startWidth + e.clientX - d.startX)
      }}
      onPointerUp={() => {
        dragRef.current = null
        setDragging(false)
      }}
      onPointerCancel={() => {
        dragRef.current = null
        setDragging(false)
      }}
    />
  )
}

/** 趋势条一格的配色（对应设计稿 trendColors：成功绿 / 失败红 / 取消·未知黄）。 */
const TREND_CLASS: Record<TrendCell, string> = {
  ok: 'bg-ok',
  failed: 'bg-destructive',
  warn: 'bg-warn',
}

export interface SidebarProps {
  jobs: Job[]
  /**
   * 列表相位（`useJobs.jobsPhase`）：**'还没拉到' / '拉不到' / '可以信这个列表'**。
   * 🔴 空态判据必须用它，**不能**用 `jobs.length === 0`——首帧 `jobs` 就是 `[]`（见那边的注释）。
   */
  phase: JobsPhase
  routeProject: string | null
  selected: string | null
  width: number
  now: number
  onSelect: (id: string) => void
  onProject: (project: string) => void
  /**
   * ⚠️ **暂时保留、且不再被使用**（2026-09-12，Q2）：「← 全部项目」那一行按设计稿删掉了，
   * 这个 prop 的**最后一个消费者**（外壳 `App.tsx` 里的 `onAllProjects={() => navigate('/')}`）
   * 还留在工作区里没提交——那一行位置上有 dev-web-detail 的在制品，
   * 按 §㶠（`git add <文件>` 精确不到行）我不能替他提交。
   * ⇒ 等他把 `App.tsx` 提交掉，我再把这个 prop 连同外壳那一行一起删（同一件事，不分两次做）。
   * **别在这个文件里重新用它**：那会让"删干净"这件事无限期拖下去。
   */
  onAllProjects?: () => void
  ask: Confirm['ask']
  toast: (t: string, k?: 'info' | 'error') => void
  refreshJobs: () => void
  /** 打开「发起构建」对话框（带上该卡片的目录）。 */
  onNewBuild?: (cwd: string) => void
  /** 真实历史占用（拿不到时是 null——底栏退化成只显示条数）。 */
  usage?: HistoryUsage | null
  /** 打开「清理」对话框。 */
  onCleanup?: () => void
  /**
   * 写操作不可用（B3 断开 / B4 这台机器上还没有记录，判据在外壳）。
   * 真时「清理」「新构建」「上次命令」一律禁用——**只变灰不够，还要给原因**（见 `writeBlockReason`）。
   */
  writesDisabled?: boolean
  /** 禁用的原因（当 title 用；用户只有把鼠标停上去才看得到，所以对话框里还会再显示一遍）。 */
  writeBlockReason?: string | null

  /* ──「管理构建历史」MVP v1（隐藏 + 单条删除/回收站/撤销）新增的几个 prop ──────────── */
  /** 隐藏偏好读写（`hooks/usePrefs`）。 */
  prefsApi: PrefsApi
  /** 乐观删除标记（`hooks/useDeleteJob`）——渲染前过滤，不改 `jobs` 数组本身。 */
  deletedIds: Set<string>
  /** 「删除这条记录…」：确认框 + DELETE + 撤销 toast 的完整交互，来自 `useDeleteJob`。 */
  onDeleteJob: (job: Job) => void
  /** 打开「已隐藏的项目与目录」对话框。 */
  onOpenHidden: () => void
  /** 打开「回收站」对话框。 */
  onOpenTrash: () => void
}

export function Sidebar({
  jobs: rawJobs,
  phase,
  routeProject,
  selected,
  width,
  now,
  onSelect,
  onProject,
  ask,
  toast,
  refreshJobs,
  onNewBuild,
  usage,
  onCleanup,
  writesDisabled = false,
  writeBlockReason = null,
  prefsApi,
  deletedIds,
  onDeleteJob,
  onOpenHidden,
  onOpenTrash,
}: SidebarProps) {
  const { t, raw, locale } = useI18n()
  // 乐观删除：渲染前过滤掉刚删的那几条，不等 3 秒轮询追上来。
  const jobs = useMemo(() => (deletedIds.size ? rawJobs.filter((j) => !deletedIds.has(j.id)) : rawJobs), [rawJobs, deletedIds])
  const [query, setQuery] = useState('')
  const [filter, setFilter] = useState<SidebarFilter>('all')
  /**
   * 排序模式（设计稿 `:539` 的 state 初始化 + `:586` 的 setter）。
   * ⚠️ 读写都走 `lib/side-sort.ts`（两端共用同一份判据 + 同一个 localStorage 键），
   * 这里只负责在 state 与存储之间搬一次——**不要在组件里自己拼键名或自己兜默认值**。
   */
  const [sideSort, setSideSortState] = useState<SideSort>(readSideSort)
  const setSideSort = (m: SideSort) => {
    setSideSortState(m)
    writeSideSort(m)
  }
  const [openCwd, setOpenCwd] = useState<string | null>(null)
  const [revealAll, setRevealAll] = useState<string | null>(null)

  // 路由过滤（`/<project>`）先于搜索/筛选：它由 URL 决定，不是用户在本组件里点的。
  const inRoute = routeProject ? jobs.filter((j) => (j.project || UNKNOWN_PROJECT_LABEL) === routeProject) : jobs

  // ⚠️ chips 的计数算在**已按搜索过滤**的列表上（原型算在未搜索的全量上）：
  // 搜了 "acme-app" 之后 chip 还写着 30，点进去只有 3 条，用户会以为筛选坏了。
  const searched = inRoute.filter((j) => matchesQuery(j, query))
  const counts = filterCounts(searched, now)
  // 🔴 隐藏在「状态筛选」之后再过一遍：chips 计数（`counts`）**不**扣掉被隐藏的，
  // 与搜索计数同一口径——chip 上的数字回答的是"这个状态下总共有多少条"，不是"筛出来能看见多少条"。
  const visible = searched.filter((j) => matchesFilter(j, filter, now)).filter((j) => !isHiddenJob(j, prefsApi.prefs))

  /**
   * 目录分组（设计稿 `:582-585`）。
   *
   * 🔴 **判据全部来自 `lib/side-sort.ts`**（与移动端共用）：分桶、目录顺序、以及"平铺时所有
   * 目录挤进一个组"这件事都在那边。这里只做组件该做的两件事：目录内的 job 按 `startedAt`
   * 倒序（不依赖服务端顺序），以及把桶映射成要渲染的组。
   *
   * ⚠️ 传给 `orderedWorkspaces` 的是 `visible`（已按路由/搜索/筛选过滤）⇒
   * **没有可见记录的目录不会出现在平铺列表里**（裁定 C4：与 `visible` 的语义保持一致）。
   * ⚠️ **不要在这里重排目录**：`visible` 已是服务端给的"新→旧"，`orderedWorkspaces` 保持它
   * ——平铺模式要的"按该目录最近一条构建在列表里的位置"就是它。
   */
  const buckets = orderedWorkspaces(visible, (j) => j.cwd || UNKNOWN_CWD_LABEL)
  for (const b of buckets) b.jobs.sort((a, b2) => (b2.startedAt || 0) - (a.startedAt || 0))
  const groups = groupByProject(buckets, (j) => j.project || UNKNOWN_PROJECT_LABEL, sideSort, UNKNOWN_PROJECT_LABEL)
  const showHead = showsGroupHead(sideSort)

  // 选中的构建所在的卡片自动展开：否则"从总览点进来"时侧栏看不出自己在哪里。
  //
  // 🔴 用 `autoOpenedFor` 记住"已经为哪个选中项展开过"，而不是简单地把 `jobs` 放进依赖：
  // - 只依赖 `selected` 的话，挂载那一帧 `jobs` 还是空的（3 秒轮询才来），
  //   `jobs.find` 找不到 → 什么都不展开，**而深链进来恰恰就是"挂载时就有选中"**；
  // - 把 `jobs` 放进依赖又不记住的话，每次轮询都会把用户手动收起的卡片弹回来，
  //   看起来像"收起失灵"。
  const autoOpenedFor = useRef<string | null>(null)
  useEffect(() => {
    if (!selected || autoOpenedFor.current === selected) return
    const j = jobs.find((x) => x.id === selected)
    if (!j) return // jobs 还没到，等下一次
    autoOpenedFor.current = selected
    setOpenCwd(j.cwd || UNKNOWN_CWD_LABEL)
    setRevealAll(null)
  }, [selected, jobs])

  // ⚠️ 只有 `phase === 'ready'` 时这几个判据才作数：首帧 `jobs` 就是 `[]`，
  // 拿它当"确实没有"会让侧栏在真实有几百条记录的机器上说「还没有工作目录」
  //（daemon 拉不到时这句会一直挂着）。见 `useJobs.jobsPhase`。
  const isEmpty = phase === 'ready' && jobs.length === 0
  /** 全部隐藏（设计稿 §9.1 的空态）：**与搜索/筛选无关**——有记录、但全部命中隐藏名单。
   * 判在 `isEmpty` 之后、`noResults` 之前：两者会同时满足（`visible` 必然也是空的），
   * 这条要优先出现，否则用户看到的是「没有匹配的构建」这句不解释原因的话。 */
  const allHidden = phase === 'ready' && jobs.length > 0 && jobs.every((j) => isHiddenJob(j, prefsApi.prefs))
  const noResults = phase === 'ready' && jobs.length > 0 && !allHidden && visible.length === 0

  return (
    <aside
      id="sidebar"
      className="flex shrink-0 flex-col overflow-hidden border-r border-border bg-sidebar"
      style={{ width: `${width}px`, flexBasis: `${width}px` }}
    >
      <div className="flex shrink-0 flex-col gap-1.5 border-b border-border px-2.5 pt-2.5 pb-2">
        <div className="relative">
          <Search className="pointer-events-none absolute top-1/2 left-2 size-3.5 -translate-y-1/2 text-muted-foreground" />
          <input
            id="sidebar-search"
            type="search"
            value={query}
            onChange={(e) => setQuery(e.target.value)}
            placeholder={t('搜索项目 / 目录 / 命令')}
            // m8：输入框圆角设计稿是 8（shadcn 的 rounded-lg 是 10）
            className="h-7 w-full rounded-[8px] border border-input bg-background pr-2 pl-7 text-xs outline-none placeholder:text-muted-foreground focus-visible:border-ring"
          />
        </div>
        <div className="flex gap-1" role="group" aria-label={t('按状态筛选')}>
          {SIDEBAR_FILTERS.map((f) => {
            const on = filter === f
            return (
              <button
                key={f}
                type="button"
                data-filter={f}
                aria-pressed={on}
                onClick={() => setFilter(f)}
                className={[
                  // m16（visual-qa）：真实计数到三位数（117/0/37/79）时四个 chip 在 280px 里换行成
                  // “全 部 117”。⇒ 单行（`whitespace-nowrap` + `shrink-0`）、并把内边距与间距收一点。
                  'inline-flex h-[22px] shrink-0 cursor-pointer items-center gap-1 rounded-4xl border px-1.5 text-[11px] font-medium whitespace-nowrap transition-colors',
                  on
                    ? 'border-transparent bg-primary text-primary-foreground'
                    : 'border-border bg-background text-foreground hover:bg-accent',
                ].join(' ')}
              >
                {raw(SIDEBAR_FILTER_LABEL[f])}
                <span className="tabular-nums opacity-70">{counts[f]}</span>
              </button>
            )
          })}
        </div>

        {/* 排序切换（设计稿 `:90-96`）。两态与持久化都走 `lib/side-sort.ts`，
            与移动端**同一份判据**；这里只有尺寸是 PC 的（按钮 20px，移动端 22px）。 */}
        <div className="flex items-center gap-1.5 text-[11px] text-muted-foreground">
          <span className="shrink-0">排序</span>
          <div className="flex gap-0.5 rounded-[7px] bg-muted p-0.5" role="group" aria-label="工作目录排序">
            {SIDE_SORT_VALUES.map((m) => {
              const on = sideSort === m
              return (
                <button
                  key={m}
                  type="button"
                  id={`sidebar-sort-${m}`}
                  data-sidesort={m}
                  aria-pressed={on}
                  title={SIDE_SORT_TITLE[m]}
                  onClick={() => setSideSort(m)}
                  className={`h-[20px] cursor-pointer rounded-[5px] border-0 px-2 text-[11px] whitespace-nowrap ${segmentClass(on)}`}
                >
                  {SIDE_SORT_LABEL[m]}
                </button>
              )
            })}
          </div>
        </div>
      </div>

      {/* ⚠️ 这里**不用** radix ScrollArea：它的内层包裹是 `display: table` + `min-width:100%`，
          会按 **max-content** 撑宽 —— job 行的按钮实测被撑到 3388px（左栏只有 339px），
          内容溢出容器后被裁，肉眼看像"文字从左边被切掉了"。内容宽度必须受容器约束的地方
          就用原生 overflow。 */}
      <div className="scroll-thin min-h-0 flex-1 overflow-y-auto px-2 pt-1 pb-2">
        {phase !== 'ready' ? (
          <div
            id="sidebar-list-pending"
            className="mx-1 my-2 rounded-lg border border-dashed border-border px-3 py-4 text-xs leading-relaxed text-muted-foreground"
          >
            <div className="font-semibold text-foreground">
              {phase === 'unreachable' ? t('读不到构建记录') : t('正在读取构建记录…')}
            </div>
            <div className="mt-1">
              {phase === 'unreachable' ? t('list.unreachableHint') : t('正在读构建记录……')}
            </div>
          </div>
        ) : null}

        {isEmpty ? (
          <div className="mx-1 my-2 rounded-lg border border-dashed border-border px-3 py-4 text-xs leading-relaxed text-muted-foreground">
            <div className="font-semibold text-foreground">{t('还没有工作目录')}</div>
            <div className="mt-1">{t('在任意工程目录跑一次 forge，这里就会出现该目录的卡片。')}</div>
          </div>
        ) : null}

        {allHidden ? (
          <div id="sidebar-all-hidden" className="px-4 py-10 text-center text-xs leading-relaxed text-muted-foreground">
            所有目录都被隐藏了
            <br />
            <button type="button" onClick={onOpenHidden} className="mt-1.5 cursor-pointer border-0 bg-transparent p-0 text-primary">
              管理已隐藏 →
            </button>
          </div>
        ) : noResults ? (
          <div id="sidebar-no-results" className="px-4 py-10 text-center text-xs text-muted-foreground">
            {t('没有匹配的构建')}
          </div>
        ) : null}

        {/* 🔴 **这里原来有一行「← 全部项目」**（只在按项目过滤时出现）。
            visual-qa Q2 指出设计稿里没有它 ⇒ 已删（2026-09-12）。
            删掉不会把用户困住：退出项目过滤的出口是页头的「总览」（`#go-overview` → `/`），
            那是**位置固定**的一处；而这一行只在过滤态出现，反而像"侧栏自己长出来的一条记录"。
            ⚠️ 删它与 `onAllProjects` 这个 prop 是**同一件事**：prop 已一并去掉，
            免得留一个没人用的入口等下一次被重新接上。 */}

        {groups.map((g) => (
          /* 恒在的组容器锚点：值取**模式标识**，不是组键——平铺模式下 `g.project` 是合成键
             `__recent`，把它写进 DOM 会让断言/截图读到一条**不存在的项目**（移动端
             `HomeLists.tsx` 的 `data-m-group` 是同一个形状，两端的口径必须一致）。

             ⚠️ 与 `data-project` 的分工（2026-09-14 team-lead 裁定 (b)）：
             - `data-group` **恒在**（两个模式都有）⇒"侧栏有没有项目/目录分组"这类断言用它；
               照 `data-project` 写，在**默认（平铺）模式**下恒为 0，而那个 0 看起来完全像
               "侧栏没渲染"（§㉟ 同族：在错误的地方找不到 = 真的不存在）。
             - `data-project` **只在分组模式存在**：平铺模式没有"项目"这回事，
               它的缺席是**语义正确的**（不是漏渲染）。 */
          <div key={g.project} data-group={sideSort}>
            {showHead ? (
            /* 组头吸顶：滚动时始终知道在看哪个项目。
                外层 div 背 sticky/padding；内层 **button**（点击 = 只看这个项目）——
                设计稿画的是纯文本，但"点项目名过滤"是既有行为、E2E 也按 `.group-project` 点它，
                所以把它保留为独立可点击元素，「⋯」菜单是它的**兄弟**（不是嵌进同一个 button
                ——两个可交互元素叠在一起点击会互相抢，见 `HistoryMenuTrigger` 的注释）。 */
            <div className="sticky top-0 z-1 flex items-center gap-1 rounded-md bg-sidebar px-1 py-1">
              <button
                type="button"
                data-project={g.project}
                className="group-project flex min-w-0 flex-1 cursor-pointer items-center gap-1.5 border-0 bg-transparent p-0 text-left text-[11px] font-semibold tracking-[.04em] text-muted-foreground transition-colors hover:text-foreground"
                title={locale === 'en-US' ? `Show only builds for ${g.project}` : `只看 ${g.project} 的构建`}
                onClick={() => onProject(g.project)}
              >
                <span className="min-w-0 truncate">{g.project}</span>
                <span className="ml-auto shrink-0 tabular-nums opacity-70">{g.buckets.length}</span>
              </button>
              {g.project !== UNKNOWN_PROJECT_LABEL ? (
                <HistoryMenuTrigger label="管理此项目">
                  <DropdownMenuItem onSelect={() => prefsApi.hideProject(g.project)}>
                    <EyeOff /> 隐藏此项目
                  </DropdownMenuItem>
                </HistoryMenuTrigger>
              ) : null}
            </div>
            ) : null}

            {g.buckets.map((b) => (
              <WorkspaceCard
                key={b.key}
                cwd={b.key}
                list={b.jobs}
                showProject={showsProjectLine(sideSort)}
                selected={selected}
                now={now}
                open={openCwd === b.key}
                revealAll={revealAll === b.key}
                onToggle={() => {
                  setOpenCwd((cur) => (cur === b.key ? null : b.key))
                  setRevealAll(null)
                }}
                onRevealAll={() => setRevealAll(b.key)}
                onSelect={onSelect}
                onNewBuild={onNewBuild ? () => onNewBuild(b.key) : undefined}
                ask={ask}
                toast={toast}
                refreshJobs={refreshJobs}
                writesDisabled={writesDisabled}
                writeBlockReason={writeBlockReason}
                prefsApi={prefsApi}
                onDeleteJob={onDeleteJob}
              />
            ))}
          </div>
        ))}
      </div>

      {/* 底栏。**数字全部来自服务端**：
          - 条数来自 `/api/jobs`；
          - 字节占用与三条上限来自 `GET /api/history/usage`（阶段 2B 的新接口）。
          🔴 拿不到 usage 时**只显示条数、不显示 0**——"占用 0"与"没查到"在界面上长得一样，
          而前者会让用户以为不需要清理。上限也不在前端写常量：两份迟早分叉，
          分叉的表现是「页面说还能放，实际已经被回收了」。 */}
      {/* 🔴 真机走查发现的缺陷：加了「已隐藏 N」+「回收站」之后，默认 280px 宽度下单行
          `flex` 塞不下四样东西，文字被挤到逐字换行（"5" 和 "条" 断成两行，"已隐藏" 和 "1"
          也断开）——比原来"只有清理按钮"时多出的两样东西超过了单行的物理宽度。
          改成两行：上一行是纯展示信息（历史占用 + 已隐藏入口），下一行是操作按钮。 */}
      <div className="flex shrink-0 flex-col gap-1 border-t border-border px-3 py-2 text-[11px] text-muted-foreground">
        <div className="flex items-center gap-2">
          <span
            id="sidebar-usage"
            className="whitespace-nowrap"
            title={
              usage
                ? locale === 'en-US' ? `Auto cleanup limit ${fmtBytes(usage.limitBytes)} / ${usage.limitJobs} records / ${usage.limitDays} days` : `自动回收上限 ${fmtBytes(usage.limitBytes)} / ${usage.limitJobs} 条 / ${usage.limitDays} 天`
                : locale === 'en-US' ? 'Auto cleanup limit: 1GB / 50 records / 7 days' : '自动回收上限：1GB / 50 条 / 7 天'
            }
          >
            {t('历史')} {usage ? <><b className="font-mono font-medium text-foreground">{fmtBytes(usage.totalBytes)}</b> · </> : null}
            <b className="font-mono font-medium text-foreground">{jobs.length}</b> {t('条')}
          </span>
          {/* 「已隐藏 N」常驻快捷入口（设计稿 §9.2 侧栏底栏一节）：只在真有隐藏项时出现。
              ⚠️ 判据与那个 N 都走 `hiddenCount`（与移动端同一个数）——手写一遍
              `hiddenProjects.length + hiddenCwds.length` 会让"写着 2、点进去只有 1 条"
              成为可能，而它看起来只是个数不对。 */}
          {hiddenCount(prefsApi.prefs) > 0 ? (
            <button
              type="button"
              id="sidebar-hidden-count"
              onClick={onOpenHidden}
              title="查看/恢复已隐藏的项目与目录"
              className="flex shrink-0 cursor-pointer items-center gap-1 border-0 bg-transparent p-0 text-[11px] whitespace-nowrap text-muted-foreground hover:text-foreground"
            >
              <EyeOff className="size-3" />
              已隐藏 {hiddenCount(prefsApi.prefs)}
            </button>
          ) : null}
        </div>
        <div className="flex items-center gap-1.5">
          <Button
            type="button"
            variant="outline"
            size="sm"
            id="cleanup-btn"
            disabled={!onCleanup || writesDisabled}
            title={writesDisabled ? (writeBlockReason ? raw(writeBlockReason) : t('现在不能清理')) : onCleanup ? t('只删 build.log 正文，记录仍在左栏') : t('尚未开放')}
            onClick={onCleanup}
            className="ml-auto h-[22px] px-2 text-[11px]"
          >
            {t('清理')}
          </Button>
          {/* 「回收站」入口——单独一个按钮（不并进「清理」旁边那个 dropdown）：
              `#cleanup-btn` 是既有的、有回归测试钉住 disabled/title 的直接可点元素，
              合进 DropdownMenuContent 会让它只在菜单展开时才存在于 DOM，改变既有测试的前提。 */}
          <Button type="button" variant="outline" size="sm" id="trash-btn" onClick={onOpenTrash} className="h-[22px] px-2 text-[11px]">
            回收站
          </Button>
        </div>
      </div>
    </aside>
  )
}

/** 一张工作目录卡：趋势条 + 成功率 + 平均耗时 + 最后一行摘要；展开是最近几条构建。 */
function WorkspaceCard({
  cwd,
  list,
  showProject,
  selected,
  now,
  open,
  revealAll,
  onToggle,
  onRevealAll,
  onSelect,
  onNewBuild,
  ask,
  toast,
  refreshJobs,
  writesDisabled,
  writeBlockReason,
  prefsApi,
  onDeleteJob,
}: {
  cwd: string
  list: Job[]
  /**
   * 平铺模式下行内显示**所属项目名**（设计稿 `:111`：`font-size:10px; color:var(--muted-foreground)`）。
   * ⚠️ 组模式下为 false：那时项目名就在头顶的组头上，再写一遍是重复（设计稿 `showProject: byRecent`）。
   */
  showProject: boolean
  selected: string | null
  now: number
  open: boolean
  revealAll: boolean
  onToggle: () => void
  onRevealAll: () => void
  onSelect: (id: string) => void
  onNewBuild?: () => void
  ask: Confirm['ask']
  toast: (t: string, k?: 'info' | 'error') => void
  refreshJobs: () => void
  writesDisabled: boolean
  writeBlockReason: string | null
  prefsApi: PrefsApi
  onDeleteJob: (job: Job) => void
}) {
  const { t, raw, locale } = useI18n()
  const copy = useCopy()
  const src = pickRerunSource(list)
  const folder = cwd.replace(/\/+$/, '').split('/').pop() || cwd
  /** 平铺模式那行小字用的项目名（与分组同源：`list` 里的 job 带 `project`）。 */
  const projectTitle = list[0]?.project || UNKNOWN_PROJECT_LABEL
  const stats = workspaceStats(list)
  const last = list[0]
  const lastVis = last ? jobVisual(last, now) : null
  const shown = revealAll ? list : list.slice(0, SIDEBAR_RECENT)
  const hidden = list.length - shown.length

  // 「最后一行摘要」= 状态文案 · 命令摘要 · 时间（全部来自 meta，不看事件流）。
  const lastLine = last
    ? [lastVis?.label ?? '', (fmtRemoteCommand(last.command) || last.id).slice(0, 60), fmtTime(last.startedAt)]
        .filter(Boolean)
        .join(' · ')
    : ''

  return (
    <div
      className={[
        'group-cwd-card mb-1 shrink-0 overflow-hidden rounded-[10px] bg-card ring-1 transition-colors',
        open ? 'ring-ring' : 'ring-foreground/10 hover:ring-ring/40',
      ].join(' ')}
      data-cwd={cwd}
    >
      {/* 🔴 从 `<button>` 改成 `<div role="button">`：「⋯」菜单必须是它的**内部子元素**才能
          出现在同一行（视觉紧挨着状态点），而 `<button>` 不能嵌套 `<button>`（HTML 语义非法，
          浏览器行为也不确定）。`data-cwd-toggle`/`onClick` 原样保留——测试用属性选择器 +
          `dispatchEvent` 点击，不关心标签名，这条切换对既有用例是透明的。 */}
      <div
        data-cwd-toggle={cwd}
        onClick={onToggle}
        onKeyDown={(e) => {
          // 🔴 先挡住"事件不是来自这块卡本身"的情况（2026-09-15 复核打回）：
          // keydown 冒泡，焦点停在卡内那个「⋯」触发器上按 Enter/Space 时事件会走到这里，
          // 于是"打开菜单"会**连带把这张卡折叠/展开**。守卫加在**外层**（内层是 radix 的
          // `DropdownMenuTrigger`，它在 keydown 上只 `preventDefault`、**不** `stopPropagation`
          // ——实测 grep `node_modules/@radix-ui/react-menu*` 零命中），
          // 这样将来卡内再加控件不用逐个记得补 stopPropagation。
          if (e.target !== e.currentTarget) return
          if (e.key === 'Enter' || e.key === ' ') {
            e.preventDefault()
            onToggle()
          }
        }}
        role="button"
        tabIndex={0}
        aria-expanded={open}
        title={cwd}
        className="block w-full cursor-pointer px-2.5 pt-2.5 pb-2 text-left"
      >
        {/* 平铺模式：目录名上方先给一行**所属项目名**（设计稿 `:111`，10px muted）。
            组模式下不渲染——那时项目名在头顶的组头上，再写一遍是重复。 */}
        {showProject ? (
          <div
            data-cwd-project={cwd}
            title={projectTitle}
            className="mb-[3px] truncate text-[10px] text-muted-foreground"
          >
            {projectTitle}
          </div>
        ) : null}
        <div className="flex items-center gap-1.5">
          {/* 🔴 这里原来有一个文件夹图标（`FolderGit2`）。visual-qa Q1 指出设计稿没有它
              ⇒ 已删（2026-09-12）。删它是**信息密度**上的取舍：那一行已经用等宽字体
              区分了目录名，图标没带来额外信息，却把最长的目录名挤窄了 18px。
              组件里不再 import 它——留一个没人用的 import 会被 lint 抓，也会让下一个人
              以为"图标还在某处"。 */}
          <span className="cwd-folder min-w-0 truncate font-mono text-[13px] font-semibold">{folder}</span>
          {lastVis ? <span className={`${lastVis.dotClass} ml-auto`} data-status={last ? statusOf(last) : undefined} /> : null}
          <HistoryMenuTrigger label="管理此目录">
            <DropdownMenuItem onSelect={() => prefsApi.hideCwd(cwd)}>
              <EyeOff /> 隐藏此目录
            </DropdownMenuItem>
            <DropdownMenuItem onSelect={() => void copy.copy(cwd, { flash: '已复制路径', ok: '已复制路径', fail: '复制失败' }, toast)}>
              <Copy /> 复制路径
            </DropdownMenuItem>
          </HistoryMenuTrigger>
        </div>
        <div className="mt-2 flex items-center gap-[3px]">
          {stats.trend.map((cell, i) => (
            // 趋势条：最近 TREND_SIZE 次**已有结论**的构建，新的在前。格数不足时不补齐
            // （补灰格会被读成"那几次是灰的"，而事实是"还没有那么多次"）。
            // `data-trend` 是**与配色无关**的钩子：断言"这一格是成功"时用它，
            // 不要嗅 class（配色是设计稿的事，换配色不该让测试红）。
            <span key={i} data-trend={cell} className={`h-1.5 max-w-[14px] flex-1 rounded-[2px] ${TREND_CLASS[cell]}`} />
          ))}
          <span className="ml-auto shrink-0 text-[10px] whitespace-nowrap text-muted-foreground tabular-nums">
            {stats.successRate == null ? '—' : `${Math.round(stats.successRate * 100)}%`}
            {' · '}
            {stats.avgDurationMs == null ? '—' : fmtDuration(stats.avgDurationMs)}
          </span>
        </div>
        <div className="mt-1.5 truncate text-[11px] text-muted-foreground">{lastLine}</div>
      </div>

      {open ? (
        <div className="border-t border-border px-1.5 pt-1 pb-1.5">
          {shown.map((j) => (
            <JobRow key={j.id} job={j} now={now} selected={j.id === selected} onSelect={onSelect} toast={toast} onDeleteJob={onDeleteJob} />
          ))}
          {hidden > 0 ? (
            <button
              type="button"
              onClick={onRevealAll}
              className="w-full cursor-pointer rounded-md px-1.5 py-1 text-left text-[11px] text-muted-foreground transition-colors hover:bg-accent"
            >
              {locale === 'en-US' ? `${hidden} more records` : `还有 ${hidden} 条`}
            </button>
          ) : null}
          <div className="flex gap-1 px-0.5 pt-1">
            {src ? (
              <GroupBuildButton
                src={src}
                cwd={cwd}
                ask={ask}
                toast={toast}
                refreshJobs={refreshJobs}
                blocked={writesDisabled}
                blockReason={writeBlockReason}
                className="h-6 flex-1 justify-center border border-border bg-background px-1.5 text-[11px]"
              />
            ) : (
              // 没有可重跑的命令（该目录的记录都缺 command）时**不留空位也不禁用提示**：
              // 直接把这一格画成禁用态并说明原因，比"按钮凭空消失"更少歧义。
              <Button
                type="button"
                variant="outline"
                size="sm"
                disabled
                title={t('这个目录还没有带命令的构建记录')}
                className="h-6 flex-1 justify-center px-1.5 text-[11px]"
              >
                <RotateCw className="size-3" />
                {t('上次命令')}
              </Button>
            )}
            <Button
              type="button"
              variant="default"
              size="sm"
              id="new-build-sidebar"
              disabled={!onNewBuild || writesDisabled}
              title={writesDisabled ? (writeBlockReason ? raw(writeBlockReason) : t('现在不能发起构建')) : onNewBuild ? t('在这个目录发起构建') : t('尚未开放')}
              onClick={onNewBuild}
              className="h-6 flex-1 justify-center px-1.5 text-[11px]"
            >
              <Play className="size-3" />
              {t('新构建')}
            </Button>
          </div>
        </div>
      ) : null}
    </div>
  )
}

function JobRow({
  job,
  now,
  selected,
  onSelect,
  toast,
  onDeleteJob,
}: {
  job: Job
  now: number
  selected: boolean
  onSelect: (id: string) => void
  toast: (t: string, k?: 'info' | 'error') => void
  onDeleteJob: (job: Job) => void
}) {
  const { raw } = useI18n()
  const vis = jobVisual(job, now)
  const copy = useCopy()
  // 🔴 用 `fmtRemoteCommand`，**不要 `slice(1)`**：`meta.command` 从不含 `forge`，
  // 切掉第一个词会把 `./gradlew` 吃掉（真实缺陷，见 lib/format.ts 的注释）。
  const task = fmtRemoteCommand(job.command) || job.id
  // 🔴 只有**终态**才允许删除——与后端 `is_terminal_status` 同一口径（`TERMINAL` 常量，
  // 两套判据并存正是本仓库反复踩过的坑）。乐观插入的行（`job.optimistic`）id 是前端临时
  // 生成的 `local_N`，还没有对应的服务端记录，删除对它没有意义。
  const canDelete = !job.optimistic && TERMINAL.has(statusOf(job))
  return (
    // 🔴 从 `<button>` 改成 `<div role="button">`（原因同 `WorkspaceCard` 的注释）：
    // 「⋯」菜单要能和记录内容在同一行，且必须是真实嵌套的子元素才能 `stopPropagation`。
    <div
      data-id={job.id}
      title={job.id}
      // 🔴 `data-optimistic` 是**与其它一切无关**的钩子：用来判断"这行是不是前端
      // 乐观插入、还没被服务端记录取代"。没有它的话，"本地那行还在"与"已经被取代"
      // 在 DOM 上无法区分（服务端那行长得一模一样），断言会假绿。
      data-optimistic={job.optimistic ? 'true' : undefined}
      onClick={() => onSelect(job.id)}
      onKeyDown={(e) => {
        // 🔴 同 `WorkspaceCard`：守卫必须在外层，否则焦点停在行内「⋯」上按 Enter/Space
        // 会**连带把这一行选中**（keydown 冒泡，而「⋯」的 keydown 不 stopPropagation）。
        if (e.target !== e.currentTarget) return
        if (e.key === 'Enter' || e.key === ' ') {
          e.preventDefault()
          onSelect(job.id)
        }
      }}
      role="button"
      tabIndex={0}
      className={[
        // `job` / `active` 是**语义钩子**（页面级测试与 E2E 都读它），样式由后面的工具类给
        'job mb-0.5 flex w-full cursor-pointer items-center gap-2 rounded-md border border-transparent px-1.5 py-1 text-left text-xs transition-colors',
        selected ? 'active border-ring bg-accent text-accent-foreground shadow-sm' : 'hover:border-border hover:bg-accent/60',
      ].join(' ')}
    >
      <span className={`${vis.dotClass} size-1.5!`} data-status={statusOf(job)} />
      <span className="task flex min-w-0 flex-1 items-center gap-1.5">
        {job.pending ? (
          // 🔴 文案取 `vis.label`，**不在这里另写一份**：`statusVisual` 对
          // 「pending 且还没有状态」给「提交中」、对「pending 且失败」给「提交失败」。
          // 手写一份的结果是同一个状态在两处叫两个名字（这里曾经写的是「进行中」，
          // 而 statusVisual 给的是「提交中」——用户看到的是前者，规则却是后者）。
          <Badge
            variant={vis.tone === 'failed' ? 'destructive' : 'secondary'}
            className="pill h-4 px-1 text-[10px]"
          >
            {raw(vis.label)}
          </Badge>
        ) : null}
        {/* 🔴 判据是 `jobVisual(…).stale` 这个**字段**，不是 `label === '疑似中断'` 那句文案。
            拿文案当布尔的话，改一次文案就会让这块徽标**静默消失**——界面只是"这次没显示"，
            不会有任何东西报错（2026-09-11 审阅 F2，`StatusVisual` 因此加了 `stale` 字段）。
            文案本身也取自 `label`，不在这里另写一遍。 */}
        {vis.stale ? (
          <Badge data-stale-badge variant="outline" className="pill h-4 border-warn-bd px-1 text-[10px] text-warn">
            {raw(vis.label)}
          </Badge>
        ) : null}
        <span className="min-w-0 flex-1 truncate font-mono text-[11px]">{task}</span>
      </span>
      <span className="time shrink-0 text-[10px] text-muted-foreground tabular-nums">{fmtTime(job.startedAt)}</span>
      {!job.optimistic ? (
        <HistoryMenuTrigger label="更多" size="row">
          <DropdownMenuItem onSelect={() => void copy.copy(job.id, { flash: '已复制 jobId', ok: '已复制 jobId', fail: '复制失败' }, toast)}>
            <Copy /> 复制 jobId
          </DropdownMenuItem>
          <DropdownMenuItem
            variant="destructive"
            disabled={!canDelete}
            title={canDelete ? undefined : '还在进行中，先取消再删'}
            onSelect={() => onDeleteJob(job)}
          >
            <Trash2 /> 删除这条记录…
          </DropdownMenuItem>
        </HistoryMenuTrigger>
      ) : null}
    </div>
  )
}
