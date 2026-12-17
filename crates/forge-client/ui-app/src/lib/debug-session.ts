/**
 * 「forge debug 远程求助会话」的**前端模型**（`docs/design/36` §9.3/§9.4）。
 *
 * ## 它镜像的是哪一份
 * * `crates/forge-client/src/debug_session/sessions.rs` 的 `DebugSessionView` / `DebugSessionStatusView`
 *   （`GET /api/debug-sessions/current` 与 `DebugSessionStatus` 的响应体）
 * * `crates/forge-client/src/debug_session/host.rs` 的 `SessionSnapshot` / `SessionEvent` / `CommandRecord`
 * * `crates/forge-client/src/ui/mod.rs` 的 SSE 端点（`id` = `<会话代号>:<seq>`）
 *
 * **对不上时不会有任何东西报错**（`lib/types.ts`、`lib/report.ts` 的文件头都记过同一件事），
 * 所以两边的字段集合各有一条测试钉着（`debug-session.test.ts`）。
 *
 * ## 🔴 三条承重判据（都对应一个真实会犯的错）
 * ① **求助文本与结束原因那句话都来自服务端**（`helpText` / `endReasonText`），前端**不再写第二份**。
 *    七种结束原因各一句是产品文案，而 CLI 横幅里那句与网页上那句**必须是同一个事实**
 *    （`debug_session/text.rs` 的 `end_reason_sentence`）。前端再按 `endReason` 分支写一遍
 *    = 两个真相源，漂移的表现是"终端和网页说的不一样"——而两边各自都正常。
 * ② **命令列表的唯一来源是快照**（`session.commands`），不是事件流。
 *    被拒的命令（并发已满）**不发 `SessionEvent`**（`host.rs` 的 `reject_command` 注释），
 *    只按事件重建列表会让它在界面上整条消失；而 `rejected` / `truncated` 这些终态字段
 *    也只有快照里有。事件只用来渲染那两样**不在快照里**的东西：陌生人尝试与协议层提示。
 * ③ **助手方的 IP 可能没有**（`peerIp: null`，manager 拿不到对端地址时）——
 *    那时界面**不显示这一格**，不要兜底成"未知"或某个常量：那会让"manager 没告诉我们"
 *    看起来像"来自某台机器"（判据同 `lib/api.ts` 的 `Health.hostname`）。
 */

export type DebugPhase = 'waiting' | 'active' | 'ended'

/** 一条命令的展示记录（`CommandRecord`）。 */
export interface DebugCommand {
  seq: number
  connId: string
  command: string
  startedAtMs: number
  /** 还没结束时是 `null`。 */
  exitCode: number | null
  durationMs: number | null
  timedOut: boolean
  truncated: boolean
  cancelled: boolean
  /** 没跑起来时的原因（并发已满等）。**界面必须把它与"跑了但失败"分开**。 */
  rejected: string | null
}

/** 会话快照（`SessionSnapshot`）。 */
export interface DebugSessionSnapshot {
  sid: string
  /** 完整配对码（要转发给同事的那一串）。 */
  code: string
  phase: DebugPhase
  projectDir: string
  ttlSeconds: number
  /** 配对码的过期时刻（与 `sessionExpiresAtMs` 是两件事）。 */
  codeExpiresAtMs: number
  /** 会话到期时刻。绑定之前是 `null`。 */
  sessionExpiresAtMs: number | null
  boundAtMs: number | null
  peerIp: string | null
  endReason: string | null
  auditPath: string
  commands: DebugCommand[]
  seq: number
}

/**
 * 一条会话事件（`SessionEvent`）。
 *
 * `unknown` 是**刻意留的一格**：manager/client 比我们新时会发来我们不认识的 `kind`。
 * 把它丢掉 = "有人在做我们看不懂的事"完全无声；原样带出来至少能让人看见
 * （Rust 侧 `EndReason::from_wire` 的 `other =>` 是同一个取舍）。
 */
export type DebugEvent =
  | { kind: 'phaseChanged'; seq: number; phase: DebugPhase; reason: string | null }
  | { kind: 'connOpened'; seq: number; connId: string }
  | { kind: 'connClosed'; seq: number; connId: string }
  | { kind: 'commandStarted'; seq: number; connId: string; command: string }
  | {
      kind: 'commandFinished'
      seq: number
      connId: string
      exitCode: number
      durationMs: number
      timedOut: boolean
      truncated: boolean
      cancelled: boolean
    }
  | { kind: 'foreignJoinAttempt'; seq: number; atMs: number }
  | { kind: 'notice'; seq: number; message: string }
  | { kind: 'unknown'; seq: number; raw: Record<string, unknown> }

/** `GET /api/debug-sessions/current` 与 `DebugSessionStart` 的响应体。 */
export interface DebugSessionView {
  session: DebugSessionSnapshot
  /** §9.6 的求助文本（整段，含 manager 地址）。**服务端生成，前端原样显示**。 */
  helpText: string
  /** §9.6 的两句风险提示。 */
  riskLines: string[]
  /** `ttlSeconds` 的人话形态（"1 小时"）。 */
  ttlText: string
  /** 结束原因那句话。会话还在跑时是 `null`。 */
  endReasonText: string | null
}

/** `DebugSessionStatus` 的响应体（事件增量）。 */
export interface DebugSessionStatus {
  /** 会话代号：`seq` 是**会话内**序号，跨会话会归零（`sessions.rs` 那段注释）。 */
  generation: number
  view: DebugSessionView | null
  events: DebugEvent[]
  /** 请求的 `sinceSeq` 比缓冲保留的还早 ⇒ `events` 不是完整增量。 */
  gap: boolean
}

/* ════════════════════════════════════════════════════════════════════════════
 * 解析
 * ════════════════════════════════════════════════════════════════════════════ */

function isRecord(v: unknown): v is Record<string, unknown> {
  return typeof v === 'object' && v !== null && !Array.isArray(v)
}

function num(v: unknown): number | null {
  return typeof v === 'number' && Number.isFinite(v) ? v : null
}

function str(v: unknown): string | null {
  return typeof v === 'string' ? v : null
}

function bool(v: unknown): boolean {
  return v === true
}

function phaseOf(v: unknown): DebugPhase {
  // 认不出的 phase **落到 `ended`**：它是最保守的那一档（界面不会说"正在等对方"，
  // 也不会把"结束"按钮当成还在跑的会话的门）。真正的判据在服务端，这里只是兜底。
  return v === 'waiting' || v === 'active' ? v : 'ended'
}

function parseCommand(raw: unknown): DebugCommand | null {
  if (!isRecord(raw)) return null
  const seq = num(raw.seq)
  const command = str(raw.command)
  if (seq == null || command == null) return null
  return {
    seq,
    connId: str(raw.connId) ?? '',
    command,
    startedAtMs: num(raw.startedAtMs) ?? 0,
    exitCode: num(raw.exitCode),
    durationMs: num(raw.durationMs),
    timedOut: bool(raw.timedOut),
    truncated: bool(raw.truncated),
    cancelled: bool(raw.cancelled),
    rejected: str(raw.rejected),
  }
}

/** 快照。**缺关键字段就整条判废**（宁可显示"读不出来"，也不要半条会话 —— 见 `parseView`）。 */
export function parseSnapshot(raw: unknown): DebugSessionSnapshot | null {
  if (!isRecord(raw)) return null
  const sid = str(raw.sid)
  const code = str(raw.code)
  const seq = num(raw.seq)
  if (sid == null || code == null || seq == null) return null
  return {
    sid,
    code,
    phase: phaseOf(raw.phase),
    projectDir: str(raw.projectDir) ?? '',
    ttlSeconds: num(raw.ttlSeconds) ?? 0,
    codeExpiresAtMs: num(raw.codeExpiresAtMs) ?? 0,
    sessionExpiresAtMs: num(raw.sessionExpiresAtMs),
    boundAtMs: num(raw.boundAtMs),
    peerIp: str(raw.peerIp),
    endReason: str(raw.endReason),
    auditPath: str(raw.auditPath) ?? '',
    commands: Array.isArray(raw.commands)
      ? raw.commands.map(parseCommand).filter((c): c is DebugCommand => c != null)
      : [],
    seq,
  }
}

/**
 * 视图。**`session` 读不出来就整条返回 `null`**——调用方据此显示"这次求助的状态读不出来"，
 * 而不是渲染半张卡（半张卡上"配对码"可能是空的，而用户会把它当成真的发给同事）。
 */
export function parseView(raw: unknown): DebugSessionView | null {
  if (!isRecord(raw)) return null
  const session = parseSnapshot(raw.session)
  if (!session) return null
  return {
    session,
    helpText: str(raw.helpText) ?? '',
    riskLines: Array.isArray(raw.riskLines)
      ? raw.riskLines.map((l) => str(l)).filter((l): l is string => l != null)
      : [],
    ttlText: str(raw.ttlText) ?? '',
    endReasonText: str(raw.endReasonText),
  }
}

/** 一条事件。认不出的 `kind` 走 `unknown`（见 `DebugEvent` 的注释）；没有 `seq` 就丢掉。 */
export function parseEvent(raw: unknown): DebugEvent | null {
  if (!isRecord(raw)) return null
  const seq = num(raw.seq)
  if (seq == null) return null
  switch (raw.kind) {
    case 'phaseChanged':
      return { kind: 'phaseChanged', seq, phase: phaseOf(raw.phase), reason: str(raw.reason) }
    case 'connOpened':
      return { kind: 'connOpened', seq, connId: str(raw.connId) ?? '' }
    case 'connClosed':
      return { kind: 'connClosed', seq, connId: str(raw.connId) ?? '' }
    case 'commandStarted':
      return { kind: 'commandStarted', seq, connId: str(raw.connId) ?? '', command: str(raw.command) ?? '' }
    case 'commandFinished':
      return {
        kind: 'commandFinished',
        seq,
        connId: str(raw.connId) ?? '',
        exitCode: num(raw.exitCode) ?? 0,
        durationMs: num(raw.durationMs) ?? 0,
        timedOut: bool(raw.timedOut),
        truncated: bool(raw.truncated),
        cancelled: bool(raw.cancelled),
      }
    case 'foreignJoinAttempt':
      return { kind: 'foreignJoinAttempt', seq, atMs: num(raw.atMs) ?? 0 }
    case 'notice':
      return { kind: 'notice', seq, message: str(raw.message) ?? '' }
    default:
      return { kind: 'unknown', seq, raw }
  }
}

/**
 * `GET /api/debug-sessions/current` 的响应。
 *
 * `riskLines` **两种形态下都在**（服务端 `debug_session_current` 刻意如此）：发起前那一屏
 * 还没有会话，而"两句风险提示"只有 Rust 侧那一个真相源 —— 前端自己再写一份的后果是
 * 其中一份漏掉某句关键约束（`text.rs` 文件头），而漏掉的那份不会报错。
 */
export interface DebugCurrent {
  view: DebugSessionView | null
  riskLines: string[]
}

function readRiskLines(raw: unknown): string[] {
  return Array.isArray(raw) ? raw.map((l) => str(l)).filter((l): l is string => l != null) : []
}

/**
 * `GET /api/debug-sessions/current`。
 *
 * ⚠️ **两种形态**（服务端刻意的不对称，这里逐字处理，不要"顺手统一"）：
 * * 有会话 ⇒ `ok_json(view)`，即视图的字段**平铺在顶层**（`session` 那一格是快照本身）；
 * * 没有会话 ⇒ `{ok, session: null, riskLines}`。
 *
 * 判据是 `session === null` 这一个值，不是"哪个键在不在"——前者是服务端**显式**给的答案
 * （"这台机器现在没有求助"），后者会因为以后多一个字段而静默走错分支。
 */
export function parseCurrent(raw: unknown): DebugCurrent | null {
  if (!isRecord(raw)) return null
  if (raw.session === null) return { view: null, riskLines: readRiskLines(raw.riskLines) }
  const view = parseView(raw)
  return view ? { view, riskLines: view.riskLines } : null
}

/** `DebugSessionStatus` 的响应体。 */
export function parseStatus(raw: unknown): DebugSessionStatus | null {
  if (!isRecord(raw)) return null
  const generation = num(raw.generation)
  if (generation == null) return null
  return {
    generation,
    view: parseView(raw.view),
    events: Array.isArray(raw.events)
      ? raw.events.map(parseEvent).filter((e): e is DebugEvent => e != null)
      : [],
    gap: bool(raw.gap),
  }
}

/**
 * SSE 的 `id`（以及 `Last-Event-ID`）：`<会话代号>:<seq>`。
 *
 * 🔴 **认不出就返回 `null`，不要退回 `{generation: 0, seq: 0}`**：0 属于第一场会话，而当前
 * 可能是第三场——按一个来路不明的数字裁剪事件，裁多了就是**静默丢事件**（界面从此不动）。
 * 服务端那一侧的同一函数（`ui/mod.rs` 的 `parse_last_event_id`）刻意"退回当前会话的第 0 条"，
 * 因为它是**收端**、收到的是浏览器自动带上的 id；而这里是**发端读取**，认不出时该做的是
 * "当成没有 id"（整场重放），不是"当成某个序号"。
 */
export function parseEventId(raw: string | null | undefined): { generation: number; seq: number } | null {
  if (!raw) return null
  // ⚠️ **必须用整串匹配，不能只 `split(':')` 看两段**：`":"` 拆出来是 `['', '']`，
  // 而 `Number('')` 是 `0` ⇒ 会静默得到 `{generation: 0, seq: 0}` —— 那正是这个函数
  // 存在的理由要避免的那个值（0 属于第一场会话）。
  const m = /^(\d+):(\d+)$/.exec(raw)
  if (!m) return null
  return { generation: Number(m[1]), seq: Number(m[2]) }
}

/* ════════════════════════════════════════════════════════════════════════════
 * 派生
 * ════════════════════════════════════════════════════════════════════════════ */

/** 剩余毫秒。已经过期是 `0`（不是负数——界面要显示"已过期"而不是"-3 分钟"）。 */
export function remainingMs(deadlineMs: number | null | undefined, nowMs: number): number | null {
  if (deadlineMs == null) return null
  return Math.max(0, deadlineMs - nowMs)
}

/** 剩下的时间说成人话（`1 小时 2 分` / `58 分` / `12 秒`）。用于"码剩余时间"。 */
export function humanRemain(ms: number): string {
  const totalSec = Math.floor(ms / 1000)
  const h = Math.floor(totalSec / 3600)
  const m = Math.floor((totalSec % 3600) / 60)
  const s = totalSec % 60
  if (h > 0) return `${h} 小时 ${m} 分`
  if (m > 0) return `${m} 分`
  return `${s} 秒`
}

/** 一条命令的耗时（`0.2s` / `1.5s` / `2 分 3 秒`）——与 CLI 的 `0.2s` 那一栏同一个口径。 */
export function formatCommandDuration(ms: number): string {
  if (ms < 1000) return `${ms}ms`
  const sec = ms / 1000
  if (sec < 10) return `${sec.toFixed(1)}s`
  if (sec < 60) return `${Math.round(sec)}s`
  const m = Math.floor(sec / 60)
  const s = Math.round(sec % 60)
  return s > 0 ? `${m}m${s}s` : `${m}m`
}

/**
 * 一条命令的**结果那一栏**：退出码 / 超时 / 取消 / 没跑起来。
 *
 * 🔴 **四档必须分开**（`CommandRecord` 的注释：只看 `exitCode` 时"跑了但失败"与"压根没跑"
 * 是同形的）。返回中文原文由调用方交给 `raw()` 走双语——**它是一句结构化的结论，不是自由文本**。
 */
export function commandResult(cmd: DebugCommand): string {
  if (cmd.rejected != null) return `没跑起来：${cmd.rejected}`
  if (cmd.cancelled) return '已取消'
  if (cmd.timedOut) return `超时（退出码 ${cmd.exitCode ?? '—'}）`
  if (cmd.exitCode == null) return '进行中'
  const dur = cmd.durationMs == null ? '' : ` · ${formatCommandDuration(cmd.durationMs)}`
  return `退出 ${cmd.exitCode}${dur}${cmd.truncated ? ' · 输出被截断' : ''}`
}

/** 一行**列表内容**：命令列表（新的在上）与"陌生人尝试"两类共用一种形状。 */
export type DebugRow =
  | { kind: 'command'; seq: number; atMs: number; cmd: DebugCommand }
  | { kind: 'warning'; seq: number; atMs: number | null; text: string }
  | { kind: 'unknown'; seq: number; atMs: number | null; kindName: string }

/**
 * 把快照里的命令列表与事件流里的那两样**不在快照里**的东西合成一列（新的在上）。
 *
 * 排序键是 `seq`——**命令与事件共用同一个序号空间**（`host.rs` 的 `next_seq`），所以
 * "陌生人尝试"能刚好插在它发生时那两条命令之间。按时间戳排是错的：事件的 `atMs` 可能没有
 * （`Notice` 就没有），而"没有时间戳"与"时间是 0"在排序里同形。
 */
export function debugRows(view: DebugSessionView, events: DebugEvent[]): DebugRow[] {
  const rows: DebugRow[] = view.session.commands.map((cmd) => ({
    kind: 'command' as const,
    seq: cmd.seq,
    atMs: cmd.startedAtMs,
    cmd,
  }))
  for (const evt of events) {
    switch (evt.kind) {
      case 'foreignJoinAttempt':
        rows.push({ kind: 'warning', seq: evt.seq, atMs: evt.atMs, text: '有人用错误的配对码尝试加入（已拒绝）' })
        break
      case 'notice':
        rows.push({ kind: 'warning', seq: evt.seq, atMs: null, text: evt.message })
        break
      case 'unknown':
        rows.push({ kind: 'unknown', seq: evt.seq, atMs: null, kindName: str(evt.raw.kind) ?? '?' })
        break
      default:
        // `phaseChanged` / `connOpened` / `connClosed` / 命令的起止**不进这一列**：
        // 它们是状态机噪音，而命令列表本身已经表达了"这条命令在跑/跑完了"。
        break
    }
  }
  return rows.sort((a, b) => b.seq - a.seq)
}

/**
 * 把一串事件按 `seq` 收进一个去重的列表（升序）。
 *
 * **去重是必须的**：SSE 重连时浏览器带 `Last-Event-ID`，但服务端那次 catch-up
 * （`ui/mod.rs` 的 `push_events`）会把**缓冲里的整段**重放一遍——少了去重，
 * 用户会看到同一条命令出现两遍。
 */
export function mergeEvents(prev: DebugEvent[], incoming: DebugEvent[]): DebugEvent[] {
  const bySeq = new Map<number, DebugEvent>()
  for (const evt of prev) bySeq.set(evt.seq, evt)
  for (const evt of incoming) bySeq.set(evt.seq, evt)
  return [...bySeq.values()].sort((a, b) => a.seq - b.seq)
}

/**
 * 这一批事件里，**有没有需要"回读一次全量"的**。
 *
 * 命令的终态（退出码、耗时、被拒）只有快照里有（`reject_command` 不发事件），
 * 所以收到命令相关事件时要重新拉一次 `GET current`。**不要在客户端自己把事件拼成命令记录**：
 * 那等于把服务端那份记账（`connId` 对一条记录、被拒的命令、截断标记）在前端重写一遍，
 * 而两处不一致时不会有任何东西报错。
 */
export function needsRefetch(events: DebugEvent[]): boolean {
  return events.some(
    (e) => e.kind === 'phaseChanged' || e.kind === 'commandStarted' || e.kind === 'commandFinished',
  )
}

/**
 * 事件流**开头就缺了**吗（重放时缓冲已经滚掉了最早那几条）。
 *
 * 判据是"我拿到的第一条不是 1 号"——与服务端 `status().gap` 同一个口径。真发生时界面要
 * **说出来**（"更早的若干条已经不在缓冲区里"），不要假装这就是全部：静默地少几条
 * 与"真的只发生了这几条"在界面上同形。
 */
export function historyGap(events: DebugEvent[]): boolean {
  if (events.length === 0) return false
  return events[0].seq > 1
}
