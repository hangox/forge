/**
 * 时间/体积格式化。
 *
 * 🔴 这些函数是**逐字从旧页面 `ui/index.html` 搬过来的**，连注释里的边界判据一起。
 * 旧实现下面挂着一批带正则打穿的回归（fmtDuration 的 59999ms 进位抖动、fmtBytes 的
 * 1048575B→"1024KB"、fmtTime 的跨年必须带年份），迁移时把它们搬到 vitest
 * （`format.test.ts`）**用同一批期望值**继续钉住——改这里的任何一行，那边的断言会红。
 *
 * 判据（team-lead 定的）：一眼能读懂，不需要心算。
 */

import { getLocale } from '@/i18n'

/** 相对时间：越近越精确、越远越粗。60 秒内保留秒精度是有意的——用户正盯着构建进度。 */
export function fmtAgo(agoSec: number | null | undefined): string {
  // NaN/Infinity：isFinite 双保险（badge 已钳位，这里兜住其它调用点）。
  if (agoSec == null || !Number.isFinite(agoSec) || agoSec < 0) return '—'
  if (getLocale() === 'en-US') {
    if (agoSec < 60) return `${agoSec}s ago`
    if (agoSec < 3600) return `${Math.floor(agoSec / 60)}m ago`
    if (agoSec < 86400) return `${Math.floor(agoSec / 3600)}h ago`
    if (agoSec < 7 * 86400) return `${Math.floor(agoSec / 86400)}d ago`
  } else {
    if (agoSec < 60) return `${agoSec} 秒前`
    if (agoSec < 3600) return `${Math.floor(agoSec / 60)} 分钟前`
    if (agoSec < 86400) return `${Math.floor(agoSec / 3600)} 小时前`
    if (agoSec < 7 * 86400) return `${Math.floor(agoSec / 86400)} 天前`
  }
  const d = new Date(Date.now() - agoSec * 1000)
  return getLocale() === 'en-US' ? `${d.getMonth() + 1}/${d.getDate()}` : `${d.getMonth() + 1}月${d.getDate()}日`
}

/** 时长：秒 → 分 → 小时 → 天。 */
export function fmtDuration(ms: number | null | undefined): string {
  // NaN/Infinity 同守；🔴 进位抖动（reviewer 打穿：59999ms → "60.0s" 与 60000ms
  // → "1 分 0 秒" 两种形态）：整秒化之后再分档，59.95s 以下才带小数。
  if (ms == null || !Number.isFinite(ms) || ms < 0) return '—'
  const s = ms / 1000
  const totalSec = Math.round(s)
  if (s < 59.95) return `${s.toFixed(1)}s`
  const m = Math.floor(totalSec / 60)
  const sec = totalSec - m * 60
  const h = Math.floor(m / 60)
  // 🔴 超 48 小时补「天」档（reviewer：27777 小时 46 分要心算）。
  if (h >= 48) return getLocale() === 'en-US'
    ? `${Math.floor(h / 24)}d ${h - Math.floor(h / 24) * 24}h`
    : `${Math.floor(h / 24)} 天 ${h - Math.floor(h / 24) * 24} 小时`
  if (m < 60) return getLocale() === 'en-US' ? `${m}m ${sec}s` : `${m} 分 ${sec} 秒`
  return getLocale() === 'en-US' ? `${h}h ${m - h * 60}m` : `${h} 小时 ${m - h * 60} 分`
}

/** 绝对时间：同一天只给 HH:MM；跨天 M/D HH:MM；**跨年必须带年份**（不带会被读成今年）。 */
export function fmtTime(ms: number | null | undefined): string {
  if (!ms) return '—'
  const d = new Date(ms)
  const now = new Date()
  const hm = `${String(d.getHours()).padStart(2, '0')}:${String(d.getMinutes()).padStart(2, '0')}`
  if (d.toDateString() === now.toDateString()) return hm
  if (d.getFullYear() === now.getFullYear()) return `${d.getMonth() + 1}/${d.getDate()} ${hm}`
  return `${d.getFullYear()}/${d.getMonth() + 1}/${d.getDate()} ${hm}`
}

/**
 * 「今天 21:12 / 昨天 21:12 / 9/10 21:12」——总览表那列 56px 宽，光给 `21:12`
 * 分不清是哪天，而 `fmtTime` 只对**今天**省略日期。
 *
 * ⚠️ `nowMs` 是**显式参数**（不是内部 `new Date()`）："昨天"是个会随时刻变化的判据，
 * 隐式取当前时间的话这条函数根本没法写确定性的单测。
 * 口径与 `startOfLocalDay` 一致（本地时区自然日），跨年带年份——不带会被读成今年。
 */
export function fmtDayTime(ms: number | null | undefined, nowMs: number): string {
  if (!ms) return '—'
  const d = new Date(ms)
  const hm = `${String(d.getHours()).padStart(2, '0')}:${String(d.getMinutes()).padStart(2, '0')}`
  const day = new Date(ms)
  day.setHours(0, 0, 0, 0)
  const today = new Date(nowMs)
  today.setHours(0, 0, 0, 0)
  const diffDays = Math.round((today.getTime() - day.getTime()) / 86_400_000)
  // 🔴 设计稿（visual-qa m12）：**这一列 56px 宽**，形态就是「14:31 / 昨天」——
  // 今天只给时刻、昨天只给「昨天」、更早给日期（同年 `9/9`、跨年 `25/12/31`）。
  // 原来每种都带 `HH:mm`（「今天 05:10」62px、「9/11 23:30」更宽）⇒ 挤进命令列。
  // ⚠️ **精确时刻没有丢**：那一行的 `title` 里是完整本地时间（`Dashboard` 的 `RecentRow`），
  // 详情页头部也有「开始时间」。
  if (diffDays === 0) return hm
  if (diffDays === 1) return getLocale() === 'en-US' ? 'Yesterday' : '昨天'
  const now = new Date(nowMs)
  const md = `${d.getMonth() + 1}/${d.getDate()}`
  if (d.getFullYear() === now.getFullYear()) return md
  return `${String(d.getFullYear()).slice(2)}/${md}`
}

/**
 * `meta.command` → 给用户看的一行。
 *
 * 🔴 **`meta.command` 存的是「远端命令」，不含 `forge` / `run`**（真相源
 * `file_sink.rs` 的 `SessionStarted` handler；本机真实 meta 实测形如
 * `["./gradlew", ":main:assembleCommonDebug", "--no-daemon"]`）。
 *
 * ⚠️ 曾经有两处写成 `command.slice(1).join(' ')`——那是假设数组以 `forge` 开头，
 * 于是**每一条都少显示第一个词**（`./gradlew` 被吃掉）。它能潜伏是因为测试 fixture
 * 当时用的是 `['forge','run','./gw','a']`（真实数据里不存在这个形状）⇒ 假 fixture 让
 * 错误的实现看起来是对的。修法是同时改实现与 fixture（见 `format.test.ts` 的反例）。
 */
export function fmtRemoteCommand(command: string[] | null | undefined): string {
  return (command || []).join(' ')
}

/**
 * 带 `forge run ` 前缀的完整形态（详情头部那份口径）。
 *
 * 兼容两种历史形态：老记录是远端命令（补前缀），阶段 0 起 `forgeArgv` 里已经含 `run`
 * 的命令行**原样显示**（否则会拼成 `forge run forge run …`）。
 */
export function fmtForgeCommand(command: string[] | null | undefined): string {
  const argv = command || []
  if (!argv.length) return ''
  return argv[0] === 'forge' ? argv.join(' ') : `forge run ${argv.join(' ')}`
}

/** 体积：B/KB/MB/GB。 */export function fmtBytes(n: number | null | undefined): string {
  if (n == null) return '-'
  const units = ['B', 'KB', 'MB', 'GB']
  let v = n
  let u = 0
  while (v >= 1024 && u < units.length - 1) {
    v /= 1024
    u++
  }
  // 进位修正（qa：1048575B 显示 1024KB）：四舍五入后读数 ≥1024 就升一级，
  // 否则「1024KB」和「1.0MB」在同屏出现时像两种单位。
  if (u < units.length - 1 && Math.round(v) >= 1024) {
    v /= 1024
    u++
  }
  return `${v.toFixed(v >= 100 || u === 0 ? 0 : 1)}${units[u]}`
}

/**
 * §20 口径：throughput = transferredBytes / durationMs，展示标签必须是「端到端有效速度」，
 * 不能冒充纯网络带宽。SyncCompletedEvent 已给出该已算好的字节/秒，不在 UI 重算。
 */
export function fmtEffectiveSpeed(bytesPerSecond: number | null | undefined): string {
  if (bytesPerSecond == null || !Number.isFinite(bytesPerSecond) || bytesPerSecond < 0) return '—'
  return `${(bytesPerSecond / (1024 * 1024)).toFixed(2)} MiB/s`
}

/** HTML 转义——所有进入 innerHTML 的动态文本都必须过它。 */
export function esc(s: unknown): string {
  return String(s).replace(/[&<>"]/g, (c) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;' })[c] as string)
}
