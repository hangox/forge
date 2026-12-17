/**
 * 移动外壳的**契约层**（14 号 §4.1「契约先行」）。
 *
 * ## 这个文件为什么存在
 * M1–M11 是**十一个并行模块**，它们之间唯一的耦合面就是这里的类型。做法是：
 * M0 一次性把每个组件的 props 定死（本文），之后每个模块**拿契约类型 + 自己造的假数据**
 * 就能写完并测完，不必等别人（判据见 14 号 §4.4：**假设另一个模块一行都还没写，
 * 我这个模块能不能写完并测完？**）。
 *
 * ## 三条硬约束（改动前先读）
 * 1. **本文只放类型（+ 少量判据常量），不放实现。** 组件、hook、派生逻辑各自归自己的模块；
 *    一旦这里出现函数，就会变成"谁都能改的公共实现"，而 11 个模块的独立性正是靠
 *    「一个模块 = 一组只属于它的新文件」维持的（14 号 §4.1 原则 2）。
 * 2. **契约名取自 14 号 §4.3 的「输入契约」列**，字段则按 §五 的验收基线补齐——
 *    §4.3 只给了名字，§五 才写明每张卡上到底要显示什么。凡是**超出 §4.3 名字表**的字段，
 *    都在该字段的注释里点明「为什么非加不可」。
 * 3. **不要在这里重复定义已有的类型。** 下面这张表是各类型的真源，需要时直接 import，
 *    不要在移动侧抄一份（抄一份的代价是：改 PC 侧不会红，而移动侧静默显示旧语义）。
 *
 * ## 复用的类型来自哪里（14 号 §二「纯逻辑层可以整层复用」那张表）
 *
 * | 类型 | 真源 | 谁用 |
 * |---|---|---|
 * | `Job` / `Artifact` / `JobDetail` / `Envelope` / `SyncFilesManifest` | `lib/types.ts` | M2/M3/M4/M5/M6/M9/M11 |
 * | `StatusVisual` / `WorkspaceStats` / `TrendCell` | `lib/status.ts` | M1/M2/M3/M4/M5 |
 * | `StageStep` / `StageTiming` / `StageKey` | `lib/stages.ts` | M2/M4/M9 |
 * | `QueueInfo` / `FailureInfo` | `components/detail/derive.ts` | M5 |
 * | `SyncFilesState` | `components/detail/useSyncFiles.ts` | M5/M9 |
 * | `PresetTask` | `lib/types.ts` | M8 |
 *
 * ## 一条口径（不要在各自模块里各写一遍）
 * 「目录名」= `cwd` 的 basename：`(cwd || '').replace(/\/+$/, '').split('/').pop()`。
 * PC 侧同一条口径在 `components/NewBuildDialog.tsx` 的 `folder` 与 `hooks/useNotify.ts`
 * 的 `fire()` 里各有一份。**组件能自己从 `job.cwd` 算的就不要往 props 里传**
 * （下面 `ActiveCardProps` / `RecentRow` 就是按这条设计的：它们只需要 `job`）。
 *
 * ## 🔴 稳定 id / 属性约定（visual-qa 2026-09-13，team-lead 要求 M0 就落实）
 *
 * **这是契约的一部分，不是建议。** 它是**验收判据的锚点**：M0–M10 每写一个组件，
 * visual-qa 与页面级测试都按这些名字找元素；名字晚定就要挨个文件改，
 * 而定得各人不一致则会让"这条断言查不到那个元素"与"那个元素真的没渲染"**长得一模一样**。
 *
 * | # | 规则 | 为什么 |
 * |---|---|---|
 * | ① | 移动端**所有稳定 id 一律 `m-` 前缀** | 已核对 PC 版现有 118 个 id **无** `m-` 开头，两套外壳可共存于同一文档而不撞名 |
 * | ② | **列表项之类"同类多个"的不用 `id`**，用 `data-m-row="job\|ws\|recent"` | `id` 必须唯一，列表项不适用；用 id 就只能在第一条上生效，而"只有第一条能断言"通常不会有人发现 |
 * | ③ | **状态进 `data-state` 属性**（值为语义值 running/queued/failed/canceled…），**不要只靠 class 或颜色** | 沿用 v2 版 `#detail-stage-bar > div[data-state]` 的形态：断言的是语义，颜色只是表现。靠颜色断言的判据在改配色时会**静默失去判别力** |
 *
 * 外加一条**已在 M0 落地**的：`<body data-shell="desktop|mobile">`
 * （写在 `hooks/useViewportShell.ts`）。768 断点的验收因此是两条纯属性断言
 * （767 ⇒ `mobile`、768 ⇒ `desktop`），**不必去猜布局细节**。
 *
 * **逐元素的选择器真源**：[`docs/client/移动端稳定id约定.md`](../../../../docs/client/移动端稳定id约定.md)
 * （visual-qa 出，按 M1–M10 分组，带"验收会读什么"一列）。
 * 下面每个 props 类型旁边**摘录了它自己那几个**，好让写这个模块的人不必来回翻文档；
 * **两者冲突时以那份文档为准**（它是 visual-qa 与验收脚本共用的那一份）。
 * ⚠️ 该文档 2026-09-13 做过一次**落地审计**（`56889330`：3 处名字以**实现实际用的**为准）。
 * 下面 M3/M7 各有一处按那次审计校正过；M0 自己的四个槽位与 `data-shell` **没被改动**。
 * ⇒ 转录与文档漂移过一次，**那是因为实现先落地、文档后校正**；再遇到时按同样办法改这一份，
 *   不要只在心里记着"文档更新了"。
 *
 * 🔴 **槽位 ≠ 组件**（同一份文档里那条最容易混的）：`#m-shell` / `#m-top` / `#m-body`
 * / `#m-actions` 是**外壳的槽位**（归 M0，已经落地），组件渲染进槽位里、**id 归各自模块**
 * （`#m-header` / `#m-actionbar`…）。**验收一律断言组件 id**，槽位只用来判断布局结构
 * ——两套名字混用时，「查不到」与「没渲染」长得一模一样。
 * ⚠️ 一个具体的坑：顶栏容器叫 `#m-header` 而**不是** `#m-topbar`（后者与 M0 的槽位
 * `#m-top` 太近，两个名字混用正是上面那件事）。
 *
 * ## 🔴 四个"v2 版返工过好几轮"的坑——这次焊在契约里
 * 这四条都不是风格问题，是**真机/视觉验收打回来过的缺陷**，且每条都长在**接线**上
 * （组件单独测都好，合起来才错）。所以它们写在**收 props 的那一侧**：
 * - 乐观插入窗口里不得出现「无状态」⇒ `ActiveCardProps.visual`（M2/M11，v2 的 m18）
 * - 「下一步：」前缀不能出现两次 ⇒ `FailureCardM.hint`（M5，v2 的 m15）
 * - 趋势条 6 格、且卡上不得出现「10 条」这个分母 ⇒ `WsRow`（M3，§七 Q4）
 * - 日志过滤框只在全屏态**存在**（非全屏时**不渲染**，不是隐藏）⇒ `LogPaneMProps.filter`（M6）
 */

import type { Artifact, Job } from '@/lib/types'
import type { WorkspaceStats, StatusVisual } from '@/lib/status'
import type { StageStep, StageTiming } from '@/lib/stages'
import type { FailureInfo, QueueInfo } from '@/components/detail/derive'
import type { SyncFilesState } from '@/components/detail/useSyncFiles'
import type { SyncFilesManifest } from '@/lib/types'
import type { PresetTask } from '@/lib/types'
import type { SideSort } from '@/lib/side-sort'

/* ════════════════════════════════════════════════════════════════════════════
 * M1 · 顶栏
 * ════════════════════════════════════════════════════════════════════════════ */

/**
 * M1 `mobile/TopBarM.tsx`。验收基线 14 号 §五 5.1。
 *
 * ⚠️ **副行文案（`subtitle`）由产出方拼好**，三态逐字见 §5.1：
 * 进度页 = `jobId` / 有进行中 = `SSE 已连接 · N 个进行中` / 空闲 = `最后一条事件 N 分钟前`。
 * 放在这里当字符串而不是让组件自己按 `jobs` 算：三态的分支条件是**外壳级**的
 * （首页还是在进度页、有没有进行中），组件拿不到；而且组件要能用假数据独立测完（§4.4）。
 *
 * 稳定属性（真源与理由见文件头「稳定 id / 属性约定」）：`#m-header`（容器，**不叫 `#m-topbar`**——与 M0 的槽位 `#m-top` 太近）/ `#m-back` / `#m-title` / `#m-sub` / `#m-live-dot` / `#m-notify` / `#m-open-term`
 */
export interface TopBarMProps {
  /** 首页 = 「forge 构建」；进度页 = `<project> · <folder>`。 */
  title: string
  /** 副行文案（见上面的三态）。 */
  subtitle: string
  /** 副行圆点是否脉冲（`running` 时 `pulse 2s`）——即"现在真的有东西在跑"。 */
  live: boolean
  /** 是否显示左侧返回箭头（进度页 true、首页 false）。 */
  showBack: boolean
  /** 铃铛开关的当前态（配色由组件定：开/关只改字色）。 */
  notifyOn: boolean
  onBack: () => void
  onToggleNotify: () => void
  /** 打开终端发起弹层（M8）。 */
  onOpenTerm: () => void
  /**
   * 打开「排障」整页（设计稿 §11.1 的移动端入口：**同一套内容是一个独立页面**，
   * 顶栏图标进入、返回回到来源页）。
   */
  onOpenDiag: () => void
}

/* ════════════════════════════════════════════════════════════════════════════
 * M2 · 首页「正在进行」卡
 * ════════════════════════════════════════════════════════════════════════════ */

/**
 * M2 `mobile/ActiveCard.tsx`。验收基线 14 号 §五 5.2。
 *
 * 🔴 `progressLine` 是**已经可以直接渲染的文本**，四态逐字（前三态来自 §5.2，
 * 第四态来自设计稿的 `progressLine` 表达式——§5.2 只列了三态，实现按设计稿为准）：
 * - 排队：`排队第 N 位 · <eta>`
 * - 同步中：`同步 N% · ETA <eta>`
 * - 未拿到 jobId：`等待 manager 返回 jobId`
 * - 其余（构建中）：`构建中 · N 行日志`
 *
 * ⚠️ 拿不到的量**不要用 0 冒充**（例如不知 ETA ⇒ 不要写 `ETA 0 秒`）；
 * 该有的数据拿不到时，产出方应当在那一态里省略它，而不是编一个。
 *
 * 稳定属性（真源与理由见文件头「稳定 id / 属性约定」）：每条 `[data-m-row="active"]` + `data-job-id`；状态徽标 `[data-m-badge]` + `data-state`；5 格 `[data-m-step]` + `data-state`；进度文案 `[data-m-progress]`
 */
export interface ActiveCardProps {
  /** 这条进行中的构建（`/api/jobs` 的投影，含 `cwd`/`project`/`startedAt`/`invocationId`）。 */
  job: Job
  /**
   * `jobVisual(job, now)` 的结论（徽标文案 + 配色 + 疑似中断）。
   *
   * 🔴 **乐观插入窗口里不得出现「无状态」**（v2 的 m18，真机验收打回过）——两个窗口都要看，
   * 只堵一个会漏掉后半段（qa 第三轮复验抓到的正是它）：
   * ```
   * ① POST 刚回来、服务端列表里还没有这条    → 本地乐观行（`job.optimistic`）
   * ② 响应已回来（id 已是 sess_…）、还没 promote → 列表里那条 `job.pending === true`
   * ```
   * 机制：`statusVisual` 对「既没有 status 又没有 pending」的记录才给「无状态」，
   * 而对 **`pending: true` + 没有 status** 给的是「提交中」（`lib/status.ts` 的
   * `case 'unknown'` 里 `pending` 那一支）。所以正确做法是**让乐观行带上 `pending: true`**
   * ——PC 侧 `App.tsx` 的 `submitNewBuild` 建这条记录时就是这么写的（`types.ts` 的 `optimistic`
   * 只表示"id 是本地临时的、别拿它去请求服务端"，**不等于**"没有 pending"）。
   * ⇒ **产出方要保证的是这个标志位在位**，而不是在这里手写「提交中」四个字
   * （手写的后果是同一个状态在两处叫两个名字）。
   * ⚠️ 窗口 ② 那一刀只能由外壳补：`pending` 是 `list_jobs` 现加的字段，
   * `job_detail` 返回的是 meta.json **原文**（里面没有它）——所以判据要用**列表里**那条 `job`。
   * ⚠️ 这个窗口每次发起构建都会经过，且只持续几百毫秒——**快一点慢一点都看不出来**，
   * 必须靠断言而不是靠眼睛。
   */
  visual: StatusVisual
  /** 5 格 mini 进度条：`stageBar().steps`（与 PC 阶段条同源，恒 5 段），每格出 `data-state`。 */
  miniSteps: StageStep[]
  /** 底部左侧那行进度文案（四态见上）。 */
  progressLine: string
  /** 当前时刻（外壳每秒推一次）——「已用 X」由它算，组件**不自己起计时器**（同 PC `Dashboard`）。 */
  now: number
  /** 点卡片进进度页。 */
  onSelect: (id: string) => void
}

/* ════════════════════════════════════════════════════════════════════════════
 * M3 · 首页列表（项目 / 工作目录 / 最近）
 * ════════════════════════════════════════════════════════════════════════════ */

/**
 * 一个工作目录行（§5.3）：状态点 + 目录名 + 趋势条 6 格 + 成功率/平均耗时 + 右侧「状态 · 时间」。
 *
 * 🔴 **趋势条与成功率必须来自同一批**（13 号 §5.1 / 14 号 §七 Q4）：`stats` 是
 * `workspaceStats(该目录的 jobs)` 的**整份**结论，渲染时**取 `trend` 里最近 6 格**，
 * 而百分比仍按 `successRate`（那 10 条算的）。
 * ⚠️ **卡上不得出现「10 条」这个分母**（§七 Q4 明写）——只显示趋势条与百分比。
 * 这是 v2 版回归过的口径：分母与格子数同时出现时，用户会拿格子数去对分母，
 * 而两个数不同批时同一张卡上的两个数字会自相矛盾、**且不报任何错**。
 *
 * 稳定属性：整行 `data-m-row="ws"`；行首那颗状态点 `data-state="<statusOf(job)>"`。
 */
export interface WsRow {
  /** 分组键。 */
  folder: string
  /** 该目录的完整路径（行内 title / 复制用）。 */
  cwd: string
  /** `workspaceStats(该目录的 jobs)` 的整份结论（趋势条与成功率同源）。 */
  stats: WorkspaceStats
  /** 该目录**最新一条**构建的状态视觉（行首那颗 8px 点）。 */
  visual: StatusVisual
  /** 最新一条的时刻（右侧「状态 · 时间」的那个时间）；一条都没有时 null。 */
  lastAt: number | null
  /**
   * 平铺模式下行内显示的**所属项目名**（设计稿 v2 `:95`：`font-size:10px` muted、`margin-bottom:2px`）；
   * 分组模式下为 `null`（那时项目名在卡头上，再写一遍是重复）。
   */
  project: string | null
  /**
   * 这一行是否**不画上边框**（设计稿 v2 的 `topBd`：平铺模式的**组内第一行**为 transparent）。
   * 理由：第一行上面就是卡片容器的边缘，再画一条会与容器边撞成双线。
   */
  borderless: boolean
}

/** 一个项目卡（§5.3）：卡头「项目名 + N 条」，下面是它的工作目录行。 */
export interface ProjectGroup {
  /** 项目名（未知项目用 `lib/route.ts` 的 `UNKNOWN_PROJECT_LABEL`）。 */
  project: string
  /**
   * 是否渲染卡头（设计稿 v2 `:360` 的 `showHead: !byRecent`）。
   * 平铺（`recent`）模式下所有目录进**一个**组、**不渲染卡头**——那时项目名在行内显示。
   */
  showHead: boolean
  /** 该项目下的**构建条数**（不是目录数）。 */
  count: number
  rows: WsRow[]
}

/**
 * 「最近」列表的一行（§5.3）：状态点 + 命令（**去掉 `./gradlew ` 这类前缀后**显示）
 * + 「folder · 状态 · 时间」+ 右侧时长 + chevron。
 *
 * ⚠️ 命令前缀的去掉规则与 PC 侧同源（`lib/format.ts` 的 `fmtRemoteCommand`），
 * 组件自己算；`folder` 也由 `job.cwd` 自己算（见文件头「一条口径」）。
 *
 * 稳定属性：整行 `data-m-row="recent"`；行首状态点 `data-state="<statusOf(job)>"`。
 */
export interface RecentRow {
  job: Job
  visual: StatusVisual
}

/**
 * M3 `mobile/HomeLists.tsx`。验收基线 14 号 §五 5.3。
 *
 * 交互（§5.3）：点目录行 ⇒ **进该目录的工作目录页**（设计稿 `:362` 的 `pick`，外壳写 `?ws=`）。
 * 🔴 **2026-09-14 第二轮更正**：原文写的是「点目录 ⇒ 出现『只看 `<folder>`』过滤条 + 『全部』清除，
 * 过滤只作用于『最近』列表」——**那条链已整条删除**（`wsFilter` / `onClearWs` / 过滤条两个锚点
 * 一起走）。旧描述留着会让下一个读契约的人去找两个不存在的锚点，而"查不到"与"没渲染"同形。
 * 顶部那段分段控件（`sortMode` / `onSort`）是同一轮之后新增的。
 *
 * 稳定属性（真源与理由见文件头「稳定 id / 属性约定」）：项目卡**容器** `[data-m-group]`（**恒在**，值为模式标识 `recent`/`project`）+ 项目**名** `[data-m-project]`（**只在分组模式存在**，裁定 (b)；判"有没有卡片"用前者）；目录行 `[data-m-row="ws"]` + `data-cwd`；趋势条 `[data-m-trend] > span`（**格数必须是 6**）；成功率/耗时 `[data-m-ws-stat]`；最近项 `[data-m-row="recent"]` + `data-job-id`
 */
export interface HomeListsMProps {
  projects: ProjectGroup[]
  /**
   * 当前排序模式（设计稿 v2 `:83-88` 的分段控件）。
   * 🔴 判据与持久化**都在 `lib/side-sort.ts`**，与 PC 侧共用同一份 + 同一个 localStorage 键
   * （`forge.ui.sideSort`）——两端各写一份的话，现象是"电脑上按最近、手机上按项目"。
   */
  sortMode: SideSort
  onSort: (mode: SideSort) => void
  /** 「最近」列表（全量，只截长度——**过滤已随第二轮整条删除**）。 */
  recent: RecentRow[]
  // ⚠️ 这里原来还有个 `wsFilter: string | null`（点目录行 = 只看该目录的「最近」）。
  // 第二轮整条删掉了：点目录行改成**进工作目录页**（设计稿 `:362` 的 `pick`），
  //「只看某个目录的记录」这件事现在由那一页自己承担。
  /** 当前时刻（「时间」列按它算相对/当天形态，同 PC `Dashboard` 传 `now`）。 */
  now: number
  /** 点目录行 ⇒ **进该目录的工作目录页**（外壳写 `?ws=<folder>`）。第二轮之前这里是「过滤」。 */
  onPickWs: (folder: string) => void
  // ⚠️ 原来是 `onClearWs: () => void`（清掉 `wsFilter`）——随 `wsFilter` 一起删除。
  onSelect: (id: string) => void
  /* ──「管理构建历史」MVP v1：目录行的 ⋯ + 底部的两个入口（2026-09-15）─────────────── */
  /**
   * 目录行的「⋯」：打开底部菜单（内容含「隐藏此目录」，由产出方按 `row.cwd` 拼）。
   * 🔴 传整行而不是 `folder`：隐藏写的是**完整 cwd**（`prefs.hiddenCwds`），
   * 而 `folder` 只是 basename——两者在这台机器上可能重合，但语义不同（同名目录在不同
   * 路径下是两个目录）。给 basename 上去，PC 侧那条隐藏就会**静默隐藏错对象**。
   */
  onOpenWsMenu: (row: WsRow) => void
  /** 隐藏名单里的项数（底栏「已隐藏 N」，与 PC 侧同一个数，见 `lib/hidden.ts`）。 */
  hiddenCount: number
  /** 打开「已隐藏的项目与目录」。 */
  onOpenHidden: () => void
  /** 打开「回收站」。 */
  onOpenTrash: () => void
}

/* ════════════════════════════════════════════════════════════════════════════
 * M4 · 进度页头部 + 五段纵向时间线
 * ════════════════════════════════════════════════════════════════════════════ */

/**
 * 五段纵向时间线（§5.4 末段）。**与 PC 阶段条同源**：`steps` 是 `stageBar().steps`，
 * `timings` 是同一份 `stageBar()` 的 `timings`（右侧 mono 副行显示每段耗时）。
 *
 * ⚠️ `now` 是必需的：当前段的副行带「…」（**进行中、耗时还在涨**），要靠它每秒重算；
 * 终态之后 `now` 不再被读（副行是定值）。
 *
 * 稳定属性：容器 `#m-steps`；每段 `[data-m-step-row]` + `data-stage="<StageKey>"` + `data-state="<StepState>"`
 * ——**逐字沿用 PC 版 `components/detail/StageBar.tsx:58` 的形态**（那里的
 * `data-state` 取的是 `StepState` 的六个值）。五段的颜色只是表现，**断言只认这两个属性**：
 * 靠颜色断言会在改配色时静默失去判别力（约定 ③）。
 */
export interface StepsVerticalProps {
  steps: StageStep[]
  /** 与 `steps` 同序的五段耗时（`StageTiming.durationMs`，未开始 = null）。 */
  timings: StageTiming[]
  /** 终态了吗（终态 ⇒ 不再有「…」，也不依赖 `now` 变化重渲染）。 */
  terminal: boolean
  now: number
  /**
   * 失败段的副行要显示的**错误码**（§5.4：「失败段 … 副行是错误码」）。
   *
   * 🔴 **为什么经 props 传、而不是组件自己从 `sel` 拿**：可靠来源是**事件流**里的
   * `error` 事件（`derive.ts` 的 `failureInfo(envelopes).code`）——而 `JobDetail` 的
   * `meta.errorCode` 是**选中那一刻的快照**，构建进行中时它往往是空的（PC 侧
   * `StatusCards` 为同一件事专门写过注释）。`envelopes` 只有数据接线层（M11）手上。
   * ⇒ 由 M11 取值传下来；**没有错误码时留 `undefined`**，组件在失败段的行里显示耗时
   * （组件当前就是这么降级的，不编一个码）。
   * ⚠️ 只有失败段用得上；其余段忽略它。
   */
  errCode?: string
}


/**
 * M4 `mobile/JobHeadM.tsx`。验收基线 14 号 §五 5.4。
 *
 * ⚠️ **`sel` 就是「当前选中那条的只读快照」**（`lib/types.ts` 的 `Job`）——
 * 名字取自 14 号 §4.3 的契约列（那里叫 `sel`），**不是**设计稿里那个包罗万象的 `sel` 大对象
 * （设计稿的 `sel` 相当于本文件的 `MobileModel`）。除它之外的字段都是 §5.4 要求显示的内容：
 * `exit N` chip 读 `sel.exitCode`、元信息行的 cwd/runner/发起时间读 `sel.cwd`/
 * `sel.runnerName`/`sel.startedAt`（未分配 runner 时组件显示「未分配 runner」）。
 *
 * 稳定属性（真源与理由见文件头「稳定 id / 属性约定」）：`#m-detail-state` + `data-state` / `#m-detail-exit` / `#m-detail-dur` / `#m-detail-cmd` / `#m-cmd-toggle` / `#m-detail-cwd` / `#m-detail-runner` / `#m-detail-started`
 */
export interface JobHeadMProps {
  sel: Job
  /** 徽标那份视觉结论（`jobVisual`；与事件流优先的 `jobStatusOf` 口径见 M11 的注释）。 */
  visual: StatusVisual
  /** 命令 argv（**原样**，前缀由组件加）——没有就整块不渲染，不要显示空 `$ forge run`。 */
  command: string[] | null
  /** 命令是否展开（收起 = 2 行截断，展开 = 99 行）。 */
  cmdOpen: boolean
  /** 当前时刻（进行中时总时长前缀「已用 」）。 */
  now: number
  /** 五段纵向时间线（透传给 `StepsVertical`）。 */
  steps: StageStep[]
  timings: StageTiming[]
  /**
   * 失败段的错误码（**原样透传给 `StepsVertical`**，理由见那边的字段注释）。
   * ⚠️ 它**不在** §4.3 的名字表里：§5.4 要求失败段副行显示错误码，而它的可靠来源
   * （事件流）在 M11，M4 拿不到 ⇒ 必须有一条通路。dev-web-detail 做 M4 时发现的缺口。
   */
  errCode?: string
  onToggleCmd: () => void
}

/* ════════════════════════════════════════════════════════════════════════════
 * M5 · 四种状态卡
 * ════════════════════════════════════════════════════════════════════════════ */

/**
 * 「同步中」卡的数据（§5.5 第一张）。**每个拿不到的量都用 `null` 表示"不知道"**，
 * 组件在这些字段为 null 时省略对应片段——**不要用 0 / 0% 冒充**
 * （0% 会被读成"一点都没同步"，那和"还没开始"是两件事）。
 */
export interface SyncCardM {
  /** `useSyncFiles` 的五个状态之一（`absent` = 这次构建压根没有清单，与"空清单"不同）。 */
  state: SyncFilesState
  /** 清单（`state === 'ready'` 时非空）。 */
  manifest: SyncFilesManifest | null
  /** 进度百分比 0..100；未知 = null。 */
  pct: number | null
  /** 已发 / 总量字节；未知 = null。 */
  sentBytes: number | null
  totalBytes: number | null
  /** 速度文案（如 `101 KB/s`）；未知 = null。 */
  speed: string | null
  /** 预计剩余毫秒；未知 = null。 */
  etaMs: number | null
}

/**
 * 「排队」卡的数据（§5.5 第二张）：warn 系卡，「第 N 位」18px 加粗 + 「预计 X 后开始 · <note>」。
 *
 * `position` / `etaMs` 沿用现成的 `QueueInfo`（`derive.ts` 的 `queueInfo()`）；
 * `note` 是设计稿那半句补充（例如队列规则说明），没有就只显示「预计 X 后开始」。
 */
export interface QueueCardM extends QueueInfo {
  note: string | null
}

/**
 * 「失败」卡的数据（§5.5 第三张）：err 系卡 + 错误码 chip + 可重试/重跑不会变好
 * + mono 错误正文 + 「下一步：<hint>」+ 两个按钮。
 *
 * 🔴 `hint` 是**已经归一化过的正文**（**不含**「下一步：」前缀）——两个来源都可能带前缀：
 * `meta.actionHint` 由服务端 `ide/hints.rs` 写出、**自带**「下一步：」，
 * 而组件无条件再加一次就会渲染成「下一步：下一步：…」（PC 侧 visual-qa 的 m15 就是这个）。
 * 前缀由组件补；归一化规则与 PC 侧 `components/detail/StatusCards.tsx` 的 `hintBody()` 相同
 * （有就不重复、没有才补）。**M0 没有把它抽成共享函数**：那个文件属 PC 侧(14 号 §八
 * 明写移动端只新增文件)，抽到公共层的动作留给集成阶段统一处理。
 * ⚠️ 组件的验收判据要**数「下一步：」出现几次**，不能只断言"页面上有这句话"
 * ——"有"在正确实现和重复实现里都成立。
 */
export interface FailureCardM extends FailureInfo {
  /** 「下一步：」的正文（**不含前缀**）；服务端没给 hint 时 null ⇒ 整个「下一步」块不渲染。 */
  hint: string | null
}

/**
 * M5 `mobile/StatusCardsM.tsx`。验收基线 14 号 §五 5.5。
 *
 * 🔴 **同一时刻最多出现一张卡**（§5.5 列了四张，但设计稿里它们是互斥状态），
 * 优先级与 PC 侧一致：**失败 → 同步中/排队 → 产物**。`undefined`/`null` 表示"这张卡此刻不出现"，
 * **不是"出现了但内容是空的"**——所以没有数据时整卡不渲染，不写「—」占位
 * （占位会让人以为系统知道、只是没显示出来，PC 侧同一条口径）。
 *
 * ⚠️ 四个回调里的 `onCopyPath` / `onCopyAdb` / `onDownload` 都收**那个产物对象**，
 * 而不是 index：下载端点认的是 `Artifact.index`（事件自身的 index，**不是数组下标**），
 * 把这条规则留在组件里算容易错（`lib/types.ts` 的 `Artifact.index` 注释专门写了这件事）。
 * `onDownload` 不在 14 号 §4.3 的名字表里，但 §六 E3 要求接
 * `GET /api/jobs/{id}/artifacts/{index}`，所以契约里必须有它。
 *
 * 稳定属性（真源与理由见文件头「稳定 id / 属性约定」）：`#m-card-sync` / `#m-card-queued` / `#m-card-failed`（内 `#m-err-code` / `#m-err-hint`）/ `#m-jump-err` / `#m-copy-err` / `#m-card-artifacts` / `[data-m-artifact]`
 */
export interface StatusCardsMProps {
  /** 「同步中」卡；不适用时 null。 */
  sync?: SyncCardM | null
  /** 「排队」卡；不适用时 null。 */
  queue?: QueueCardM | null
  /** 「失败」卡；不适用时 null。 */
  err?: FailureCardM | null
  /** 产物列表（空数组 = 这次构建没有产物 ⇒ 不渲染产物卡）。 */
  artifacts: Artifact[]
  /** 「跳到错误行」：设过滤词 `e: ` 并进全屏（由外壳/M11 落到 M6 的 `filter`/`max` 上）。 */
  onJumpErr: () => void
  /** 「复制摘要」（错误码 + 正文 + hint 拼成的一段文本）。 */
  onCopyErr: () => void
  onCopyPath: (a: Artifact) => void
  /** 只有 apk 产物才有这颗按钮（§5.5）。 */
  onCopyAdb: (a: Artifact) => void
  onDownload: (a: Artifact) => void
}

/* ════════════════════════════════════════════════════════════════════════════
 * M6 · 日志区
 * ════════════════════════════════════════════════════════════════════════════ */

/**
 * M6 `mobile/LogPaneM.tsx`。验收基线 14 号 §五 5.6。
 *
 * ⚠️ **过滤与"跟随/换行/全屏"三态都由外壳持有**（受控），不放在组件内部：
 * - 「跳到错误行」要把 `filter` 设成 `e: ` 并打开全屏 —— 那是**另一个组件**（失败卡）发起的，
 *   组件内部状态传不进去；
 * - 全屏态要写进 URL（`?log=max`，PC 侧 `lib/route.ts` 的 `VIEW_FLAGS`）以便分享深链，
 *   而 URL 只有外壳能动。
 * 所以这里收的是值与 setter，组件只负责渲染与交互手势。
 *
 * 稳定属性（真源与理由见文件头「稳定 id / 属性约定」）：`#m-log-box` / `#m-log-lines > [data-m-log-line]` / `#m-log-count` / `#m-log-follow` / `#m-log-wrap` / `#m-log-max` / `#m-log-filter` / `#m-log-jump` / `#m-log-exit-max`
 */
export interface LogPaneMProps {
  /** 全量日志行（浏览器侧只保留最近 5000 行，截断提示见 `truncation`）。 */
  lines: string[]
  /** 过滤词（空串 = 不过滤）。**过滤框只在全屏态出现**（§5.6），但值一直在。 */
  /**
   * 过滤词（空串 = 不过滤）。值一直由外壳持有，但**过滤框只在全屏态出现**（§5.6）。
   *
   * 🔴 **非全屏时那个元素不是"隐藏"，是"不渲染"**——`document.querySelector` 在全屏态
   * 查不到它（v2 版为这条返工过：写成 `hidden`/`display:none` 时，验收探针两种状态都查得到，
   * 于是"该不该出现"这件事**没有被任何断言表达**，改坏了也不会红）。
   */
  filter: string
  follow: boolean
  wrap: boolean
  /** 全屏态（非全屏时日志盒固定高 260px）。 */
  max: boolean
  /**
   * ⚠️ 这里原来是 `newLines?: number`（离底期间累计的新行数，由外壳传进来）。**已整条删除。**
   *
   * 契约 2026-09-13 那版修订已经写明「这一格改为 M6 自己数」，但**字段留着就留下了一条反向的
   * 坏路**：外壳哪天"顺手"传个 `0`，M6 的自数会被静默压掉，胶囊就永远显示「跳到底部」——
   * 正是那版修订要杀掉的形态，而且**所有测试照样绿**（§㊽：让它连犯都犯不了）。
   * ⇒ 现在数字的**唯一来源**是 `LogPaneM` 自己的计数（与 PC 侧逐字同源）。
   */
  /**
   * 还会不会有新行（终态之后 false）。判据与 PC 侧同源：`!isTerminalStatus(jobStatusOf(...))`
   * ——**不要读 `meta.status`**，它是选中那一刻的快照，会让终态之后「实时接收中…」永远挂着
   * （2026-09-12 真构建实测）。
   */
  live: boolean
  /**
   * 两层截断的提示文案（`lib/viewport.ts` 的 `logTruncationInfo(文件截断, 缓冲截断)` 的结论）。
   * 由产出方算好传进来：**两层必须分别响**，混成一层看会漏（那里有原注释）。
   */
  truncation: string | null
  onFilter: (next: string) => void
  onToggleFollow: (next: boolean) => void
  onToggleWrap: (next: boolean) => void
  onToggleMax: (next: boolean) => void
  /**
   * 「跳到底部」的**通知钩子**（可选）。**滚动与计数清零都由 M6 自己做**——它持有滚动容器。
   *
   * ⚠️ 实测（2026-09-14）：外壳**从来没传过它**（`useMobileModel` 只传 `onToggleFollow`），
   * 而组件早先自己不滚动 ⇒ 那个按钮在生产里是死的，存量测试因为都传了 spy 而全绿。
   * 留这个口子只是为了将来别处（例如 M5 的「跳到错误行」之后）能搭上车。
   */
  onJumpBottom?: () => void
  /**
   * 当前状态串（`jobStatusOf(...)`）。**空态文案必须用它**：`logEmptyText` 靠
   * `isTerminalStatus(status)` 区分「这次构建没有产生日志」与「还在排队…」。
   * ⚠️ 不要读 `meta.status`（终态快照，同上面 `live` 那条注释）。
   */
  status: string | null
  /**
   * 详情是否已拿到。**只有它能表达「加载中…」**——构建刚提交、详情还没拉回来是个真实时序窗口。
   *
   * 🔴 这两个字段是 team-lead 2026-09-13 授权的**跨 M0 契约例外**：M6 要**忠实调用共享的
   * `logEmptyText`**，而它的四态（加载中 / 过滤无命中 / 无日志 / 排队中）必须**四者不混**；
   * 缺这两个入参就只能本地拼文案 ⇒ 文案变两份、将来只改一处。
   */
  detailLoaded: boolean
}

/* ════════════════════════════════════════════════════════════════════════════
 * W · 工作目录详情页（**仅移动端新增**，PC 没有这个视图）
 * ════════════════════════════════════════════════════════════════════════════ */

/**
 * 记录行（该目录下的一条构建）。字段名沿用设计稿模板里的 `j.*`。
 * `cmdShort` / `stateLabel` / `time` / `dur` 都是**产出方拼好的文案**——与 M6 的
 * `subtitle`/`truncation` 同一条口径：组件只渲染，不在内部按 jobs 自己算。
 */
export interface WsJobRow {
  id: string
  /** 命令摘要（`Geist Mono`，单行省略）。 */
  cmdShort: string
  /** 状态文案（如「成功」「失败」「构建中」）。 */
  stateLabel: string
  /** 时间文案（如「09-13 19:29」）。 */
  time: string
  /** 耗时文案（`tabular-nums`）。 */
  dur: string
  /**
   * 状态点：**完整 class**（`statusVisual(job).dotClass`）——已含基类 `status`
   * （8px 圆 + `shrink-0`）与配色/动画，直接用 `className={dotClass}`。
   *
   * 🔴 设计稿给的是 `dot` / `dotAnim` **两个内联样式字段**（原型 `:361` 的 `lv.dot` / `lv.dotAnim`），
   * 那是原型自己的表示法。代码库里「状态 → 点」**只有一个出口**（`lib/status.ts` 的 `dotClass`），
   * 全线 8 处用法都是 `className={vis.dotClass}`，**没有第二处**用颜色 + 动画名
   * （`index.css` 的 `.status` 注释与 `DetailHeader.tsx:86` 都明写"不要再手拼"）。
   * 照设计稿抄会多出第二份「状态 → 点」映射，而两份不一致时不会有任何东西报错（§67）。
   */
  dotClass: string
  /** `data-status` 的取值：**原始状态串**（`visual.status`）。与配色无关的稳定钩子。 */
  dotStatus: string
}

/**
 * W `mobile/WsPage.tsx`。设计稿 `:117-140`（模板）/`:363-364`（数据逻辑）。
 *
 * ⚠️ **上游筛选不归这里**（team-lead C4 裁定）：平铺列表"只显示当前筛选下有可见 job 的目录"
 * 由 dev-web-shell 那侧负责；本页**只保证"拿到一个 folder 就能正确渲染"**。
 *
 * 稳定属性：`#m-ws-card` / `#m-ws-folder` / `#m-ws-rate` / `#m-ws-cwd` / `#m-ws-menu`（页头
 * 「⋯」）/ `#m-ws-rerun` / `#m-ws-newbuild` / `#m-ws-count` / `#m-ws-jobs > [data-m-ws-job]`
 */
export interface WsPageMProps {
  /** 目录名。 */
  folder: string
  /** 完整 cwd；没有记录时是空串（设计稿 `CWD[folder] || ''`）。 */
  cwd: string
  /** 成功率文案，如 `92%`（产出方按 `ok/total` 算好）。 */
  rate: string
  /** 平均耗时文案。 */
  avg: string
  /**
   * 顶部那个点的 class 与状态串（取**最近一条**记录的结论，与每行同一个来源）。
   * 一条记录都没有时对齐到 statusVisual('unknown') ⇒ 'status bg-muted-foreground' + 'unknown'。
   * 形态与每行、与列表行一致（理由见 `WsJobRow.dotClass` 那段）。
   */
  dotClass: string
  dotStatus: string
  /** 该目录的全部构建记录（产出方已排好序，`[0]` 是最近一条）。 */
  jobs: WsJobRow[]
  /**
   * 「↻ 重跑上次」。⚠️ **空守卫产出方负责**：无记录时设计稿是 `toast('没有可重跑的记录')`，
   * 不是报错也不是禁用——组件不做这个判断（它拿不到"有没有记录"之外的上下文）。
   */
  onRerun: () => void
  /** 「▶ 新构建」：外壳打开终端弹层并预填 cwd + 上次命令。 */
  onNewBuild: () => void
  /** 点某条记录 → 进 job 详情页。 */
  onPickJob: (id: string) => void
  /**
   * 页头的「⋯」：打开底部菜单（「隐藏此目录」/「复制路径」，内容由产出方按 `cwd` 拼）。
   * ⚠️ 隐藏写的同样是**完整 cwd**（与本页 `#m-ws-cwd` 显示的那一条一致）。
   */
  onOpenMenu: () => void
}

/* ════════════════════════════════════════════════════════════════════════════
 * M7 · 底部固定操作栏 + 取消 sheet
 * ════════════════════════════════════════════════════════════════════════════ */

/**
 * M7 `mobile/ActionBarM.tsx`。验收基线 14 号 §五 5.7。
 *
 * 🔴 `writesDisabled` / `writeBlockReason` **不在 §4.3 的名字表里，是 M0 加的**，
 * 理由是它已经是一条 blocker 级的既有要求（PC 侧 visual-qa 的 B3/B4）：
 * 断连（`useConnection().connected === false`）或这台机器上还没有任何记录时，
 * **写操作不可用，且必须说明原因**。移动端底部栏是**唯一的**写入口，
 * 少了这两个字段就会出现「顶栏徽标说未连接、底部栏照样能点重跑」这种自相矛盾的界面
 * （14 号 §一：两端是同一套数据、另一套外壳 ⇒ 写操作口径必须一致）。
 * 落地判据与 PC 侧完全相同：`title` 给原因、按钮禁用；`blocked` 只影响这一次请求。
 *
 * ⚠️ `canCancel` **只看"现在该不该出现取消按钮"**（进行中才出现，§5.7）；
 * 「这条已经取消了」这件事**只有一个来源**——服务端在终态事件里说 `canceled`，
 * 这里不伪造（PC 侧 `hooks/useCancel.ts` 文件头写了这条语义，代价照抄一遍都不该）。
 *
 * 稳定属性（真源与理由见文件头「稳定 id / 属性约定」）：`#m-actionbar` / `#m-action-cancel` / `#m-action-rerun` / `#m-action-term` / `#m-action-more`
 */
export interface ActionBarMProps {
  /** 进行中（且未取消）⇒ 显示「取消」。 */
  canCancel: boolean
  /** 取消请求在飞（按钮「取消中…」+ opacity .5）。 */
  cancelBusy: boolean
  /** 重跑请求在飞（按钮「发起中…」）。 */
  rerunBusy: boolean
  /** 现在写操作整体不可用（断连 / 没有记录）。 */
  writesDisabled: boolean
  /** 禁用原因（进 `title`）；null = 无原因可讲（此时不该禁用）。 */
  writeBlockReason: string | null
  onCancel: () => void
  onRerun: () => void
  /** 「在终端重跑」：打开终端弹层并预填当前 cwd / 命令（§5.7）。 */
  onTermHere: () => void
  /**
   * 第 4 颗「⋯」（**固定宽度的图标键，不参与那三个 `flex-1` 的等分**）：打开底部菜单
   * 「复制 jobId」/「复制进度链接」/「删除这条记录…」。
   *
   * ⚠️ 它**不随 `writesDisabled` 禁用**：复制两个动作在断连时照样该能用
   * （与 PC 侧 `DetailHeader` 的菜单一致——那颗菜单也从不因为断连而整体变灰）。
   * 该禁用的是菜单**里面**的删除那一行。
   */
  onOpenMenu: () => void
}

/**
 * M7 `mobile/CancelSheet.tsx`：底部 sheet（不是居中对话框，§一 那张表）。
 *
 * 🔴 文案**不可撤销**（§5.7 逐字：「……请求发给 manager，不可撤销」）——
 * 与 PC 侧 `hooks/useCancel.ts` 的确认文案是同一条语义，别改成「确定吗」。
 * ⚠️ 左边那颗按钮**不叫「取消」**（这一屏上"取消"有两个意思：取消构建 / 取消这个 sheet），
 * 设计稿给的是「继续等」。
 *
 * 稳定属性（真源与理由见文件头「稳定 id / 属性约定」）：`#m-cancel-sheet` / `#m-cancel-sheet-keep` / `#m-cancel-sheet-confirm`（另有 `#m-cancel-sheet-backdrop` / `#m-cancel-sheet-cmd`）
 */
export interface CancelSheetProps {
  open: boolean
  /** 原样命令 argv（mono 显示）；没有就不显示那一行。 */
  command: string[] | null
  busy: boolean
  onDismiss: () => void
  onConfirm: () => void
}

/**
 * 「安装到设备」底部 sheet（`mobile/InstallSheetM.tsx`，
 * `docs/todo/2026-09-20-Forge-Client-UI-APK-一键安装与参数记忆.md`）。
 *
 * 🔴 **不是纯展示组件**：与 M8 终端弹层不同，这个 sheet 自己拉设备列表/参数记忆/提交安装
 * （`hooks/useInstallFlow.ts`，PC 侧 `InstallDialog` 共用同一份）——这条数据是"这一刻插着
 * 哪些设备"，天生不该由 `useMobileModel` 预先算好塞进 props，跟 `DiagDrawer` 同一取舍。
 * 契约里只保留"打开这个 sheet 需要哪几样、关闭时通知谁"这两件事。
 *
 * 稳定属性：`#m-install-sheet`（另见组件头部注释的完整列表）。
 */
export interface InstallSheetProps {
  open: boolean
  /** 触发这次安装的构建 id；`open` 为 `false` 时可以是 `null`。 */
  jobId: string | null
  /** 要安装的那个产物（调用方保证是 apk）；`open` 为 `false` 时可以是 `null`。 */
  artifact: Artifact | null
  onDismiss: () => void
  toast: (t: string, k?: 'info' | 'error') => void
}

/* ════════════════════════════════════════════════════════════════════════════
 * M8 · 终端发起弹层
 * ════════════════════════════════════════════════════════════════════════════ */

/**
 * 命令候选行（§5.8）：左 6px 点 + mono 命令 + 右侧「时间 · 时长」（历史）或「预设」（task）。
 *
 * 用判别联合而不是"一个对象带一堆可选字段"：两类行的**右侧标签与选中后的提交方式都不同**
 * （历史 ⇒ `POST /api/builds` 带 `command`；预设 ⇒ 带 `task`），
 * 联合类型让"漏处理一类"在编译期就红。
 */
export type MobileCmdOption =
  | {
      kind: 'history'
      /** 稳定 key（用 jobId）。 */
      id: string
      /** `forge run` 之后的 argv（**不含 `forge run ` 前缀**）。 */
      command: string[]
      /** 这条历史命令的发起时刻；未知 = null。 */
      at: number | null
      /** 时长；未到终态/未知 = null。 */
      durationMs: number | null
    }
  | {
      kind: 'preset'
      /** 稳定 key（用 task 名）。 */
      id: string
      /** 工程 `.forge/config.toml` 里的 task（真源 `lib/types.ts` 的 `PresetTask`）。 */
      task: PresetTask
    }

/** 一个已知工作目录（与 PC 侧 `NewBuildDialog` 的 chips 同源、同结构）。 */
export interface CwdOption {
  cwd: string
  project: string
}

/**
 * M8 `mobile/TermSheet.tsx`。验收基线 14 号 §五 5.8。
 *
 * ⚠️ 组件**只负责表单与复制**：提交动作在外壳/M11（与 PC 侧 `NewBuildDialog` 的分工一致），
 * 所以 `onSubmit` 收到的是已 parse 好的提交体。
 *
 * `submitting` / `error` **不在 §4.3 的名字表里，是 M0 加的**：设计稿脚注逐字承诺
 * 「走 PC 版同一接口（POST rerun / builds），**受同样的命令白名单限制**」——
 * 也就是说被服务端拒绝是**预期路径**，而一个不显示拒绝原因的弹层会让用户以为点空了
 * （PC 侧同一格是 `submitError`；§㉞：说了但说错了比不说更糟）。
 * `disabledReason` 同理（B3/B4 的写操作不可用）。
 *
 * 稳定属性（真源与理由见文件头「稳定 id / 属性约定」）：`#m-sheet-term` / `[data-m-term-cwd]` / `[data-m-term-cmd]` / `#m-term-preview` / `#m-term-copy` / `#m-term-submit`
 */
export interface TermSheetProps {
  open: boolean
  cwds: CwdOption[]
  cmds: MobileCmdOption[]
  /** 当前选中的目录（受控）。 */
  cwd: string
  /** 命令输入框的原文（受控；切分为 argv 由外壳做，同 PC 侧 `splitArgv`）。 */
  cmd: string
  /** 写操作不可用的原因（断开 / 还没有记录）；null = 可用。 */
  disabledReason: string | null
  submitting: boolean
  /** 上一次提交被服务端拒绝的原因（**原样展示，不加工**）；null = 没有。 */
  error: string | null
  onClose: () => void
  onPickCwd: (cwd: string) => void
  onPickCmd: (opt: MobileCmdOption) => void
  /** 「复制命令」：复制 `$ cd <cwd> && forge run <cmd> --open` 那一整行（§5.8）。 */
  onCopy: () => void
  onSubmit: (body: { cwd: string; command?: string[]; task?: string }) => void
}

/* ════════════════════════════════════════════════════════════════════════════
 * M9 · 折叠段
 * ════════════════════════════════════════════════════════════════════════════ */

/**
 * 折叠段里的一行（§5.9）。四段的行形态不同，但**结构是同一种**：一个左侧标签 + 一个主值
 * + 一个可选的右侧次值。设计稿里的四段分别是：
 * - 耗时分段：左 = 色块 `■`（段配色）、值 = 段名、右 = 时长；
 * - 同步文件：左 = `A`/`M`/`D`、值 = 路径（**等宽**）、右 = 大小；
 * - 环境：左 = `runner`/`网络`/`记录`（52px）、值 = 描述、右 = 空；
 * - 事件：左 = 时刻（56px）、值 = 事件名（+ 补充）。
 */
export interface MobileSectionRow {
  /** 左侧标签文本。 */
  label: string
  /** 主值文本。 */
  value: string
  /** 右侧次值；空 = 不显示。 */
  right?: string
  /** 主值是否用等宽字体（路径类 true）。 */
  mono?: boolean
  /**
   * 左侧标签的配色 class（例如同步文件的 `A`/`M`/`D` 用现成的
   * `derive.ts` 的 `syncOpVisual(op).className`；耗时分段用段配色）。
   * 不传 ⇒ 用 `muted-foreground`。
   */
  labelClass?: string
  /**
   * 左侧标签的固定宽度（px）。设计稿里三段各不相同（12 / 52 / 56），
   * 不传 ⇒ 由组件按内容自适应。
   */
  labelWidth?: number
}

/** 一个折叠段（§5.9）：头部 ≥44px，展开后是若干行；`open` 受控。 */
export interface MobileSection {
  /** 稳定 key（`dur` / `files` / `env` / `ev`）。 */
  key: string
  /** 段标题（耗时分段 / 同步文件 / 环境 / 事件）。 */
  title: string
  /** 头部右侧摘要（总时长 / `N 文件 · 大小` / runner / `N 条`）。 */
  summary: string
  rows: MobileSectionRow[]
  open: boolean
  onToggle: () => void
}

/**
 * M9 `mobile/SectionsM.tsx`。验收基线 14 号 §五 5.9。
 *
 * ⚠️ 段的**数量与构成由产出方决定**（四段：耗时分段 / 同步文件 / 环境 / 事件），
 * 组件只按 `sections` 渲染——这样"某段的摘要算不出来"时是**少一段**，
 * 而不是渲染一个标题下面空着的段（后者看起来像加载失败）。
 *
 * 稳定属性：每段 `[data-m-section]` + `data-section`（`dur`/`files`/`env`/`ev`）。
 */
export interface SectionsMProps {
  sections: MobileSection[]
}

/* ════════════════════════════════════════════════════════════════════════════
 * M10 · toast
 * ════════════════════════════════════════════════════════════════════════════ */

/**
 * M10 `mobile/ToastM.tsx`。验收基线 14 号 §五 5.10（固定底部操作栏上方，
 * 前景/背景反色，2 秒后淡出）。
 *
 * ⚠️ 只做**移动端的呈现**，不做队列与去重：那些在现成的 `components/Feedback.tsx`
 * 的 `useToast` 里（PC 侧同一个 hook）。`useNotify`（系统通知）与它无关——
 * 那条口径两端共用，不在这里。
 *
 * 稳定属性：`#m-toast`。
 */
export interface ToastMProps {
  text: string
  visible: boolean
}

/* ════════════════════════════════════════════════════════════════════════════
 * M12 · 底部 sheet（「管理构建历史」：菜单 / 确认）
 *
 * ⚠️ 移动端**没有** PC 侧那套 `DropdownMenu`（`components/ui/dropdown-menu.tsx` 是桌面
 * 悬浮层）。PC 的四个「⋯」入口在移动端对应一列底部 sheet——**同一个动作、两套外壳**
 * （14 号 §一 那张表）。语义（谁能删、删除后去哪、隐藏写哪个键）**必须与 PC 同一份判据**，
 * 那是 `lib/hidden.ts` 与 `hooks/usePrefs.ts` / `hooks/useDeleteJob.ts` 的职责。
 * ════════════════════════════════════════════════════════════════════════════ */

/**
 * 底部 sheet 行首图标的**词表**（不是 `ReactNode`）。
 *
 * 🔴 为什么是字符串而不是 `ReactNode`：产出方是 `useMobileModel.**ts**`——那是个纯 `.ts` 模块
 * （本仓库的约定：判据与数据不写 JSX，元素只在 `.tsx` 里出现）。给它一个 `ReactNode`
 * 就意味着要么在那个文件里写 JSX（编译不过）、要么用 `createElement`（本仓库零先例）。
 * ⇒ 契约里放**语义名**，图标本身由 `ActionSheetM`（`.tsx`）映射——**呈现归组件、语义归产出方**，
 * 与 `ActivityCardProps.visual` 那条分工同源。
 * ⚠️ 代价：加一个新图标要同时改这里和 `ActionSheetM` 的映射表。那是**编译期**的
 * （名字写错不是"少画一个图标"，是编译失败），比"运行时静默少一个图标"好。
 */
export type ActionSheetIcon = 'hide' | 'show' | 'copy' | 'delete' | 'restore'

/**
 * 底部菜单里的一行。
 *
 * ⚠️ 五处入口共用这一种行：三个是真菜单（隐藏/复制/删除），两个是**可点的列表**
 * （「已隐藏的项目与目录」「回收站」——一行 = 一个待恢复的对象）。两类的差别只在数据，
 * 所以它们不该长出两个组件来（CLAUDE.md §67）。
 */
export interface ActionSheetItem {
  /** 稳定 key（`[data-m-sheet-item]` 的值），如 `hide-cwd` / `copy-path` / `delete`。
   * 列表类的用 `project:<名>` / `cwd:<路径>` / `job:<id>`，保证同一行在多次渲染里可寻址。 */
  key: string
  label: string
  /** 右侧的次要说明（如「恢复显示」「删除于 09/14 · 1.1 MB」）；null = 不渲染那一格。 */
  hint?: string | null
  /** 行首图标（语义名，见 [`ActionSheetIcon`]）；不传 ⇒ 这一行只有文字。 */
  icon?: ActionSheetIcon
  /** 危险动作（删除）：语义色标红。 */
  destructive?: boolean
  disabled?: boolean
  /** 禁用原因——**行内渲染**，不只进 `title`（触屏没有 hover，只给 title 等于不给）。 */
  disabledReason?: string | null
  /** 这一行正在飞（如「还原中…」）：禁用 + 半透明；有任一行在飞时遮罩不再可 dismiss。 */
  busy?: boolean
  onSelect: () => void
}

/**
 * M12a `mobile/ActionSheetM.tsx`：通用底部菜单（遮罩 + `rounded-t-2xl` 面板 + 安全区，
 * 取自 `CancelSheet.tsx` 那条既有形态）。
 *
 * ⚠️ 它**不**复用 `CancelSheet` 本身：后者的文案与锚点（`#m-cancel-sheet*`、「继续等」/
 * 「取消构建」、那句「不可撤销」）是 M7 的验收基线，语义也不同（取消构建的专用确认）。
 *
 * 稳定属性：`#m-action-sheet` / `#m-action-sheet-backdrop` / `#m-action-sheet-title` /
 * `#m-action-sheet-note` / `#m-action-sheet-cancel` / `[data-m-sheet-item]`（值为 `key`；
 * 行状态进 `data-state="idle|busy"`、`data-variant="normal|destructive"`，约定 ③）。
 */
export interface ActionSheetMProps {
  /** 面板标题；null = 不渲染那一行（如首页目录行那种"点开就知道是什么"的场景）。 */
  title: string | null
  /** 标题下的补充说明（回收站的总占用、「正在读回收站…」、「回收站是空的」…）。 */
  note?: string | null
  items: ActionSheetItem[]
  onDismiss: () => void
}

/**
 * M12b `mobile/ConfirmSheetM.tsx`：通用底部确认 sheet。
 *
 * 🔴 **它存在是因为「删除」需要一个自己的确认**：`hooks/useDeleteJob.ts` 的 `ask` 会带上
 * 它自己的标题/正文/确认键文案（`ConfirmOptions`），而 `CancelSheet` 的文案是**写死的**
 * （「取消这次构建？」+「继续等」+「取消构建」）。把取消那条通路上的 `ask` 直接给删除用，
 * 用户会在一个写着"取消构建"的框里按下"删除"——**说了但说错了**（CLAUDE.md §㉞）。
 * ⇒ 外壳给两个消费方各配一个 ask 适配器：`useCancel` 走 `CancelSheet`（契约冻结），
 * `useDeleteJob` 走这里。
 *
 * 稳定属性：`#m-confirm-sheet` / `#m-confirm-sheet-backdrop` / `#m-confirm-sheet-msg` /
 * `#m-confirm-sheet-cancel` / `#m-confirm-sheet-ok`（状态进 `data-variant`）。
 */
export interface ConfirmSheetMProps {
  title: string
  /** 正文（可能多行：命令 + cwd + 说明，由产出方拼好）。 */
  message: string
  confirmLabel: string
  /** 左边那颗键的文案；null ⇒ 用「取消」（与 `ConfirmOptions.cancelLabel` 同义）。 */
  cancelLabel?: string | null
  /** 危险动作走 destructive（10% 底 + 红字，与 `CancelSheet` 的确认键同一套类串）。 */
  tone?: 'default' | 'destructive'
  onDismiss: () => void
  onConfirm: () => void
}

/* ════════════════════════════════════════════════════════════════════════════
 * M11 · 数据接线层
 * ════════════════════════════════════════════════════════════════════════════ */

/**
 * 「没有进行中的构建」引导卡（§5.2 的设计稿原文：`sc-if noActive`）。
 *
 * 🔴 **这条是 M0 契约设计阶段的遗漏**（2026-09-13 视觉验收的 B3）：§5.2 要求这个场景有引导卡
 * （说明 + 可复制的命令块），而 `HomeMProps` 当时只有 `active`/`lists` 两个字段 ⇒
 * **不是哪个模块没实现，是这个场景根本没有被纳入契约**。契约漏字段的代价：
 * 组件作者各自照着 §五 做，谁都不会去做一个"契约里不存在的卡片"。
 *
 * ⚠️ 触发条件是**没有进行中的构建**（不是"没有任何记录"）：有历史记录、只是此刻没在跑，
 * 这张卡也要出现——它教的是"怎么发起下一轮"（设计稿的说明文字就是这么写的）。
 * ⚠️ 文案（标题/说明/`$ ` 前缀/复制图标）**归组件**（设计稿逐字），契约只给**数据**：
 * 要展示与复制的那条命令。
 */
export interface GuideCardMProps {
  /**
   * 要展示并复制的整条命令，**已含 `forge run ` 前缀与 ` --open` 后缀**。
   * 来源：最近一条记录的 `command`（没有记录时用设计稿的示例命令，见 M11 的注释）。
   */
  command: string
  onCopy: () => void
}

/** 首页页的整份数据。 */
export interface HomeMProps {
  /** 「正在进行」卡片，按列表顺序（新的在前）。空数组 = 没有进行中的构建 ⇒ `guide` 非空。 */
  active: ActiveCardProps[]
  /** 没有进行中的构建时的引导卡；有进行中时为 `null`（组件据此**整卡不渲染**，不是隐藏）。 */
  guide: GuideCardMProps | null
  lists: HomeListsMProps
}

/** 进度页的整份数据。 */
export interface JobPageMProps {
  head: JobHeadMProps
  cards: StatusCardsMProps
  log: LogPaneMProps
  action: ActionBarMProps
  sections: MobileSection[]
  cancelSheet: CancelSheetProps
  installSheet: InstallSheetProps
}

/**
 * 「管理构建历史」在移动端的两层浮层。
 *
 * ⚠️ 两个字段都是"null = **不渲染**"（不是隐藏）：底部 sheet 要盖住整屏，藏在 DOM 里
 * 只会让"该不该出现"这件事失去断言（`LogPaneMProps.filter` 那条 v2 返工过的同族约定）。
 * 两者同时最多只有一个非空——它们都由用户点出来，而点第二个之前必须先把第一个关掉。
 */
export interface HistoryLayerMProps {
  /** 底部菜单 / 可点列表（首页目录行、工作目录页头、详情页底栏、已隐藏、回收站）。 */
  sheet: ActionSheetMProps | null
  /** 删除确认。它的内容来自 `hooks/useDeleteJob.ts` 的 `ask` 入参，不是这里拼的。 */
  confirm: ConfirmSheetMProps | null
}

/**
 * M11 `mobile/useMobileModel.ts` 的**返回值**——也就是设计稿里那个 `sel` 大对象
 * （本文件按"两套外壳"的说法把它命名为 `MobileModel`）。
 *
 * 🔴 这是 M1–M10 与 M11 唯一的汇合面：`M1`–`M10` 各自收自己那一份 props，
 * M11 产出这一整份。两边在集成阶段第一次相遇，而那时双方都该已经各自绿灯（§4.4）。
 *
 * ⚠️ `job` 为 null 表示"当前没有选中任何构建"（首页态）——**这不是加载中**；
 * 加载中与"选中了一条但详情还没回来"的区分由 `JobPageMProps` 内部的各字段自己表达
 * （例如 `head.sel` 已经在手上，但 `cards`/`log` 还是空的）。
 */
export interface MobileModel {
  /** 当前在哪一级页面（首页 ⇄ 进度页 ⇄ 工作目录页，靠返回键回退，§一）。 */
  view: 'home' | 'job' | 'ws'
  /**
   * 顶栏 props。
   *
   * 🔴 `onOpenDiag` 在**这一份**里是可选：排障整页的开关是**外壳自己的状态**
   * （`MobileApp` 的 `diagOpen`，它不进 model —— 那一页没有深链、也不该在刷新后留着），
   * 所以 model 对它没有意见，由外壳在摊到组件时补上（`<TopBarM {...model.top} onOpenDiag={…} />`）。
   * 组件自己的 `TopBarMProps` 里它仍是**必填**：那个组件永远渲染那个按钮，
   * 少传就是一个点不动的死按钮，而"按钮在但不响应"没有任何东西会报错。
   */
  top: Omit<TopBarMProps, 'onOpenDiag'> & { onOpenDiag?: () => void }
  home: HomeMProps
  job: JobPageMProps | null
  /**
   * W 工作目录详情页的整份数据；**不在这一页时是 `null`**（外壳据此整页不渲染，不是隐藏）。
   * 产出方是 `mobile/ws-model.ts` 的 `buildWsPageProps`（纯函数，可脱离 React 单测）。
   *
   * ⚠️ 与 `home` 的区别：`home` 恒有值（首页随时可渲染），`ws` 只在选中了某个目录时有值
   * ——"哪个目录"是外部输入，没有合理的默认值可给（也没有"默认工作目录"这个概念）。
   */
  ws: WsPageMProps | null
  term: TermSheetProps
  toast: ToastMProps
  /** 「管理构建历史」的两层浮层（M12）。 */
  history: HistoryLayerMProps
  /** `/api/health` 的主机名 / forge 版本（best-effort，拿不到就是 `null`）。 */
  hostname: string | null
  version: string | null
  /**
   * `jobId` → 那条记录的工作目录（找不到就是 `null`）。
   *
   * 排障整页用它决定**自检读哪个工程**：入口可能在详情页（那时选中的那条就是答案），
   * 也可能在首页顶栏（那时没有选中任何构建）。**读的是列表而不是详情快照**——
   * 详情页没打开时那个快照根本不存在（与 PC 侧 `App.tsx` 传 `jobs.find(...)?.cwd` 同一个口径）。
   */
  cwdOfJob: (jobId: string | null) => string | null
  /**
   * toast（与 `components/Feedback` 的 `useToast().show` 同一形态）。
   * ⚠️ 它是**函数**，与 `toast: ToastMProps`（那一格的当前文案）是两件事——后者被
   * `<ToastM {...model.toast} />` 摊掉，不能再往里塞一个同名的函数字段。
   */
  showToast: (text: string, kind?: 'info' | 'error') => void
}
