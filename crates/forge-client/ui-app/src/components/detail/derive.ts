/**
 * 详情页的几个**从信封流派生的小事实**——纯函数，能单测，且**取不到就是 `null`**。
 *
 * 🔴 这一层的纪律（13 号 D4 的原话）：后端**尚未提供**的数据（`meta.actionHint`、
 * runner 概要、sync-files 清单、排队 ETA 之外的信息）**有就显示、没有就不显示该行**，
 * 不编造、不写占位假值。所以这里每个函数都允许返回 `null`，而调用方必须
 * **整行不渲染**，不许渲染成"—"或"未知"（那会让人以为系统知道这件事、只是没拿到）。
 */

import { fmtBytes, fmtDuration, fmtEffectiveSpeed } from '@/lib/format'
import { CONCLUDED_STATUSES, isStale } from '@/lib/status'
import type { Artifact, Envelope, JobDetail as JobDetailData } from '@/lib/types'
import { lastOfKind } from '@/lib/network'

/* 🔴 这里曾经有一张 `JOB_STATUS_LABEL` + `statusLabelOf()`：状态 → 中文文案的**第二份手抄副本**。
 * 删掉的理由（2026-09-11）：同一份文案在 `lib/status.ts` 的 `statusVisual()` 里已经有一份
 * （那份还带配色/动画/stale 判定）。两份并存时的失效形态是**静默的**——改了一份、另一份照旧，
 * 界面只是某个角落的文案不一致，没有任何东西会报错。
 * 现在状态相关的文案与视觉**只有 `statusVisual()` 一个出口**，调用方取 `.label` / `.dotClass` / `.stale`。
 * ⚠️ 顺带记一条：`uncertain` 的文案随之从「失联」统一成「结果未知」（`statusVisual` 的口径，
 * 与详情页阶段条一致）。 */

/**
 * 事件流里**最后一条**带状态的事件（`status` 或 `completed` 的 `jobStatus`）。
 *
 * 🔴 为什么必须有它：`useJobDetail` 是**一次性**拉取（没有轮询），`meta.status` 是选中那一刻的
 * **快照** ⇒ 只看 meta 的话，终态事件到了界面上也不会变。后果不是"慢一点"，而是：
 * **「取消要等 manager 确认徽标才变已取消」永远不会发生**——用户取消完，徽标一直停在
 * 「排队中」，看起来像"manager 还没确认"，而其实早就确认了。
 * （2026-09-11 由阶段 3 的取消用例实测发现：派发终态事件后徽标纹丝不动。）
 *
 * 取**最后一条**而不是第一条：事件流是服务端从头回放的，最后一条就是最新的状态。
 */
export function latestJobStatus(envelopes: Envelope[]): string | null {
  for (let i = envelopes.length - 1; i >= 0; i--) {
    const ev = envelopes[i].event
    if (!ev) continue
    if (ev.event !== 'status' && ev.event !== 'completed') continue
    const v = ev.jobStatus
    if (typeof v === 'string' && v) return v
  }
  return null
}

/**
 * 详情页**唯一**的状态口径：**meta 里有结论的状态优先，否则事件流最新，否则 meta**。
 *
 * 🔴 为什么必须收成一个出口：`meta.status` 是「选中那一刻」的**快照**（`useJobDetail`
 * 一次性拉取、不轮询），只看它的话终态到了界面也不会变。而这个口径此前在**三处各写了一遍**
 * （JobDetail / DetailHeader / LogPane），于是修了两处、漏了一处 —— 漏掉的那处（LogPane）
 * 的表现是「构建已经成功，日志区还挂着『实时接收中…』永远不消失」，
 * 2026-09-12 由一次**真实构建**实测复现（同一屏上头部徽标是活的、日志区是死的）。
 * 三份副本的失效形态是静默的：改一份、另两份照旧，没有任何东西会报错。
 * ⇒ 任何要显示这条 job 状态的地方**都调这里**，不要再自己写 `detail?.meta?.status`。
 *
 * 🔴🔴 **为什么不是单纯的"事件流优先"**（2026-09-12 visual-qa 的 B2）：
 * 有一整类失败**不会发终态 `status` 事件**——同步之后的阶段失败只把结论写进
 * `meta.status` 与 `error` 事件。实测 `job_8_Fel_KN1CRn`：`meta.status = "failed"`
 * （infra, exit 3），而事件流最后一条 `status` 是 `syncing` ⇒ 纯"事件流优先"会让头部
 * 显示**过时的「同步中」**并在脉冲、还给出「取消构建」入口，而同一屏的失败卡正确写着
 * 「失败在 infra」——**两块牌子对同一件事说两种话**。
 * 判据是"**有结论的状态不可逆**"：一旦 meta 说它已经有结论（含 `uncertain`），
 * 那就是终局，没有更新的状态能覆盖它；反过来 meta 还停在中间态时才让事件流说话
 * （事件流比快照新）。用 `CONCLUDED_STATUSES` 而不是 `TERMINAL`：后者不含 `uncertain`，
 * 而"结果未知"同样是结论（manager 已经表态了）。
 */
export function jobStatusOf(detail: JobDetailData | null, envelopes: Envelope[]): string | null {
  // 🔴 **两个字段都要单独看一眼「有没有结论」**，不能先 `status ?? childState` 再判一次：
  // `file_sink` 的 `uncertain` 事件只写 `childState`、**不写 `status`**，所以"先 running
  // 后 uncertain"的记录里 `status` 还停在中途态，而"有结论"的那一位在 `childState` 上
  // ⇒ 先合并就把结论遮住了（reviewer-web 2026-09-12 指出）。
  // ⚠️ 今天全量 meta 里 `childState === 'uncertain'` 是 **0 条**（那些 uncertain 后来都被真实
  // 终态覆盖了），所以这是**把规则补一致**、不是修一个正在发作的缺陷；判据与 B2 完全相同：
  // "meta 里说了有结论 ⇒ 不可逆"。
  const metaStatus = detail?.meta?.status ?? null
  const metaChild = detail?.meta?.childState ?? null
  if (metaStatus && CONCLUDED_STATUSES.has(metaStatus)) return metaStatus
  if (metaChild && CONCLUDED_STATUSES.has(metaChild)) return metaChild
  return latestJobStatus(envelopes) ?? metaStatus ?? metaChild
}

/**
 * 「疑似中断」的唯一口径：`isStale` 的判定，但**状态取事件流**（`jobStatusOf`）。
 *
 * 🔴 为什么不能直接 `isStale(detail.meta, now)`：`isStale` 的第一句是
 * 「终态不再判中断」，而它读的是**你传进去的那份状态**。传 `meta`（选中那一刻的快照）
 * 的话，一条**已经成功**的构建在页面开着 10 分钟之后会满足"非终态 + 最后事件很久以前"
 * ⇒ 长出「疑似中断」卡，文案还写着「状态仍是「succeeded」」这种自相矛盾的话。
 * 2026-09-12 实测（一条已成功的构建，`now` 推后 11 分钟）：修之前那张卡**确实出现**。
 * ⚠️ 注意别把它和 `statusVisual` 的 `STALE_EXEMPT` 搞混：那边管的是**徽标文案**，
 * 而且用的是 5 值集（含 `uncertain`）；这里的终态集合仍是 `isStale` 自己的 `TERMINAL`（4 值）——
 * `uncertain`（runner 失联）**仍然**算中断，因为那张卡上的 attach / 取消正是这时候该给的动作。
 */
export function staleOf(detail: JobDetailData | null, envelopes: Envelope[], nowMs: number): boolean {
  if (!detail) return false
  const status = jobStatusOf(detail, envelopes)
  return isStale({ ...detail.meta, status: status ?? detail.meta.status }, nowMs)
}

/**
 * 产物 = **事件流里 `artifact_completed` 的投影**（服务端就是这么算的：`job_detail` 读
 * `events.ndjson` 收集这些事件；`meta` 里**不存产物**）。所以前端本来就有同一份信息，
 * 不需要轮询、也不需要重拉详情。
 *
 * 🔴 为什么是**并集**而不是「有事件就用事件」：
 * - `snapshot`（详情响应）是选中那一刻的全量；事件流是**从头发**的，但它可能**晚到**
 *   （SSE 首包还没落地）⇒ 只有事件的话，刚进页面会看到产物卡"闪一下没了"。
 * - 反过来，`events.ndjson` 有字节上限、**会截头**：截断之后事件流里可能少了早期产物，
 *   而快照是截断前读的 ⇒ 只有事件的话，老 job 的产物会凭空消失。
 * 两条路各有各的缺口，取并集两边都不丢；同一 `index` 以**事件那条为准**（更新）。
 *
 * ⚠️ 后果（修之前）：产物只在**事件流**里推进，而产物卡读的是**快照** ⇒ 选中之后才收集完的
 * 产物永远不出现；同一屏上「本次耗时」的「拉产物」段却是从事件流算的 ⇒
 * **耗时条说"拉过了"，产物卡是空的**。2026-09-12 真实构建实测复现。
 */
export function mergeArtifacts(snapshot: Artifact[] | null | undefined, envelopes: Envelope[]): Artifact[] {
  const fromEvents: Artifact[] = []
  for (const env of envelopes) {
    const ev = env.event
    if (!ev || ev.event !== 'artifact_completed') continue
    fromEvents.push(ev as Artifact)
  }
  if (!fromEvents.length) return snapshot ?? []
  const seen = new Set<number>()
  for (const a of fromEvents) if (typeof a.index === 'number') seen.add(a.index)
  const extra = (snapshot ?? []).filter((a) => typeof a.index !== 'number' || !seen.has(a.index))
  return [...fromEvents, ...extra].sort((a, b) => (a.index ?? 0) - (b.index ?? 0))
}

/** 排队：位次 + 预计开始。两个都没有 ⇒ null。 */
export interface QueueInfo {
  position: number | null
  etaMs: number | null
}

/**
 * 取**最后一条**带位次的事件（`queue` 或 `job_submitted`）。
 * ⚠️ `workspaceQueuePosition` 与 `runnerQueuePosition` 是"恰好一个非空"的一对
 * （协议用 `QueueEvent::workspace/runner` 两个构造器保证），谁有值就用谁——
 * 不要把两个都拼进文案，否则会出现"位次 2 · 位次 1"这种自相矛盾的行。
 */
export function queueInfo(envelopes: Envelope[]): QueueInfo | null {
  for (let i = envelopes.length - 1; i >= 0; i--) {
    const ev = envelopes[i].event || ({} as Envelope['event'])
    if (ev.event !== 'queue' && ev.event !== 'job_submitted') continue
    const pos = Number(ev.runnerQueuePosition ?? ev.workspaceQueuePosition ?? Number.NaN)
    const etaSec = Number(ev.etaSeconds ?? Number.NaN)
    const position = Number.isFinite(pos) ? pos : null
    const etaMs = Number.isFinite(etaSec) && etaSec >= 0 ? etaSec * 1000 : null
    if (position != null || etaMs != null) return { position, etaMs }
  }
  return null
}

/** 失败诊断（`error` 事件）。判据与文案口径只取事件里的结构化字段，不解读 `message` 正文。 */
export interface FailureInfo {
  stage: string
  code: string
  message: string
  retryable: boolean
}

export function failureInfo(envelopes: Envelope[]): FailureInfo | null {
  const ev = lastOfKind(envelopes, 'error')
  if (!ev) return null
  return {
    stage: String(ev.stage ?? ''),
    code: String(ev.code ?? ''),
    message: String(ev.message ?? ''),
    retryable: ev.retryable === true,
  }
}

/** `sync_completed` 的摘要（同步文件卡与"环境"卡共用）。 */
export interface SyncCompletedInfo {
  mode: string
  files: number
  bytes: number
  durationMs: number
  speed: string
}

export function syncCompletedInfo(envelopes: Envelope[]): SyncCompletedInfo | null {
  const ev = lastOfKind(envelopes, 'sync_completed')
  if (!ev) return null
  return {
    mode: String(ev.mode ?? ''),
    files: Number(ev.files ?? 0),
    bytes: Number(ev.bytes ?? 0),
    durationMs: Number(ev.durationMs ?? 0),
    speed: fmtEffectiveSpeed(Number(ev.throughputBytesPerSecond ?? Number.NaN)),
  }
}

/** 一句话摘要：`增量 · 37 文件 / 2.9MB · 28.1s · 有效速度 105KB/s`（缺项自动省掉）。 */
export function syncSummaryLine(info: SyncCompletedInfo): string {
  // 模式走 `syncModeLabel`：设计稿要的是「增量」而不是服务端的 `incremental`。
  const parts = [syncModeLabel(info.mode), `${info.files} 文件 / ${fmtBytes(info.bytes)}`]
  if (Number.isFinite(info.durationMs) && info.durationMs > 0) parts.push(fmtStageDuration(info.durationMs))
  if (info.speed !== '—') parts.push(`端到端有效速度 ${info.speed}`)
  return parts.filter(Boolean).join(' · ')
}

/**
 * 同步清单里一条的视觉：`A` 新增（ok）/ `M` 修改（primary）/ `D` 删除（destructive）。
 *
 * 🔴 **表外的 `op` 不兜底成某个已知颜色**（CLAUDE.md §117）：原样显示服务端给的字符串 +
 * 中性色。协议哪天加了第四种变更类型，界面上是"有个我们不认识的字母"，而不是"它看起来像修改"。
 * 字母本身照设计稿（`A/M/D`），不译成中文——这三个字母在版本控制里是通用语汇。
 */
export interface SyncOpVisual {
  /** 显示的字母（表外时是原始值）。 */
  label: string
  className: string
}

const SYNC_OP_VISUAL: Record<string, SyncOpVisual> = {
  A: { label: 'A', className: 'text-ok' },
  M: { label: 'M', className: 'text-primary' },
  D: { label: 'D', className: 'text-destructive' },
}

export function syncOpVisual(op: string): SyncOpVisual {
  return SYNC_OP_VISUAL[op] ?? { label: op || '?', className: 'text-muted-foreground' }
}

/**
 * 同步模式的中文名。服务端给的是 `incremental` / `full` / `git-base`（kebab），
 * 设计稿的文案是「增量 / 全量 / Git 基线」。
 * ⚠️ 表外的模式**原样显示**（不兜底成"增量"——那会把一个不认识的模式说成已知的）。
 */
const SYNC_MODE_LABEL: Record<string, string> = {
  incremental: '增量',
  full: '全量',
  'git-base': 'Git 基线',
}

export function syncModeLabel(mode: string): string {
  return SYNC_MODE_LABEL[mode] ?? mode
}

/** 产物摘要：`2 个 · 48.2MB`。没有产物 ⇒ null（整卡不显示）。 */
export function artifactSummary(artifacts: Artifact[]): string | null {
  if (!artifacts.length) return null
  const first = artifacts[0]
  const size = fmtBytes(first.bytesTransferred ?? first.size)
  return `${artifacts.length} 个 · ${size}`
}

/**
 * 「最后一条事件」的时刻：取信封 `recvAtMs` 与 meta 里 `lastEventAt` 的**较大者**。
 * 口径与顶部徽标一致（`App.tsx` 同款），否则同一个事实在两处会显示成两个时间。
 */
export function lastEventAtMs(detailLastEventAt: number | null | undefined, envelopes: Envelope[]): number {
  const env = envelopes.length ? envelopes[envelopes.length - 1].recvAtMs : 0
  return Math.max(env || 0, detailLastEventAt || 0)
}

/** 运行详情头部那句 `runner <名>`；没有 runnerName 时返回 null（不打印占位）。 */
export function runnerLine(runnerName: unknown): string | null {
  const name = typeof runnerName === 'string' ? runnerName.trim() : ''
  return name ? `runner ${name}` : null
}

/**
 * 阶段条 / 耗时卡用的时长文案：**设计稿那套（中文单位、不带小数）**。
 *
 * 例：`1 秒` / `28 秒` / `4 分 08 秒` / `1 小时 26 分`。
 *
 * 🔴 为什么另有一个，而不是直接用 `lib/format.ts` 的 `fmtDuration`：那是**全站通用**的口径
 * （<59.95s 走 `3.1s`、跨 48 小时补"天"档），侧栏/总览都在用，改它会动到别人的屏幕。
 * 而阶段条这一行里两种格式混排是**肉眼可见的**（`0.3s / 3.1s / 3 分 42 秒` 三格并排），
 * 设计稿也给的是「1 秒 / 28 秒 / 4 分 08 秒」。
 * ⚠️ 这是**刻意的局部变体**，不是漏了统一：真要统一得先定"总览/侧栏也改成中文单位吗"
 * ——那是设计侧的裁定，不是这一格能自己决定的。
 */
export function fmtStageDuration(ms: number | null | undefined): string {
  if (ms == null || !Number.isFinite(ms) || ms < 0) return '—'
  const total = Math.round(ms / 1000)
  if (total < 60) return `${total} 秒`
  const m = Math.floor(total / 60)
  const sec = total - m * 60
  if (m < 60) return sec ? `${m} 分 ${String(sec).padStart(2, '0')} 秒` : `${m} 分`
  const h = Math.floor(m / 60)
  const min = m - h * 60
  return min ? `${h} 小时 ${min} 分` : `${h} 小时`
}

/** 产物拉取耗时摘要（右栏「产物」卡的右上角）：取最后一条 `artifact_completed`。 */
export function artifactPullLabel(envelopes: Envelope[]): string | null {
  const ev = lastOfKind(envelopes, 'artifact_completed')
  if (!ev) return null
  const bytes = Number(ev.bytesTransferred ?? ev.size ?? Number.NaN)
  const saved = Number(ev.savedBytes ?? Number.NaN)
  const size = Number.isFinite(bytes) ? fmtBytes(bytes) : null
  const mode = typeof ev.mode === 'string' ? ev.mode : null
  const delta = Number.isFinite(saved) && saved > 0 ? ` · 省 ${fmtBytes(saved)}` : ''
  if (!size && !mode) return null
  return [mode, size].filter(Boolean).join(' · ') + delta
}
