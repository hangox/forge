/**
 * 五段阶段条与耗时分段——**从事件流推出的纯逻辑**。
 *
 * 数据源只有 `~/.forge/history/<jobId>/events.ndjson` 的信封流（每条带 `recvAtMs`）与
 * `meta.status`。**这里不发明任何状态**：每一个数字都能指回一条事件，指不回去就是 `null`
 * ——不用 0 或"估计值"冒充（用了的话，界面上"这段是 0 秒"和"这段没发生过"会长得一样）。
 *
 * ## 五段是什么、为什么是这个顺序
 * `提交 → 同步 → 排队 → 构建 → 产物`。同步在排队**之前**：本系统是先把源码同步到 runner，
 * 再进 runner 的执行队列（设计稿 `Client-Web-新设计-v2.dc.html` 的 `stepsDef` 同序）。
 *
 * ## 🔴 状态归属为什么必须穷尽列举（CLAUDE.md §117）
 * `JobStatus` 是 12 个值。用 `satisfies Record<JobStatusValue, …>` 写死映射，**加一个新状态
 * 就编译失败**——逼人来回答"它算哪一段"。运行期遇到表外的字符串走**显式「未知」分支**
 * （`stageMembershipOf` 返回 `null`，步进器整条置灰），**不写兜底 default**：
 * 兜底会把"我不认识的第 13 个状态"静默归进某一段，而那一格从此不会被任何人再查一次。
 */

import { CONCLUDED_VALUES, JOB_STATUSES } from './status'
import type { Envelope } from './types'

// ─────────────────────────── 段 ───────────────────────────

export type StageKey = 'submit' | 'sync' | 'queue' | 'build' | 'artifact'

/** **顺序是合同**：阶段条、耗时分段、单测都按它遍历（别在别处再写一份顺序）。 */
export const STAGE_ORDER: readonly StageKey[] = ['submit', 'sync', 'queue', 'build', 'artifact']

/** 步骤条上的段名（设计稿 `stepsDef`）。 */
export const STAGE_LABEL: Record<StageKey, string> = {
  submit: '提交',
  sync: '同步',
  queue: '排队',
  build: '构建',
  artifact: '产物',
}

/**
 * 耗时条上那一段的文案。只有产物段与步骤条不同（设计稿：步骤条叫「产物」、耗时条叫「拉产物」）。
 * **从 `STAGE_LABEL` 派生**，不另抄一份——两份独立文案必然漂移。
 */
export const STAGE_SEGMENT_LABEL: Record<StageKey, string> = { ...STAGE_LABEL, artifact: '拉产物' }

// ─────────────────────── 状态 → 段 ───────────────────────

/**
 * `JobStatus` 的 12 个字面量。
 *
 * 🔴 **从 `lib/status.ts` 派生**（不是手抄）。这条注释原来写的是"等 `status.ts`
 * 引入状态全集常量时，把这里改成从那边派生（`typeof JOB_STATUSES[number]`）"——
 * **那个条件已经满足了**，所以 2026-09-11 照办，消掉了一份重复列表（reviewer F5）。
 * 现在全项目只有 `status.ts` 的 `JOB_STATUSES` 一处定义；
 * 协议新增状态时改那一处，两边的穷尽映射会**一起**编译失败。
 */
export const JOB_STATUS_VALUES = JOB_STATUSES

export type JobStatusValue = (typeof JOB_STATUS_VALUES)[number]

/** 某个状态「属于哪一段」；`terminal` = 它本身不指向某一段，只是"结束了"。 */
export type StageMembership = StageKey | 'terminal'

/**
 * 🔴 **穷尽映射**：`satisfies Record<JobStatusValue, …>` 同时挡住两个方向——少一个键编译失败，
 * 多一个键（写错名字/协议加了新状态却没进这个表）也编译失败。
 *
 * 归属默认值照 `docs/client/13-本机观察台v2实施计划.md` §5.1：
 * `Waiting/Leased → 提交`、`Syncing → 同步`、`Ready/Queued/Assigned → 排队`、`Running → 构建`、
 * 终态五个值 → 由**事件流推出的实际落点**决定（见 `stageBar` 的 `reached`）。
 */
export const JOB_STATUS_STAGE = {
  waiting: 'submit',
  leased: 'submit',
  syncing: 'sync',
  ready: 'queue',
  queued: 'queue',
  assigned: 'queue',
  running: 'build',
  succeeded: 'terminal',
  failed: 'terminal',
  expired: 'terminal',
  canceled: 'terminal',
  uncertain: 'terminal',
} satisfies Record<JobStatusValue, StageMembership>

/**
 * 表外字符串 → `null`（调用方必须显式处理「未知」，不许当成某一段）。
 * `null` / `undefined`（还没有状态）也返回 `null`——但与"未知字符串"不是一回事，
 * `stageBar` 的 `unknownStatus` 只对**非空且不在表里**的字符串为真。
 */
export function stageMembershipOf(status: string | null | undefined): StageMembership | null {
  if (!status) return null
  return Object.hasOwn(JOB_STATUS_STAGE, status) ? JOB_STATUS_STAGE[status as JobStatusValue] : null
}

/**
 * 「这条记录已经走完了」的状态集合。
 *
 * ⚠️ 值**不在这里列**：从 `status.ts` 的 `CONCLUDED_VALUES` 派生（那份是唯一的字面量来源）。
 * 这里只负责说清"本模块问的是哪个问题"——「**这段经历结束了吗**」，含 `uncertain`
 * （IDE 协议独有的"runner 失联"，_manager 侧 11 值状态机里没有它_）⇒ 它当然不再推进了。
 *
 * 🔴 **与 `status.ts` 的 `TERMINAL` 是两个不同的集合，两个都要留着**：
 * `TERMINAL`（4 值，不含 `uncertain`）回答的是「**还能不能推断它卡住了**」，`isStale` 用它：
 * `uncertain` 恰恰是"已经知道它出事了"，再叠一句"疑似中断"没有意义。
 * 合并成一个会让其中一边回答错——这正是 §㊾ 那句「两条看起来重复的防线可能覆盖相反的错误类」。
 * ⚠️ 但"两个集合不同"**不是"各写一遍字面量"的理由**——值只有一个来源，见上。
 *（此前三处各列一遍那 5 个字面量，2026-09-12 收口。）
 */
// 值**不在这里列**：从 `status.ts` 的 `CONCLUDED_VALUES` 派生（那份是唯一的字面量来源）。
export const STAGE_TERMINAL: ReadonlySet<JobStatusValue> = new Set<JobStatusValue>(CONCLUDED_VALUES)

/** 失败落点：这两个状态意味着"停在了某一段上，且是坏的那种停"。 */
export const STAGE_FAILED: ReadonlySet<JobStatusValue> = new Set(['failed', 'expired'])

// ─────────────────────── 耗时推导 ───────────────────────

export interface StageTiming {
  key: StageKey
  /** 段的起止（信封 `recvAtMs`）。未开始 = `null`。 */
  startMs: number | null
  endMs: number | null
  /** 段耗时；**未开始或边界不可得 = `null`**（不用 0 冒充"没发生"）。 */
  durationMs: number | null
}

/**
 * 步进器一格的六种状态。
 *
 * `canceled` 是**被打断的那一段**——它与 `failed` 分开是有原因的：`failed` 意味着
 * "这里出错了、去看日志"，而用户自己叫停的构建不该被画成红色（那会让人以为构建坏了）。
 * C5 裁定：**只改被打断的那一段**，之前真正完成的段保持完成样式，之后的段是未到。
 */
export type StepState = 'pending' | 'done' | 'current' | 'failed' | 'stale' | 'canceled'

export interface StageStep {
  key: StageKey
  label: string
  state: StepState
  durationMs: number | null
}

export interface StageBarInput {
  envelopes: Envelope[]
  /**
   * 权威状态。⚠️ **由外壳用 `components/detail/derive.ts` 的 `jobStatusOf()` 算好传进来**
   * （事件流优先、`meta` 兜底），这里不要去读 `meta.status`。
   *
   * 🔴 本行此前写的是「`meta.status` 与最后一条 `status` 事件在真实记录里一致，取一个即可」
   * ——**那句是错的，2026-09-12 被真实构建推翻**：`meta` 是选中那一刻的**快照**
   *（`useJobDetail` 一次性拉取、无轮询），而事件到达晚 4~6 秒（真构建实测 +434.0s vs +439.7s），
   * "一致"只在**终态之后回头看**才成立。构建进行中照这句写，就会让已经成功的构建
   * 显示"阶段条没走完 + 徽标还在脉冲"，而且没有任何断言会红（reviewer-web 抓到的正是这一格）。
   */
  status: string | null
  nowMs: number
  /**
   * 「疑似中断」**由调用方用 `lib/status.ts` 的 `isStale()` 判好传进来**，
   * 这里不重算——否则同一件事会有两份口径（旧页面就吃过这个形状的亏）。
   */
  stale?: boolean
  /** 本地观察生命周期，独立于远端状态；succeeded 后可能还在拉产物。 */
  workflow?: 'observing' | 'completed' | 'failed' | 'stopped'
  /** 历史流可能截断；已有真实结束时刻不因缺少 Completed 留存而重新变活跃。 */
  finishedAtMs?: number | null
}

export interface StageBar {
  /** 恒为 5 段，顺序 = `STAGE_ORDER`。 */
  steps: StageStep[]
  /** 五段耗时（与 `steps` 同序），给右侧「本次耗时」条用。 */
  timings: StageTiming[]
  /** 状态串非空且不在 12 值表里 ⇒ true（步进器整条置灰，由调用方显示「未知」）。 */
  unknownStatus: boolean
  canceled: boolean
  /** 失败停在哪一段（`failed` / `expired`）；不失败 = `null`。 */
  failedAt: StageKey | null
  /** 进行中的那一段（`current` 或 `stale`）；没有 = `null`。 */
  current: StageKey | null
}

/** 事件流里第一条满足条件的事件时刻（按流顺序，不是按条件优先级）。 */
function firstAt(envelopes: Envelope[], pred: (ev: Record<string, unknown>) => boolean): number | null {
  for (const env of envelopes) {
    const ev = env.event || {}
    if (pred(ev)) return env.recvAtMs
  }
  return null
}

/** 同上，但从 `fromMs`（含）之后才开始找。 */
function firstAfter(envelopes: Envelope[], fromMs: number, pred: (ev: Record<string, unknown>) => boolean): number | null {
  for (const env of envelopes) {
    if (env.recvAtMs < fromMs) continue
    const ev = env.event || {}
    if (pred(ev)) return env.recvAtMs
  }
  return null
}

/** 事件流里最后一条满足条件的事件时刻。 */
function lastAt(envelopes: Envelope[], pred: (ev: Record<string, unknown>) => boolean): number | null {
  for (let i = envelopes.length - 1; i >= 0; i--) {
    const ev = envelopes[i]!.event || {}
    if (pred(ev)) return envelopes[i]!.recvAtMs
  }
  return null
}

export interface StageBoundaries {
  submitStart: number | null
  syncStart: number | null
  syncEnd: number | null
  buildStart: number | null
  buildEnd: number | null
  artifactStart: number | null
  artifactEnd: number | null
  /** 事件流的最后一刻（一条信封都没有 = null）。 */
  streamEnd: number | null
}

/**
 * 每个段的边界**只能来自事件**，取不到就是 `null`。逐条列出来源，是为了让下一个人能回答
 * 「这个段为什么是空的」——而不是看到一个不好看的数字再回去猜。
 */
export function stageBoundaries(envelopes: Envelope[]): StageBoundaries {
  // 提交：job_submitted 最好；没有就退到 session_started；再没有就用第一条信封（流是完整的，
  // 服务端从头回放，所以第一条就是最早的那条）。
  const submitStart =
    firstAt(envelopes, (ev) => ev.event === 'job_submitted') ??
    firstAt(envelopes, (ev) => ev.event === 'session_started') ??
    (envelopes.length ? envelopes[0]!.recvAtMs : null)

  // 同步：第一条 sync_progress，或第一条 jobStatus=syncing 的 status。
  const syncStart = firstAt(
    envelopes,
    (ev) => ev.event === 'sync_progress' || (ev.event === 'status' && ev.jobStatus === 'syncing'),
  )

  // 同步结束：sync_completed 最权威；没有就取 syncing 之后**第一条已知状态且不再是 sync 段**的
  // status（`stageMembershipOf` 返回 null 的未知状态**不算数**——那正是 §117 要防的
  // "把不认识的第三类值静默归进某一边"）。
  //
  // ⚠️ **刻意不用事件流里的 `queue` 事件**（它确实存在）：`queue` 带的是位次与 ETA
  // （那是状态卡要显示的东西），而它的时刻**不等于"开始排队"**——同一段排队期里
  // workspace 位次与 runner 位次会各发若干条，拿它当边界会把排队段切成碎片，
  // 且第一条 `queue` 出现的时刻也不保证在同步之后。排队段的定义就是
  // 「同步结束 → 构建开始」这段等待，所以用两个端点推算。
  const syncEnd =
    firstAt(envelopes, (ev) => ev.event === 'sync_completed') ??
    (syncStart == null
      ? null
      : firstAfter(envelopes, syncStart, (ev) => {
          if (ev.event !== 'status') return false
          const at = stageMembershipOf(ev.jobStatus as string | undefined)
          return at != null && at !== 'sync'
        }))

  // 构建开始：jobStatus=running。没有它就没有可信的构建起点（execution_stats 是**结束**时才发的，
  // 拿它当起点会把构建段缩短成 0）。
  const buildStart = firstAt(envelopes, (ev) => ev.event === 'status' && ev.jobStatus === 'running')

  // 构建结束：取**流里最先出现**的那条（artifact_started / completed / 终态 status）。
  // ⚠️ 是"流顺序最先"，不是"下面这个列表的优先级"——**顺序不作保证**：
  // 实测 163 次真实构建里全是 artifact_started 在前，但协议没有规定这一点，
  // 所以单测把**两种顺序**都覆盖（「构建结束取流里最先出现的那条」那条 case）。
  // 用"最先出现"而不是"按某个固定优先级挑"，是因为后者在另一种顺序下会把构建段
  // 算成一个负数或吞掉拉产物段。
  const buildEnd = firstAt(
    envelopes,
    (ev) =>
      ev.event === 'artifact_started' ||
      ev.event === 'completed' ||
      (ev.event === 'status' && STAGE_TERMINAL.has(ev.jobStatus as JobStatusValue)),
  )

  // 产物：artifact_started 起、最后一条 artifact_completed 止；没有 started 就退到第一条 completed。
  const artifactStart =
    firstAt(envelopes, (ev) => ev.event === 'artifact_started') ?? firstAt(envelopes, (ev) => ev.event === 'artifact_completed')

  return {
    submitStart,
    syncStart,
    // 排队段 = 同步结束 → 构建开始。两个端点各自缺失时整个段就是 null（不猜）。
    syncEnd,
    buildStart,
    buildEnd,
    artifactStart,
    artifactEnd: lastAt(envelopes, (ev) => ev.event === 'artifact_completed'),
    streamEnd: envelopes.length ? envelopes[envelopes.length - 1]!.recvAtMs : null,
  }
}

/**
 * 五段耗时。
 *
 * 段起点：[提交, 同步, 排队(=同步结束), 构建, 产物]。
 * 段终点分两种：
 * - **构建段与产物段有自己明确的终点**（`buildEnd` = 流里最先出现的 artifact_started / completed /
 *   终态 status；`artifactEnd` = 最后一条 artifact_completed）——尤其是产物段，
 *   判据就是「`artifact_started` → `artifact_completed` 的 `recvAtMs` 差」，
 *   让它吃到流末会把 `completed`、末尾 status 那些**不属于拉产物的时间**算进去；
 * - 其余三段取「后面第一段已经开始的那一刻」（链式相接，不会凭空多出一个洞）。
 *   后面都没开始 ⇒ 取 `tail`：未终态时是 `nowMs`（进行中的段每秒走字），终态时是流的最后一刻。
 */
export function stageTimings(envelopes: Envelope[], opts: { nowMs: number; terminal: boolean }): StageTiming[] {
  const b = stageBoundaries(envelopes)
  // manager 契约门禁开启严格索引检查；这里均受长度守卫或固定五段不变量约束。
  // 非空断言只表达已有边界，不改变运行语义，不放宽任何 compiler/test 守卫。
  const starts = [b.submitStart, b.syncStart, b.syncEnd, b.buildStart, b.artifactStart]
  const explicitEnds = [null, null, null, b.buildEnd, b.artifactEnd]
  const tail = opts.terminal ? b.streamEnd : opts.nowMs

  return STAGE_ORDER.map((key, i) => {
    const startMs = starts[i]
    if (startMs == null) return { key, startMs: null, endMs: null, durationMs: null }
    let endMs: number | null = explicitEnds[i]!
    if (endMs == null) {
      for (let j = i + 1; j < starts.length; j++) {
        if (starts[j] != null) {
          endMs = starts[j]!
          break
        }
      }
    }
    if (endMs == null) endMs = tail
    if (endMs != null && endMs < startMs) {
      // 信封按 localSeq 单调落盘、recvAtMs 也单调，理论上不会出现；钳到 0 是为了不让一次
      // 时钟异常把整条耗时条变成负数（负数会被 fmtDuration 显示成「—」，看着像"这段没有"）。
      endMs = startMs
    }
    return { key, startMs, endMs, durationMs: endMs == null ? null : endMs - startMs }
  })
}

/**
 * 阶段条：五段各自的状态 + 停在哪一段。
 *
 * `reached` 的判定分三种情况（第三种才是 §117 说的「未知」）：
 * ① 非终态且状态在表里 ⇒ 就是它自己那一段；
 * ② 终态、或还没有状态 ⇒ **最后一段已经开始**的那一段（终态要"标注在当时所处的段"，
 *    用的是事件流的事实，不是猜）；一段都没开始 ⇒ 第 0 段（提交）；
 * ③ 状态是非空但表外的字符串 ⇒ `unknownStatus=true`，五段全部 `pending`，调用方显示「未知」。
 */
export function stageBar({ envelopes, status, nowMs, stale = false, workflow, finishedAtMs }: StageBarInput): StageBar {
  const membership = stageMembershipOf(status)
  const unknownStatus = status != null && status !== '' && membership == null
  const remoteTerminal = status != null && STAGE_TERMINAL.has(status as JobStatusValue)
  // 旧页面没有 workflow 输入时，succeeded→pull→Completed 这道接缝也必须可见。
  const observing = workflow != null ? workflow === 'observing' : status === 'succeeded' && finishedAtMs == null && !envelopes.some((e) => e.event?.event === 'completed' || e.event?.event === 'error')
  const terminal = workflow != null ? !observing : remoteTerminal && !observing
  const timings = stageTimings(envelopes, { nowMs, terminal })
  const artifactActive = observing && (status === 'succeeded' || timings[4]!.startMs != null)

  let reached = 0
  if (!unknownStatus) {
    if (membership != null && membership !== 'terminal') {
      reached = STAGE_ORDER.indexOf(membership)
    } else {
      for (let i = STAGE_ORDER.length - 1; i >= 0; i--) {
        if (timings[i]!.startMs != null) {
          reached = i
          break
        }
      }
    }
  }

  if (!unknownStatus && artifactActive) reached = 4
  const failed = workflow === 'failed' || (!observing && status != null && STAGE_FAILED.has(status as JobStatusValue))
  const canceled = !observing && status === 'canceled'

  const steps: StageStep[] = STAGE_ORDER.map((key, i) => {
    const durationMs = timings[i]!.durationMs
    if (unknownStatus) return { key, label: STAGE_LABEL[key], state: 'pending', durationMs }
    if (i < reached) return { key, label: STAGE_LABEL[key], state: 'done', durationMs }
    if (i > reached) return { key, label: STAGE_LABEL[key], state: 'pending', durationMs }
    // i === reached
    let state: StepState
    if (failed) state = 'failed'
    else if ((stale && !terminal) || workflow === 'stopped') state = 'stale'
    // 已取消：被打断的那一段单独一档（warn 系 + 副行「已取消」），不画成"完成"。
    // ⚠️ 只改这一段——它之前的段仍走 `i < reached` ⇒ 'done'（C5 裁定）。
    else if (canceled) state = 'canceled'
    else if (terminal) state = 'done'
    else state = 'current'
    return { key, label: STAGE_LABEL[key], state, durationMs }
  })

  const live = steps.find((s) => s.state === 'current' || s.state === 'stale')

  return {
    steps,
    timings,
    unknownStatus,
    canceled,
    failedAt: failed ? STAGE_ORDER[reached]! : null,
    current: live ? live.key : null,
  }
}
