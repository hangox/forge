/**
 * M3 · 首页列表：项目 / 工作目录 / 「最近」（14 号 §4.3；验收基线 §5.3）。
 *
 * ## 它只负责渲染，不持有状态
 * ⚠️ 第二轮起**「目录过滤」这个概念整条删掉了**：点目录行 = 进工作目录页（设计稿 `:362`
 * 的 `pick`），「最近」恒为全量（原文是「过滤由外壳/M11 持有、『最近』是过滤后的结果」，
 * 见 git 历史）。所以这里没有任何 `useState`——`projects` 也从不随任何筛选收窄
 * （设计稿里项目卡本身不动，§5.3 末句）。
 *
 * ## 🔴 Q4：趋势条 6 格，但卡上不得出现「10」这个分母
 * 趋势条与成功率**必须同源**（13 号 §5.1）——`stats` 是 `workspaceStats(该目录的 jobs)`
 * 的整份结论，那批最多 `TREND_SIZE = 10` 条。渲染时取**最近 6 格**（§七 Q4），
 * 成功率仍按那 10 条算。
 * ⚠️ **分母（`stats.concluded`）一个字都不能出现在界面上**：格子数是 6、百分比的分母是 10，
 * 两个数字同时出现时用户会拿它们互相验算，而它们本来就不同批——**这种自相矛盾不报任何错**，
 * 只会让人怀疑数据。⇒ 本文件里没有任何一处渲染 `concluded`（唯一读它的地方是下面那条注释）。
 *
 * ## 趋势条格数不足 6 时**不补齐**
 * 与 PC 侧（`components/Sidebar.tsx`）同一条口径：补灰格会被读成「那几次是灰的」，
 * 而事实是「还没有那么多次」。所以格数是 `min(trend.length, 6)`——
 * ⚠️ **≥6 条时恒为 6**（Q4 要证的是这个），而不是把 10 格画满。
 *
 * ## 稳定属性（visual-qa / 页面级测试的锚点；契约见 `mobile/contracts.ts` 文件头三条规则）
 * | 属性 | 落在哪 | 说明 |
 * |---|---|---|
 * | `data-m-trend` | 趋势条**容器** | 容器的子元素 = 趋势格，格数 `min(n, 6)`（Q4：有 6 条以上时正好 6） |
 * | `data-trend="ok\|failed\|warn"` | 每一格 | 与配色无关的语义钩子，**逐字沿用 PC 侧**（别嗅 class） |
 * | `data-m-ws-stat` | 工作目录行的「成功率 · 平均耗时」 | 🔴 这一格里**不得**出现条数/分母文案 |
 * | `data-m-row="ws"` / `"recent"` | 两类列表行（都是 `<button>`） | 同类多个 ⇒ 用 `data-*` 不用 `id`（规则 ②） |
 * | `data-state` | 两类行的行首状态点 | 值为规范化状态（规则 ③），**不要靠颜色断言** |
 * | `data-m-folder` | 目录行 | 断言「点了哪个目录」 |
 * | `data-m-row="ws"` 行内的 `[data-m-ws-menu]` | 目录行的「⋯」 | 打开底部菜单（隐藏此目录） |
 * | `[data-m-entry="hidden"｜"trash"]` | 底部两个入口 | 「已隐藏的项目与目录」/「回收站」 |
 * | `data-m-group` | **项目卡容器**（平铺与分组两个模式都有） | 值 = 模式标识 `recent` / `project`（**不是**组键）。🔴 这是"首页有没有项目/目录卡"这类断言该用的**恒在**锚点——见下面那条说明 |
 * | `data-m-project` / `data-m-job` | 项目卡 / 最近行 | ⚠️ `data-m-project` **只在分组模式存在**：平铺模式没有"项目"这个概念，那条卡不是项目卡。要判"卡片在不在"用 `data-m-group` |
 *
 * 🔴 **为什么 `data-m-group` 与 `data-m-project` 是两个属性（2026-09-14 team-lead 裁定 (b)）**：
 * 平铺模式下这张卡的组键是**合成键** `__recent`，它**不是项目名**——写成 `data-m-project="__recent"`
 * 会让断言/截图里出现一条**不存在的项目**。但反过来只留条件渲染也不够：那样"首页有项目卡"
 * 这类断言在**默认（平铺）模式**下恒为 0，而它红得**看起来完全像 M3 没渲染**（§㊟ 同族：
 * 在错误的地方找不到 = 真的不存在）。⇒ 两个诉求拆成两个属性：**容器恒在（`data-m-group`，
 * 值为模式名）、项目名只在真有项目时才有（`data-m-project`，缺席是语义正确的）**。
 *
 * ⚠️ 这份清单只在**本文件**登记：契约文件现在由 M0 独占（本模块不改任何其它文件），
 * 集成时若需要统一收口，把它搬进 `contracts.ts` 的文件头即可（那里已有登记规则）。
 */

import { ChevronRight, EyeOff, MoreHorizontal, Trash2 } from 'lucide-react'
import { fmtDayTime, fmtDuration, fmtRemoteCommand } from '@/lib/format'
import { TERMINAL, statusOf, type StatusVisual, type TrendCell, type WorkspaceStats } from '@/lib/status'
import type { Job } from '@/lib/types'
import { segmentClass, SIDE_SORT_LABEL, SIDE_SORT_TITLE, SIDE_SORT_VALUES, type SideSort } from '@/lib/side-sort'
import type { HomeListsMProps, ProjectGroup, RecentRow, WsRow } from './contracts'
import { useI18n } from '@/i18n-react'

/** 趋势条**渲染**格数（§七 Q4：同一批里的最近 6 格）。注意它 ≠ `TREND_SIZE`（10，那批的大小）。 */
const TREND_SHOWN = 6

/** 趋势条一格的配色。与 PC 侧 `Sidebar.tsx` 的 `TREND_CLASS` 逐字同源（同一份设计稿语义）。 */
const TREND_CLASS: Record<TrendCell, string> = {
  ok: 'bg-ok',
  failed: 'bg-destructive',
  warn: 'bg-warn',
}

/** 目录名 = `cwd` 的 basename（口径见 `contracts.ts` 文件头「一条口径」）。 */
function folderOf(job: Job): string {
  return (job.cwd || '').replace(/\/+$/, '').split('/').pop() || '—'
}

/**
 * 「最近」行的命令：**去掉 `./gradlew ` 这类前缀**（§5.3；设计稿的 `cmdShort` 就是
 * `cmd.replace('./gradlew ','')`）。
 *
 * ⚠️ 先走 `fmtRemoteCommand` 再切前缀，**不要 `slice(1)`**：`meta.command` 从不含
 * `forge`（真相源 `file_sink.rs`），切第一个词会把 `./gradlew` 整个吃掉
 * ——`lib/format.ts` 的注释记过这条真实缺陷。
 * 前缀只切**行首**那一处（设计稿那个 `replace` 没锚定，但命令本来就不以 `./gradlew` 结尾）。
 * 切完一个字不剩（命令缺失）时退化成 jobId，同 PC 侧 `JobRow`。
 */
export function cmdShort(job: Job): string {
  return (fmtRemoteCommand(job.command) || job.id).replace(/^\.\/gradlew\s+/, '')
}

/**
 * 「最近」行右侧那个时长。终态取 `finishedAt − startedAt`；**还在跑**的取 `now − startedAt`
 * 并缀一个「 …」（设计稿 `dur` 的 live 分支），表示"还在涨"。
 *
 * ⚠️ `pending` 记录（提交阶段就失败的本地记录）**不算 live**：它永远不会有 `finishedAt`，
 * 按 live 算会得到一个一直往上跳的假时长。
 * 拿不到起点/终点时给 `fmtDuration` 的 `—`，**不用 0 冒充**（契约的口径：不知道就空着）。
 */
export function durOf(job: Job, now: number): string {
  const started = job.startedAt ?? null
  const finished = job.finishedAt ?? null
  if (started == null) return fmtDuration(null)
  if (finished != null) return fmtDuration(finished - started)
  const live = !job.pending && !TERMINAL.has(statusOf(job))
  return live ? `${fmtDuration(Math.max(0, now - started))} …` : fmtDuration(null)
}

/**
 * 成功率 / 平均耗时两段文案（列表行右侧与 **ws 详情页顶部**共用同一份结论）。
 *
 * 成功率按那整批算（Q4）——`null` 表示"这批里一条结论都没有"，用 `—`，
 * **不要写 0%**（0% 会被读成"全挂了"）。平均耗时同理，拿不到就给 `—` 而不是 `0s`。
 */
export function statLine(stats: WorkspaceStats): { rate: string; avg: string } {
  return {
    rate: stats.successRate == null ? '—' : `${Math.round(stats.successRate * 100)}%`,
    avg: stats.avgDurationMs == null ? '—' : fmtDuration(stats.avgDurationMs),
  }
}

/**
 * 右侧「状态 · 时间」（列表行与 **ws 详情页的记录行**共用同一份结论）。
 * 一条记录都没有时给「无记录」（设计稿同款），不编一个状态出来。
 */
export function stateTimeLine(
  lastAt: number | null,
  visual: StatusVisual,
  now: number,
  /** 「原始文案 → 当前 locale」；默认恒等 ⇒ 不传的调用方行为**逐字不变**。 */
  tr: (value: string) => string = (value) => value,
): string {
  return lastAt == null ? tr('无记录') : `${tr(visual.label)} · ${fmtDayTime(lastAt, now)}`
}

/** 段标题（设计稿那两条 6px 缩进的小标题 + 右侧 mono 计数）。 */
function SectionLabel({ text, right, id }: { text: string; right: string; id?: string }) {
  const { raw } = useI18n()
  return (
    <div id={id} className="flex items-center px-0.5 pt-1.5 text-[11px] font-semibold tracking-[.04em] text-muted-foreground">
      {raw(text)}
      <span className="ml-auto font-mono font-normal">{right}</span>
    </div>
  )
}

/** 一张项目卡：卡头「项目名 + N 条」，下面是它的工作目录行。 */
function ProjectCard({
  group,
  mode,
  now,
  onPickWs,
  onOpenWsMenu,
}: {
  group: ProjectGroup
  /** 当前排序模式——**只用来填 `data-m-group` 的值**（判据都在 `lib/side-sort.ts`）。 */
  mode: SideSort
  now: number
  onPickWs: (folder: string) => void
  onOpenWsMenu: (row: WsRow) => void
}) {
  const { t, raw } = useI18n()
  return (
    <div
      // 恒在的容器锚点：值取**模式标识**，不是组键——把合成键 `__recent` 搬到这个属性上，
      // 只是把"一条不存在的项目"从截图挪到断言里（同一个病换个位置）。
      // ⚠️ 平铺模式的组键是**合成键**（`FLAT_GROUP_KEY = '__recent'`）⇒ 那不是项目名，
      // 不该出现在 DOM 里：断言/截图里读到 `__recent` 会像一条真项目，而它只是个内部标记。
      // ⇒ 它**只在分组模式存在**；"这张卡在不在"请用 `data-m-group`（恒在）。
      data-m-group={mode}
      data-m-project={group.showHead ? group.project : undefined}
      className="overflow-hidden rounded-[14px] bg-card ring-1 ring-foreground/10"
    >
      {group.showHead ? (
      <div className="flex items-center gap-2 px-3.5 pt-2.5 pb-1.5 text-xs font-semibold">
        <span title={group.project} className="min-w-0 truncate">
          {group.project}
        </span>
        {/* 「N 条」= 该项目的**构建条数**（不是目录数，契约里写明了）。 */}
        <span className="ml-auto shrink-0 font-mono text-[11px] font-normal whitespace-nowrap text-muted-foreground">
          {group.count} {t('条')}
        </span>
      </div>
      ) : null}
      {group.rows.map((row) => (
        <WsRowItem key={row.folder} row={row} now={now} onPickWs={onPickWs} onOpenMenu={onOpenWsMenu} />
      ))}
    </div>
  )
}

/** 一个工作目录行（§5.3：≥56px，状态点 8px + 目录名 + 趋势条 6 格 + 成功率·平均耗时 + 右侧状态·时间 + chevron）。 */
function WsRowItem({
  row,
  now,
  onPickWs,
  onOpenMenu,
}: {
  row: WsRow
  now: number
  onPickWs: (folder: string) => void
  onOpenMenu: (row: WsRow) => void
}) {
  const { t, raw } = useI18n()
  // 取最近 TREND_SHOWN 格；不足就少画几格（理由见文件头「格数不足 6 时**不补齐**」）。
  const cells = row.stats.trend.slice(0, TREND_SHOWN)
  // 成功率/平均耗时的拼法抽到 `statLine`（ws 详情页顶部用同一份，§67）——
  // 这里曾经是内联的两行，与 `components/Sidebar.tsx:549` 已经是一份重复。
  const { rate, avg } = statLine(row.stats)
  // 右侧「状态 · 时间」——拼法抽到 `stateTimeLine`，ws 页与这里**用同一个结论**
  // （team-lead 2026-09-14 裁定 (i)：先照"已经做对的那一处"导出，别发明第二种形态，§67）。
  // 🔴 第四参是本地化用的「原始文案 → 当前 locale」函数（`raw`）：这一行的「无记录」与状态
  // 标签必须跟着 locale 走。helper 的默认值是恒等函数 ⇒ ws 页那边不传也保持原样。
  const lastLine = stateTimeLine(row.lastAt, row.visual, now, raw)

  return (
    // 🔴 从 `<button>` 改成 `<div role="button">`（2026-09-15，「管理构建历史」移动端一轮）：
    // 与 PC 侧 `components/Sidebar.tsx` 的 `WorkspaceCard`/`JobRow` 是**同一次改造**
    // （照那两处的写法抄，不发明第二种形态，§67）。理由也一样：「⋯」触发器必须是它的
    // **真实子元素**才能 `stopPropagation`，而 `<button>` 不能嵌套 `<button>`
    // （HTML 语义非法，浏览器行为也不确定）。
    // `data-m-row`/`data-m-folder`/`onClick` 原样保留——既有测试用属性选择器 +
    // `dispatchEvent` 点击，不关心标签名，这次改动对它们透明。
    <div
      role="button"
      tabIndex={0}
      data-m-row="ws"
      data-m-folder={row.folder}
      // 完整 cwd 进 title（行里只有 basename，而两个同名目录在不同 project 下都可能出现）
      title={row.cwd}
      // 点目录行 = 进它的工作目录页（设计稿 `:362` 的 `pick`）。**不再是 toggle**：旧契约里
      //「再点一次取消过滤」随过滤那条链一起删了（实现若还留着 `active` 判断，进页这条路会
      // 变成「点第二次什么都不发生」，而它看起来只是「点了没反应」）。
      onClick={() => onPickWs(row.folder)}
      onKeyDown={(e) => {
        // Enter/Space 是 `<div role="button">` 自己必须补上的键盘等价物
        // （`<button>` 原生就有，换成 div 就没了，而"键盘用户点不动"不会报错）。
        //
        // 🔴 **先挡住"事件不是来自这一行本身"的情况**（2026-09-15 复核打回）。
        // keydown 默认 `bubbles: true`，而「⋯」是这一行的**真实子元素** ⇒ 焦点停在「⋯」上
        // 按 Enter/Space 时事件会冒泡到这里，于是"打开菜单"会**连带把目录页推出去**；
        // 那句 `preventDefault()` 还会顺手掐掉 `<button>` 由 keydown 触发的默认 click
        // ⇒ 菜单根本打不开，而页面已经跳走了。
        // ⚠️ 「⋯」的 `onClick` 里那句 `stopPropagation` **挡不住这一路**：keydown 在 click
        // 之前发生，是两条独立的事件流。守卫因此必须加在**外层**——加在内层的话，
        // 以后往行里再加一个控件就要记得补一次（`Sidebar.tsx` 同款结构同期踩了同一个坑）。
        if (e.target !== e.currentTarget) return
        if (e.key === 'Enter' || e.key === ' ') {
          e.preventDefault()
          onPickWs(row.folder)
        }
      }}
      // `borderless` = 设计稿的 `topBd`（平铺模式**组内第一行**不画上边框）：
      // 第一行上面就是卡片容器的边缘，再画一条会与容器边撞成双线。
      className={`flex min-h-14 w-full cursor-pointer items-center gap-2.5 border-t bg-transparent px-3.5 py-2 text-left ${row.borderless ? 'border-transparent' : 'border-border'}`}
    >
      <span className={row.visual.dotClass} data-state={row.visual.status} />
      <span className="min-w-0 flex-1">
        {/* 平铺模式：目录名上方一行**所属项目名**（设计稿 v2 `:95`，10px muted）。 */}
        {row.project ? (
          <span data-m-ws-project="" className="mb-[2px] block truncate text-[10px] text-muted-foreground">
            {row.project}
          </span>
        ) : null}
        <span className="block truncate font-mono text-[13px] font-semibold">{row.folder}</span>
        <span className="mt-[5px] flex items-center gap-[3px]">
          <span data-m-trend className="flex shrink-0 items-center gap-[3px]">
            {cells.map((cell, i) => (
              <span
                key={i}
                data-trend={cell}
                className={`h-[5px] w-3 shrink-0 rounded-[2px] ${TREND_CLASS[cell]}`}
              />
            ))}
          </span>
          {/* 🔴 只有百分比与平均耗时——**不写条数、不写分母**（Q4）。 */}
          <span
            data-m-ws-stat
            className="ml-1.5 whitespace-nowrap text-[11px] text-muted-foreground tabular-nums"
          >
            {rate} · {avg}
          </span>
        </span>
      </span>
      <span className="shrink-0 text-[11px] whitespace-nowrap text-muted-foreground">{lastLine}</span>
      {/* 「⋯」= 打开底部菜单（「隐藏此目录」）。
          🔴 `stopPropagation` 是**必须的**（PC 侧 `HistoryMenuTrigger` 的注释里那条）：
          它嵌在一个"点击本身就有意义"的容器里（点行 = 进目录页），不挡住冒泡的话
          点「⋯」会同时把这个目录页推出去——菜单一闪而过、页面已经跳走了。
          移动端没有 `onPointerDown` 那一份：`<div role="button">` 只认 click，
          不会像 PC 的 DropdownMenu 那样在 pointerdown 阶段就抢走事件。 */}
      <button
        type="button"
        data-m-ws-menu
        title="管理此目录"
        aria-label="管理此目录"
        onClick={(e) => {
          e.stopPropagation()
          onOpenMenu(row)
        }}
        className="inline-flex size-7 shrink-0 cursor-pointer items-center justify-center rounded-md border-0 bg-transparent p-0 text-muted-foreground"
      >
        <MoreHorizontal className="size-4" />
      </button>
      <ChevronRight className="size-3.5 shrink-0 text-muted-foreground" />
    </div>
  )
}

/** 「最近」列表的一行（§5.3：≥56px）。 */
function RecentRowItem({
  row,
  now,
  onSelect,
}: {
  row: RecentRow
  now: number
  onSelect: (id: string) => void
}) {
  const { t, raw } = useI18n()
  const { job, visual } = row
  return (
    <button
      type="button"
      data-m-row="recent"
      data-m-job={job.id}
      title={job.id}
      onClick={() => onSelect(job.id)}
      className="flex min-h-14 w-full cursor-pointer items-center gap-2.5 border-b border-border bg-transparent px-3.5 py-2.5 text-left text-[13px]"
    >
      {/* `data-state` 取 `statusOf(job)`（契约逐字如此）；正常时它就是 `visual.status`
          ——同一个规范化函数算出来的，两处不会分叉。 */}
      <span className={visual.dotClass} data-state={statusOf(job)} />
      <span className="min-w-0 flex-1">
        <span className="block truncate font-mono text-xs">{cmdShort(job)}</span>
        <span className="block truncate text-[11px] text-muted-foreground">
          {folderOf(job)} · {raw(visual.label)} · {fmtDayTime(job.startedAt, now)}
        </span>
      </span>
      <span className="shrink-0 font-mono text-[11px] text-muted-foreground tabular-nums">
        {durOf(job, now)}
      </span>
      <ChevronRight className="size-3.5 shrink-0 text-muted-foreground" />
    </button>
  )
}

/**
 * M3 首页列表。props 见 `contracts.ts` 的 `HomeListsMProps`。
 *
 * 两段的渲染条件**不是**"有数据才渲染"那么简单：
 * - **项目段**：`projects` 为空时整段不渲染（空标题下面空着会被读成加载失败）。
 * - **最近段**：`recent` 为空时整段不渲染。（第二轮之前它会因为「过滤条还在」而必须渲染
 *   ——那个「只能进不能出」的死角随过滤链一起消失。）
 */
export function HomeLists({
  projects,
  recent,
  sortMode,
  onSort,
  now,
  onPickWs,
  onSelect,
  onOpenWsMenu,
  hiddenCount,
  onOpenHidden,
  onOpenTrash,
}: HomeListsMProps) {
  const { raw, locale } = useI18n()
  return (
    <div className="flex flex-col gap-2 pb-2">
      {projects.length > 0 ? (
        <>
          {/* 🔴 「工作目录」这一行的形状与「最近」那行**不同**（设计稿 v2 `:83` vs `:103`）：
              这一行的计数紧挨标题、右侧留给排序切换；「最近」那行的计数仍然靠右（`ml-auto`）。
              所以这里没有复用 `SectionLabel`，而是照 `:83` 写一遍——两行的差别是设计稿给的。 */}
          <div className="flex items-center px-0.5 pt-1.5 text-[11px] font-semibold tracking-[.04em] text-muted-foreground">
            <span>{raw('项目 · 工作目录')}</span>
            <span className="ml-2 font-mono font-normal">
              {locale === 'en-US' ? `${projects.length} projects` : `${projects.length} 个项目`}
            </span>
            {/* 排序切换（`:84-87`）：按钮 22px 高、左右 9px、圆角 5。 */}
            <div
              className="ml-auto flex gap-0.5 rounded-[7px] bg-muted p-0.5 font-medium tracking-normal"
              role="group"
              aria-label={locale === 'en-US' ? 'Sort workspaces' : '工作目录排序'}
            >
              {SIDE_SORT_VALUES.map((m) => {
                const on = sortMode === m
                return (
                  <button
                    key={m}
                    type="button"
                    id={`m-sort-${m}`}
                    data-m-sort={m}
                    aria-pressed={on}
                    title={SIDE_SORT_TITLE[m]}
                    onClick={() => onSort(m)}
                    className={`h-[22px] cursor-pointer rounded-[5px] border-0 px-[9px] text-[11px] whitespace-nowrap ${segmentClass(on)}`}
                  >
                    {SIDE_SORT_LABEL[m]}
                  </button>
                )
              })}
            </div>
          </div>
          {projects.map((group) => (
            <ProjectCard
              key={group.project}
              group={group}
              mode={sortMode}
              now={now}
              onPickWs={onPickWs}
              onOpenWsMenu={onOpenWsMenu}
            />
          ))}
        </>
      ) : null}

      {recent.length > 0 ? (
        <>
          {/* `id` 是给**断言**用的稳定锚点：这一段"该不该渲染"原先靠 `textContent` 里有没有
              「最近」两个字来判，而新增的排序按钮文案里就带「最近活动」——文案一变/一撞，
              断言就误报（约定：「不要靠文案断言」）。 */}
          <SectionLabel id="m-recent-title" text="最近" right={locale === 'en-US' ? `${recent.length} records` : `${recent.length} 条`} />
          <div className="overflow-hidden rounded-[14px] bg-card ring-1 ring-foreground/10">
            {recent.map((row) => (
              <RecentRowItem key={row.job.id} row={row} now={now} onSelect={onSelect} />
            ))}
          </div>
        </>
      ) : null}

      {/* ── 底部两个入口：「已隐藏的项目与目录」/「回收站」───────────────────────────
          🔴 **无条件渲染**（与最近/项目两段的"空则不渲染"刻意相反）。理由：移动端首页是
          **整屏**，没有 PC 侧栏那种"永远在的底栏"——把东西全隐藏掉的用户会看到一个空首页，
          如果入口跟着消失，他就**没有回到那些记录的路**了（"看不见入口"与"记录真的没了"
          在界面上完全同形，CLAUDE.md §㉟）。计数为 0 时照样在，只是写着 0。
          ⚠️ 两个入口用一个卡片装（不是两个卡片）：它们属于同一件事（本机历史的收纳），
          拆成两张卡会在视觉上被读成两组无关的设置。 */}
      <div
        id="m-home-history"
        className="mt-1 overflow-hidden rounded-[14px] bg-card ring-1 ring-foreground/10"
      >
        <button
          type="button"
          data-m-entry="hidden"
          onClick={onOpenHidden}
          className="flex min-h-11 w-full cursor-pointer items-center gap-2.5 border-0 border-b border-border bg-transparent px-3.5 py-2.5 text-left text-[13px]"
        >
          <EyeOff className="size-4 shrink-0 text-muted-foreground" />
          <span className="min-w-0 flex-1 truncate">已隐藏的项目与目录</span>
          {/* 计数走 `hiddenCount`（产出方给），不在这里拿 prefs 自己算——两处各算一遍，
              迟早出现"这里写 2、点进去只有 1 条"。 */}
          <span data-m-hidden-count="" className="shrink-0 font-mono text-[11px] text-muted-foreground tabular-nums">
            {hiddenCount}
          </span>
          <ChevronRight className="size-3.5 shrink-0 text-muted-foreground" />
        </button>
        <button
          type="button"
          data-m-entry="trash"
          onClick={onOpenTrash}
          className="flex min-h-11 w-full cursor-pointer items-center gap-2.5 border-0 bg-transparent px-3.5 py-2.5 text-left text-[13px]"
        >
          <Trash2 className="size-4 shrink-0 text-muted-foreground" />
          <span className="min-w-0 flex-1 truncate">回收站</span>
          <ChevronRight className="size-3.5 shrink-0 text-muted-foreground" />
        </button>
      </div>
    </div>
  )
}
