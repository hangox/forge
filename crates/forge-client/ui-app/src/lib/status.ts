/**
 * job 状态的读法 + 侧栏分组的两条纯逻辑。
 *
 * 逐字搬自旧页面 `ui/index.html`（`statusOf` / `TERMINAL` / `pickRerunSource`）。
 */

import type { Job } from './types'

/** 终态集合：不在里面的状态 + 最后事件超过 10 分钟 ⇒ 推断「疑似中断」。 */
export const TERMINAL = new Set(['succeeded', 'failed', 'expired', 'canceled'])

/** 状态值全集（决定 `st-*` 类名；未知值走 `st-unknown` 灰点）。 */
export function statusOf(j: Job): string {
  return j.status || j.childState || 'unknown'
}

/** 最后一条事件超过 10 分钟且未到终态 ⇒ 进程多半被 kill 了（kill 连 error 事件都发不出）。 */
export const STALE_AFTER_MS = 600000

export function isStale(j: Job, nowMs: number): boolean {
  if (TERMINAL.has(statusOf(j))) return false
  // 🔴 `lastEventAt` 与 `lastEventAtMs` 是**两个字段，不是同一个东西的两种拼法**：
  //   - `lastEventAtMs` 是 meta.json 里的原文（真实接收时刻，含 log 行）；
  //   - `lastEventAt` 是**列表接口**额外算出来的（优先取前者，旧 meta 缺前者时退到 mtime）。
  // **详情接口返回的是 meta 原文，里面只有 `lastEventAtMs`**（实测 job_8_Fel_KN1CRn：
  // `{"status":"failed",…,"lastEventAtMs":1789131982369}`，没有 `lastEventAt`）。
  // ⇒ 只读后者的后果是**详情页永远判不出「疑似中断」**：一个 12 小时没有事件的构建，
  //   侧栏写着「疑似中断」，同一屏的详情头部却还是「构建中」并在脉冲、构建段一直计时。
  //   （2026-09-12 visual-qa 的 B1；侧栏正确是因为它吃的是列表接口。）
  // 优先取 `lastEventAtMs`：它是原始值，永远不会是 mtime 冒充的"假新鲜"。
  const at = j.lastEventAtMs ?? j.lastEventAt
  if (!at) return false
  return nowMs - at > STALE_AFTER_MS
}

/**
 * 该分组下「时间最新**且有 command**」的那条 —— 按工作目录发起构建时的命令来源。
 *
 * 不能只取最新一条：提交阶段就失败的记录没有 command（rerun 会 409）。
 * ⚠️ 失败的构建**不跳过**——失败的命令也是用户想重试的那个（team-lead 裁定）。
 */
export function pickRerunSource(list: Job[]): Job | null {
  let best: Job | null = null
  for (const j of list) {
    // 🔴 跳过**前端乐观插入**的行：它的 id 是本地的，拿去 rerun 会 404
    //（而 404 与"那条记录本来就重跑不了"在界面上长得一样）。
    if (j.optimistic) continue
    if (!j.command || !j.command.length) continue
    if (!best || (j.startedAt || 0) > (best.startedAt || 0)) best = j
  }
  return best
}

/* ════════════════════════════════════════════════════════════════════════════
 * 状态 → 颜色 / 徽标（v2 设计稿 §5.2）
 *
 * 这一层是**纯函数**：给定状态（+ 两个 job 级标志），返回该用哪些 class 和什么文案。
 * 为什么不让每个组件自己写 if：状态到颜色的映射是**数据语义**，写散了之后
 * 「侧栏把失败画成灰的、详情页画成红的」这种不一致不会有任何东西报错。
 * ════════════════════════════════════════════════════════════════════════════ */

/**
 * `JobStatus` 的全部 serde 字面量。
 * 真相源是 `crates/forge-client/src/ide/file_sink.rs` 的 `job_status_str()`——
 * 那是穷尽 match，**它加一个变体时这里不会有任何东西报错**，只会静默走
 * `statusVisual` 的 `unlisted` 分支（界面上显示原始英文状态名）。
 * 配套单测里有一条断言「枚举集与文案表一一对应」，改动时先看它。
 */
export const JOB_STATUSES = [
  'waiting',
  'leased',
  'syncing',
  'ready',
  'queued',
  'assigned',
  'running',
  'succeeded',
  'failed',
  'expired',
  'canceled',
  'uncertain',
] as const

export type JobStatus = (typeof JOB_STATUSES)[number]

/**
 * 视觉分组。设计稿 §5.2 给了六行（进行中 / 排队 / 成功 / 失败 / 疑似中断 / 已取消），
 * 后面两个是**本实现补的**，因为设计稿没有覆盖到真实存在的两种取值：
 * - `unknown`：记录里根本没有 status/childState（`statusOf()` 的兜底）
 * - `unlisted`：来了一条**枚举表里没有**的状态。它是独立的一类，
 *   不会被静默塞进上面任何一类（CLAUDE.md §117）
 */
export type StatusTone =
  | 'active'
  | 'queued'
  | 'ok'
  | 'failed'
  | 'warn'
  | 'canceled'
  | 'unknown'
  | 'unlisted'

export interface StatusVisual {
  /** 规范化后的原始状态字符串（`unlisted` 时就是服务端给的那个值）。 */
  status: string
  tone: StatusTone
  /**
   * **这条构建被判定为「疑似中断」**。
   *
   * 🔴 调用方要用这个字段，**不要拿 `label === '疑似中断'` 当判据**——那是拿文案当布尔，
   * 改一次文案（哪怕只是加个空格）就会让所有依赖它的地方**静默失去这块徽标**，
   * 而界面看起来只是"这次没显示"，不会有任何东西报错（2026-09-11 审阅 F2 指出）。
   */
  stale: boolean
  /** 徽标文案。 */
  label: string
  /**
   * 状态点的完整 class（**已含基类 `status` 与动画**，直接 `className={dotClass}` 即可）。
   * 基类 `status` 给尺寸/形状（`size-2 rounded-full`），配色/动画在这里追加。
   */
  dotClass: string
  /** 徽标的**配色** class。尺寸/圆角/`border` 宽度由 shadcn `Badge` 基类提供。 */
  badgeClass: string
  /** 列表行尾那个 10px 小标签的文案；没有则为 null。 */
  tag: string | null
}

/** job 级的两个标志：都不是 status 本身，但都会改写它的视觉。 */
export interface StatusFlags {
  /** `job.pending` —— 记录落在 `history/pending/<runId>/`，永远不会 promote 成正式 job。 */
  pending?: boolean
  /** `isStale(job, now)` —— 疑似中断。 */
  stale?: boolean
}

const DOT_BASE = 'status'

/**
 * 「已经有结论」的 5 个状态 —— **全项目唯一的定义**。
 * `statusVisual` 的 `stale` 守卫与侧栏的趋势条/成功率都走它（判定与配色共用，见 `TREND_OF`）。
 *
 * 🔴 它比 `TERMINAL` 多一个 `uncertain`，这个差别是本文件里最容易再次搞错的地方：
 * `TERMINAL` 是 v1 的 `isStale()` 共用的常量，里面**没有** `uncertain`。
 * **不要往它里面加**：改了会动到旧版侧栏对历史记录的判断，超出"只加不改"的范围。
 * （2026-09-11 实测：本机历史里有 15 条 `uncertain` 记录，不是假设场景。）
 *
 * ⚠️ 上一版 `statusVisual` 的守卫直接写的 `!TERMINAL.has(status)`，于是
 * `statusVisual('uncertain', {stale:true})` 返回「疑似中断」——而当时那条回归测试
 * 列的终态集合**正好抄了 TERMINAL 的字面量**，所以全绿。
 * 测试已改成独立写下两份分类，见 `status.test.ts`。
 *
 * ⚠️ 与 `TERMINAL` 的关系：这里写成**显式列表**（而不是 `[...TERMINAL, 'uncertain']`），
 * 是为了让"哪几个算有结论"是一个能被人读到、能被测试钉住的清单；
 * 代价是两份清单可能漂移——所以单测里有一条 `TERMINAL ⊆ CONCLUDED` 的断言，
 * 谁往 `TERMINAL` 里加东西，那条会红，逼人回来回答"它算不算有结论"。
 */
export const CONCLUDED_VALUES = ['succeeded', 'failed', 'expired', 'canceled', 'uncertain'] as const

export type ConcludedStatus = (typeof CONCLUDED_VALUES)[number]

export const CONCLUDED_STATUSES = new Set<string>(CONCLUDED_VALUES)

/*
 * 🔴 **这 5 个字面量在全仓只写这一份**（2026-09-12 收口；此前有三份，各写各的）。
 * 另外两个问的是**同一件事**，所以都从这份派生、不再各列一遍：
 *   - `lib/stages.ts` 的 `STAGE_TERMINAL`：「阶段条还会不会推进」；
 *   - `lib/log-view.ts` 的 `isTerminalStatus()`：「还会不会有日志」。
 * 它们的共同点就是这里这个集合的定义 —— **不会再有新事件到达**。
 * ⚠️ 与 `TERMINAL`（4 值，同样只写这一份）的差别是**另一件事**，别混：
 * `TERMINAL` 回答「还能不能推断它卡住了」，所以不含 `uncertain`
 *（已经是"知道它出事了"，再叠一句"疑似中断"没意义）。
 * ⇒ 两个集合都留着，`status.test.ts` 有一条 `TERMINAL ⊆ CONCLUDED` 钉住关系。

/** 类型收窄用（`statusOf()` 返回的是 `string`，不是 12 个字面量的联合）。 */
function isConcluded(status: string): status is ConcludedStatus {
  return (CONCLUDED_VALUES as readonly string[]).includes(status)
}

const VISUAL = {
  /** 提交中 / 同步中 / 构建中：ok 点（脉冲）+ ok-active 实底徽标（两主题对比度均 ≥4.5:1，与成功态淡绿区分）。 */
  active: {
    tone: 'active',
    dotClass: `${DOT_BASE} bg-ok animate-pulse`,
    badgeClass: 'bg-ok-active text-ok-active-foreground border-transparent',
  },
  /** 排队中：**不用黄**（黄在这套语义里专属"需要注意"，排队是正常态）。 */
  queued: {
    tone: 'queued',
    dotClass: `${DOT_BASE} bg-muted-foreground`,
    badgeClass: 'bg-secondary text-foreground border-border',
  },
  ok: {
    tone: 'ok',
    dotClass: `${DOT_BASE} bg-ok`,
    badgeClass: 'bg-ok/14 text-ok border-transparent',
  },
  failed: {
    tone: 'failed',
    dotClass: `${DOT_BASE} bg-destructive`,
    badgeClass: 'bg-destructive/10 text-destructive border-transparent',
  },
  /** 疑似中断：warn 三件套（bg/bd/前景）。 */
  warn: {
    tone: 'warn',
    dotClass: `${DOT_BASE} bg-warn`,
    badgeClass: 'bg-warn-bg text-warn border-warn-bd',
  },
  /** 已取消：点用 warn，但徽标是**中性的**（`bg-secondary` + border），前景才用 warn。 */
  canceled: {
    tone: 'canceled',
    dotClass: `${DOT_BASE} bg-warn`,
    badgeClass: 'bg-secondary text-warn border-border',
  },
  unknown: {
    tone: 'unknown',
    dotClass: `${DOT_BASE} bg-muted-foreground`,
    badgeClass: 'bg-secondary text-muted-foreground border-border',
  },
} as const satisfies Record<Exclude<StatusTone, 'unlisted'>, Omit<StatusVisual, 'status' | 'label' | 'tag' | 'stale'>>

/**
 * 状态 → 视觉。**逐状态列举，没有兜底分支**（CLAUDE.md §117）：
 * 「枚举表里没有的取值」是一个**显式分支**（`unlisted`），
 * 它的徽标文案就是服务端给的原始字符串——所以它不会被静默画成某个已知状态的样子，
 * 用户看得见"来了个我们不认识的状态"。
 *
 * ⚠️ 拆成两层（本函数 + 内层 `visualOf`）是因为 `stale` 是**唯一一个会整条覆盖视觉**的修饰：
 * 让它单独在外面套一层，内层就只需要回答"这个状态本身长什么样"，
 * 12 个分支也就不用各写一遍 `stale: false`（写 12 遍就一定会有人漏）。
 */
export function statusVisual(status: string, flags: StatusFlags = {}): StatusVisual {
  // 疑似中断优先：最后一条事件超过 10 分钟、且这条构建**还没有结论**。
  // （`isStale` 自己已经排除了终态，这里再挡一次是因为本函数是公开的纯函数，
  //   不能依赖调用方一定用了 `isStale()`——而且 `isStale` 的排除集合与这里**不同**，
  //   见 `CONCLUDED_STATUSES` 的注释。）
  if (flags.stale && !CONCLUDED_STATUSES.has(status)) {
    return { status, ...VISUAL.warn, stale: true, label: '疑似中断', tag: '疑似中断' }
  }
  return { ...visualOf(status, !!flags.pending), stale: false }
}

/** 状态本身长什么样（不含 `stale` 这一层覆盖）。 */
function visualOf(status: string, pending: boolean): Omit<StatusVisual, 'stale'> {

  switch (status) {
    case 'running':
      return { status, ...VISUAL.active, label: '构建中', tag: null }
    case 'syncing':
      return { status, ...VISUAL.active, label: '同步中', tag: null }
    // 「提交」段（D2 五段阶段条的第一段，§5.1 的映射表把 Waiting/Leased 归到"提交"）
    // 与 running / syncing 是**同一档**：交接文档 §5.2 明写「提交中 / 同步中 / 构建中」
    // 共用 primary + 脉冲。
    // ⚠️ 别按直觉把这两个塞进「排队」档——那会造成三方矛盾：
    // 顶栏计数说它"排队"、状态点画成灰的、而详情页阶段条说"提交"。
    case 'waiting':
    case 'leased':
      return { status, ...VISUAL.active, label: '提交中', tag: null }

    // 「排队」档**只**剩这三个：它们对应阶段条的"排队"段（§5.1 的 Ready/Queued/Assigned）。
    case 'ready':
    case 'queued':
    case 'assigned':
      return { status, ...VISUAL.queued, label: '排队中', tag: null }

    case 'succeeded':
      return { status, ...VISUAL.ok, label: '成功', tag: null }

    case 'failed':
      // 提交阶段就失败：文案不同，且行尾多一个 10px 红字标签（设计稿 §5.2）。
      return pending
        ? { status, ...VISUAL.failed, label: '提交失败', tag: '提交失败' }
        : { status, ...VISUAL.failed, label: '失败', tag: null }

    // `expired`（租约过期）在设计稿的六行之外。归到失败族，因为对用户而言结论一样
    // ——这次构建没有产物。**不复用 `failed` 的文案**：把"过期"说成"失败"会掩盖
    // 「机器/manager 掉线」和「编译报错」的区别，而这两件事该做的下一步完全不同。
    case 'expired':
      return { status, ...VISUAL.failed, label: '已过期', tag: null }

    case 'canceled':
      return { status, ...VISUAL.canceled, label: '已取消', tag: null }

    // `uncertain` 同样是设计稿之外的取值：manager 报了"结果不确定"。
    case 'uncertain':
      return { status, ...VISUAL.warn, label: '结果未知', tag: null }

    // `unknown` = 记录里既没有 status 也没有 childState。
    // 但**正在提交**（pending 且还没有状态）走的也是这一支——那是"提交中"，
    // 不是"无状态"：侧栏乐观插入的那条记录就是它。
    case 'unknown':
      return pending
        ? { status, ...VISUAL.active, label: '提交中', tag: null }
        : { status, ...VISUAL.unknown, label: '无状态', tag: null }
  }

  // 走到这里说明服务端给了一个枚举表里没有的状态。**不兜底成任何一种已知视觉**：
  // 文案原样显示服务端值，`tone` 标成 `unlisted` 让调用方/测试能识别。
  return { status, ...VISUAL.unknown, label: status || '未知状态', tag: null, tone: 'unlisted' }
}

/** `statusVisual` 的 job 版：把 `pending` / `isStale` 两个标志一并算上。 */
export function jobVisual(j: Job, nowMs: number): StatusVisual {
  return statusVisual(statusOf(j), { pending: !!j.pending, stale: isStale(j, nowMs) })
}

/**
 * 「正在进行 / 排队中」的**唯一判定**：顶栏计数与总览的「正在进行」列表共用它。
 *
 * ⚠️ 拆成两个函数（而不是让两边各写一遍 filter）是有意的：同一个屏幕上
 * 「进行中 3」和列表里 2 行**看起来都正常**，只有数一遍才知道对不上。
 *
 * 三个刻意的排除，都对应一种"看起来在跑其实没有"：
 * - **疑似中断不算**：最后事件超过 10 分钟的多半已经被 kill。
 * - **终态不算**（tone 自然排除）。
 * - **正在提交的不算**（pending 且还没有状态 ⇒ tone 是 `unknown`）：它还没有 jobId。
 */
export function activeJobs(jobs: Job[], nowMs: number): { running: Job[]; queued: Job[] } {
  const running: Job[] = []
  const queued: Job[] = []
  for (const j of jobs) {
    if (isStale(j, nowMs)) continue
    const tone = statusVisual(statusOf(j)).tone
    if (tone === 'active') running.push(j)
    else if (tone === 'queued') queued.push(j)
  }
  return { running, queued }
}

/** 顶栏那行「N 个构建进行中 · M 个排队」的数字。判定见 `activeJobs`。 */
export function countActive(jobs: Job[], nowMs: number): { running: number; queued: number } {
  const a = activeJobs(jobs, nowMs)
  return { running: a.running.length, queued: a.queued.length }
}

/* ════════════════════════════════════════════════════════════════════════════
 * 总览（Dashboard）的派生量
 *
 * 全部是纯函数、全部只吃 `/api/jobs` 的列表——**总览页不额外发任何请求**（唯一的例外是
 * 「历史占用」那一格：它的数来自 `/api/history/usage`，由外壳拉一次传进 Dashboard）。
 * ⚠️ 这里刻意**不做**的一件事：不猜同步模式/字节（meta 里没有；它在事件流与 `sync-files.json` 里，
 * 而总览表的原则是"逐行不额外发请求"）——这一条**是未记录进 13 号豁免清单的偏差**
 * （2026-09-12 查明：出处只有这条注释与 Dashboard 的同名注释），待裁定。
 * 🔴 另一件**已过期、别再照它判断**：这里原写着「不读磁盘占用（要 `/api/history/usage`，
 * 同属 2B）」。那个接口**早就在**（侧栏底栏一直在用它），2026-09-12 已作为 KPI 第五格接上
 * （visual-qa M11）。⇒ **"数据源还不存在"这种话会过期，而过期的它会让下一轮验收
 * 把一个已存在的功能当成"缺数据源"放过**——写这类注释时带上来源与日期。
 * ════════════════════════════════════════════════════════════════════════════ */

/**
 * 「今日」的起点：**浏览器本地时区**的自然日 00:00（13 号 §5.1 定的口径）。
 *
 * ⚠️ 不要用 `toISOString().slice(0,10)` 那种 UTC 口径：页面展示的是本机数据，
 * 用户的"今天"就是他的今天。用 UTC 的话，东八区晚上 8 点之后建的构建会被算进"明天"。
 */
export function startOfLocalDay(nowMs: number): number {
  const d = new Date(nowMs)
  d.setHours(0, 0, 0, 0)
  return d.getTime()
}

/**
 * 成功构建的耗时（ms）。**不是 succeeded、或两端时间戳缺失/倒挂 ⇒ null**。
 *
 * 抽出来是因为它有两个消费者（总览的 KPI 与侧栏工作目录卡），两处必须同口径——
 * 「平均耗时」被一次失败构建拉偏、或把没结束的构建当成 0 秒，都是看起来合理的错数。
 */
export function succeededDurationMs(j: Job): number | null {
  if (statusOf(j) !== 'succeeded') return null
  const s = j.startedAt || 0
  const d = j.finishedAt || 0
  if (!s || !d || d < s) return null
  return d - s
}

export interface DashboardKpis {
  active: number
  /** 进行中的状态文案（如「构建中 · 同步中」）；没有进行中的构建时是 `—`。 */
  activeLabels: string
  todayBuilds: number
  /** 今天涉及的工作目录数（去重）。 */
  todayCwds: number
  todaySucceeded: number
  /** 今天**已到终态**的构建数。分母只算终态——进行中的不能算进成功率分母。 */
  todayTerminal: number
  /** 今日成功率 0..1；今天还没有终态构建时是 **null**（不是 0——0 会被读成"全挂了"）。 */
  todaySuccessRate: number | null
  /** 平均耗时（毫秒）：只算 succeeded 的 `finishedAt − startedAt`（13 号 §5.1）。 */
  avgDurationMs: number | null
  avgSamples: number
}

export function dashboardKpis(jobs: Job[], nowMs: number): DashboardKpis {
  const dayStart = startOfLocalDay(nowMs)
  const { running, queued } = activeJobs(jobs, nowMs)

  let todayBuilds = 0
  let todaySucceeded = 0
  let todayTerminal = 0
  const cwds = new Set<string>()
  let durSum = 0
  let durCount = 0

  for (const j of jobs) {
    const started = j.startedAt || 0

    // 平均耗时：只算成功构建，且两端都有值。
    // ⚠️ 失败/取消的耗时会把平均值拉偏（13 号 §5.1 的原话）。口径与侧栏工作目录卡共用
    // `succeededDurationMs`，两处不会各算一份。
    const dur = succeededDurationMs(j)
    if (dur != null) {
      durSum += dur
      durCount++
    }

    if (!started || started < dayStart) continue
    todayBuilds++
    if (j.cwd) cwds.add(j.cwd)
    if (TERMINAL.has(statusOf(j))) {
      todayTerminal++
      if (statusOf(j) === 'succeeded') todaySucceeded++
    }
  }

  // 进行中的文案：去重后按出现顺序排（三条 running 不该显示成「构建中 · 构建中 · 构建中」）。
  const labels: string[] = []
  for (const j of [...running, ...queued]) {
    const label = statusVisual(statusOf(j)).label
    if (!labels.includes(label)) labels.push(label)
  }

  return {
    active: running.length + queued.length,
    activeLabels: labels.length ? labels.join(' · ') : '—',
    todayBuilds,
    todayCwds: cwds.size,
    todaySucceeded,
    todayTerminal,
    todaySuccessRate: todayTerminal ? todaySucceeded / todayTerminal : null,
    avgDurationMs: durCount ? Math.round(durSum / durCount) : null,
    avgSamples: durCount,
  }
}

/* ════════════════════════════════════════════════════════════════════════════
 * 侧栏：搜索 / 筛选 / 工作目录卡的派生量（13 号 §四 阶段 2F）
 *
 * 全部是纯函数、只吃 `/api/jobs` 的列表 —— **侧栏不额外发任何请求**。
 * ════════════════════════════════════════════════════════════════════════════ */

export const SIDEBAR_FILTERS = ['all', 'running', 'failed', 'succeeded'] as const
export type SidebarFilter = (typeof SIDEBAR_FILTERS)[number]

/** chips 上的文案。 */
export const SIDEBAR_FILTER_LABEL: Record<SidebarFilter, string> = {
  all: '全部',
  running: '进行中',
  failed: '失败',
  succeeded: '成功',
}

/**
 * 一条构建是否命中某个筛选。
 *
 * ⚠️ 判定全部走 `jobVisual`（同一份视觉数据），不在这里另写一套状态集合——
 * 否则"状态点画成红的、筛到'成功'里去了"这类不一致迟早会出现。
 *
 * ⚠️ **`已取消` / `结果未知` 只出现在「全部」**（设计稿的四个 chip 没有它们的位置）。
 * 这是**有意的**：把取消算进"失败"会让失败数虚高，算进"成功"更不对。
 * 想要它们时用「全部」+搜索。
 */
export function matchesFilter(j: Job, filter: SidebarFilter, nowMs: number): boolean {
  const v = jobVisual(j, nowMs)
  switch (filter) {
    case 'all':
      return true
    // 「进行中」= 有 tone 在跑或排队。`stale` 的 tone 是 `warn`，天然落选。
    case 'running':
      return v.tone === 'active' || v.tone === 'queued'
    // 「失败」= 失败族 **或** 疑似中断（后者对用户而言同样是"这次没成，得看看"）。
    case 'failed':
      return v.tone === 'failed' || v.stale
    case 'succeeded':
      return v.tone === 'ok'
  }
}

/** 搜索：大小写不敏感，匹配 命令 / 目录 / id / 项目。空串一律命中。 */
export function matchesQuery(j: Job, query: string): boolean {
  const q = query.trim().toLowerCase()
  if (!q) return true
  const hay = [j.command?.join(' ') || '', j.cwd || '', j.id, j.project || ''].join(' ').toLowerCase()
  return hay.includes(q)
}

/** 四个 chip 各自的命中数（**在同一份「已按搜索过滤」的列表上算**，见调用处注释）。 */
export function filterCounts(jobs: Job[], nowMs: number): Record<SidebarFilter, number> {
  const out = { all: jobs.length, running: 0, failed: 0, succeeded: 0 }
  for (const j of jobs) {
    for (const f of SIDEBAR_FILTERS) {
      if (f !== 'all' && matchesFilter(j, f, nowMs)) out[f]++
    }
  }
  return out
}

/** 趋势条一格的颜色语义（对应设计稿 `trendColors` 的 1/0/2）。 */
export type TrendCell = 'ok' | 'failed' | 'warn'

/** 趋势条格数（13 号 §5.1：与成功率同一批，取最近 10 次**已有结论**的构建）。 */
export const TREND_SIZE = 10

export interface WorkspaceStats {
  /** 最近 `TREND_SIZE` 次已有结论的构建，**新的在前**（与列表同序）。 */
  trend: TrendCell[]
  /** 同一批的成功率 0..1；这批里一条都没有时是 **null**（不是 0——0 会被读成"全挂了"）。 */
  successRate: number | null
  succeeded: number
  /** 已有结论的条数（成功率的分母）。 */
  concluded: number
  /** 平均耗时（ms）：只算成功的 `finishedAt − startedAt`；没有样本时 null。 */
  avgDurationMs: number | null
  avgSamples: number
}

/**
 * 趋势条配色。**穷尽映射**（`satisfies Record<ConcludedStatus, TrendCell>`）：
 * 加一个「已有结论」的状态却忘了给它配色 ⇒ **编译失败**；反过来多写一个不在
 * `CONCLUDED_VALUES` 里的键也编译失败（`satisfies` 对字面量会做多余属性检查）。
 *
 * ⚠️ 上一版它是 `Record<string, TrendCell>` + 运行期 `if (cell)`，而注释却写着
 * "新状态会出现 undefined"——**注释与代码不一致**：真实行为是新状态被**静默丢弃**
 * （趋势条少一格、成功率分母也不含它），不会有任何东西报错。
 * 现在判定与配色共用同一张表，"能进趋势条"和"算进成功率"在结构上不可能分叉。
 */
const TREND_OF = {
  succeeded: 'ok',
  failed: 'failed',
  expired: 'failed',
  canceled: 'warn',
  uncertain: 'warn',
} as const satisfies Record<ConcludedStatus, TrendCell>

/**
 * 工作目录卡的三个数字 + 趋势条。
 *
 * ⚠️ **趋势条与成功率必须是同一批**（13 号 §5.1 明写）——分开取"最近 10 次"和"所有历史"
 * 会让同一张卡上的两个数字自相矛盾（10 格里 8 绿显示 60%）而不报任何错。
 * 🔴 同一批也意味着：**先按 `TREND_SIZE` 截断，再在这批里算成功率**。
 */
export function workspaceStats(jobs: Job[]): WorkspaceStats {
  // 服务端已按 startedAt 倒序，但"同一目录的切片"是调用方给的，不能假设它有序——
  // 排序放在这里，趋势条的左右顺序才不会随调用顺序漂。
  const sorted = [...jobs].sort((a, b) => (b.startedAt || 0) - (a.startedAt || 0))

  // 一趟拿到"最近 TREND_SIZE 次已有结论的构建"（新的在前），顺带把配色定下来。
  // 判定用 `isConcluded`（类型收窄）而不是 `CONCLUDED_STATUSES.has`：这样
  // `TREND_OF[st]` 的取值在类型层就是 `TrendCell`，不需要断言，也漏不掉。
  const batch: Array<{ job: Job; cell: TrendCell }> = []
  for (const j of sorted) {
    if (batch.length >= TREND_SIZE) break
    const st = statusOf(j)
    if (!isConcluded(st)) continue
    batch.push({ job: j, cell: TREND_OF[st] })
  }

  let succeeded = 0
  let durSum = 0
  let durCount = 0
  for (const { job: j } of batch) {
    if (statusOf(j) === 'succeeded') succeeded++
    const dur = succeededDurationMs(j)
    if (dur != null) {
      durSum += dur
      durCount++
    }
  }

  return {
    trend: batch.map((b) => b.cell),
    successRate: batch.length ? succeeded / batch.length : null,
    succeeded,
    concluded: batch.length,
    avgDurationMs: durCount ? Math.round(durSum / durCount) : null,
    avgSamples: durCount,
  }
}

