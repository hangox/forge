// manager/web/src/lib/format.ts
//
// 时长 / 字节 / 相对时间 / 日期时间格式化。全站统一入口，避免每个页面各写一套（04 篇工程结构）。

const MINUTE = 60_000
const HOUR = 60 * MINUTE
const DAY = 24 * HOUR

function runtimeLocale(): 'zh-CN' | 'en-US' {
  return typeof document !== 'undefined' && document.documentElement.lang.toLowerCase().startsWith('en') ? 'en-US' : 'zh-CN'
}

/** 面向用户的计数格式；ID、版本、路径等身份字符串不应经过此函数。 */
export function formatNumber(value: number, locale: 'zh-CN' | 'en-US' = runtimeLocale()): string {
  return new Intl.NumberFormat(locale).format(value)
}

/** 字节数 → 人类可读（1024 进制，B/KB/MB/GB/TB） */
export function formatBytes(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`
  const units = ['KB', 'MB', 'GB', 'TB']
  let value = bytes / 1024
  let i = 0
  while (value >= 1024 && i < units.length - 1) {
    value /= 1024
    i++
  }
  return `${value.toFixed(value >= 100 ? 0 : 1)} ${units[i]}`
}

/** 字节 + 毫秒时长 → 人类可读速率（"112 KB/s"），复用 formatBytes 的进制/精度规则。
 * 分母是 durationMs，不是任何"原始大小"——调用方决定分子传什么（差量传输字节 vs 原始大小），
 * 这里只管格式化（docs 产物拉取速率展示需求，2026-09-03）。
 * `durationMs<=0` 时速率无定义：不能除以 0，也不该悄悄显示成 0（那会被读成"没有传输"，
 * 跟"耗时字段缺失/异常"完全不是一回事），返回 "—" 让调用方/读者一眼看出这是缺失值。 */
export function formatRate(bytes: number, durationMs: number): string {
  if (durationMs <= 0) return '—'
  const bytesPerSecond = (bytes / durationMs) * 1000
  // 先按两位小数取整再交给 formatBytes——formatBytes 的 <1024 分支不做小数格式化，直接拼
  // 除法算出来的浮点数会漏出 0.30000000000000004 这类长尾（bytes/durationMs*1000 是典型的
  // 会产生浮点余数的运算）。
  return `${formatBytes(Math.round(bytesPerSecond * 100) / 100)}/s`
}

/** 毫秒时长 → "5m38s" / "2m03s" / "45s" / "1h02m" 这类紧凑格式 */
export function formatDurationMs(ms: number): string {
  if (ms < 0) ms = 0
  const totalSeconds = Math.floor(ms / 1000)
  const h = Math.floor(totalSeconds / 3600)
  const m = Math.floor((totalSeconds % 3600) / 60)
  const s = totalSeconds % 60
  if (h > 0) return `${h}h${String(m).padStart(2, '0')}m`
  if (m > 0) return `${m}m${String(s).padStart(2, '0')}s`
  return `${s}s`
}

/** 秒数（后端 etaSeconds 之类）→ "约 4 分钟" / "约 45 秒" */
export function formatEtaSeconds(seconds: number | null, locale = runtimeLocale()): string {
  if (seconds === null) return locale === 'en-US' ? 'Unknown' : '未知'
  if (locale === 'en-US') return seconds < 60 ? `about ${seconds}s` : `about ${Math.round(seconds / 60)}m`
  if (seconds < 60) return `约 ${seconds} 秒`
  return `约 ${Math.round(seconds / 60)} 分钟`
}

/** 相对时间："刚刚" / "3 分钟前" / "2 小时前" / "3 天前" */
export function formatRelativeTime(atMs: number, nowMs: number = Date.now(), locale = runtimeLocale()): string {
  const diff = nowMs - atMs
  if (locale === 'en-US') {
    if (diff < 0 || diff < 10_000) return 'just now'
    if (diff < MINUTE) return `${Math.floor(diff / 1000)}s ago`
    if (diff < HOUR) return `${Math.floor(diff / MINUTE)}m ago`
    if (diff < DAY) return `${Math.floor(diff / HOUR)}h ago`
    return `${Math.floor(diff / DAY)}d ago`
  }
  if (diff < 0 || diff < 10_000) return '刚刚'
  if (diff < MINUTE) return `${Math.floor(diff / 1000)} 秒前`
  if (diff < HOUR) return `${Math.floor(diff / MINUTE)} 分钟前`
  if (diff < DAY) return `${Math.floor(diff / HOUR)} 小时前`
  return `${Math.floor(diff / DAY)} 天前`
}

function pad2(n: number): string {
  return String(n).padStart(2, '0')
}

/** 列表用日期时间："14:32"（今天）/ "昨天 18:08" / "08-15 17:40"（更早，同年）/ "2025-08-15 17:40"（跨年） */
export function formatDateTime(atMs: number, nowMs: number = Date.now(), locale = runtimeLocale()): string {
  if (locale === 'en-US') return new Intl.DateTimeFormat('en-US', { dateStyle: 'short', timeStyle: 'short' }).format(atMs)
  const d = new Date(atMs)
  const now = new Date(nowMs)
  const hhmm = `${pad2(d.getHours())}:${pad2(d.getMinutes())}`

  const isSameDay = d.toDateString() === now.toDateString()
  if (isSameDay) return hhmm

  const yesterday = new Date(now)
  yesterday.setDate(now.getDate() - 1)
  if (d.toDateString() === yesterday.toDateString()) return `昨天 ${hhmm}`

  const isSameYear = d.getFullYear() === now.getFullYear()
  const mmdd = `${pad2(d.getMonth() + 1)}-${pad2(d.getDate())}`
  if (isSameYear) return `${mmdd} ${hhmm}`
  return `${d.getFullYear()}-${mmdd} ${hhmm}`
}

/** 0~1 的比率 → "93%"（四舍五入到整数百分比，与 percentage 量纲区分，见 schema/common.ts） */
export function formatRatioAsPercent(ratio: number): string {
  return `${Math.round(ratio * 100)}%`
}

/** sha256 之类的十六进制串：只显示首尾 4 位 + 省略号 */
export function truncateHash(hash: string, head = 4, tail = 4): string {
  if (hash.length <= head + tail + 1) return hash
  // ⚠️ `tail === 0` 必须单独处理，不能直接 `hash.slice(-tail)`：JS 里 `-0 === 0`，于是
  // `slice(-0)` 等价于 `slice(0)`，返回的是**整串**而不是空串。结果是 `truncateHash(c, 7, 0)`
  // 渲染成「缩写…完整 hash」——缩写完又把全量拼了回去。
  // 2026-08-26 生产 e2e 实测：Workspaces 页 syncedCommit 显示为
  // `a93eafa…a93eafa959b8ac6a497d46579fb9651bbd803187`。这也是该页宽表被裁的放大因素之一。
  // 唯一传 tail=0 的调用点就是 workspaces.tsx 的 syncedCommit。
  const suffix = tail > 0 ? `…${hash.slice(-tail)}` : '…'
  return `${hash.slice(0, head)}${suffix}`
}

/** 计划型任务展示全部步骤，不能把 script[0] 冒充整次调用。 */
export function formatJobCommand(job: { command: string[]; executionPlan?: { beforeScript: string[][]; script: string[][] } }): string {
  if (!job.executionPlan) return job.command.join(" ")
  const plan = job.executionPlan
  const locale = runtimeLocale()
  const prepare = locale === 'en-US' ? 'setup' : '准备'
  const main = locale === 'en-US' ? 'step' : '主步骤'
  return [...plan.beforeScript.map((argv, i) => `[${prepare} ${i + 1}] ${JSON.stringify(argv)}`),
    ...plan.script.map((argv, i) => `[${main} ${i + 1}] ${JSON.stringify(argv)}`)].join("\n")
}
