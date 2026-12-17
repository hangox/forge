/**
 * `network_path_reported` 事件 → 一行摘要。
 *
 * 逐字搬自旧页面 `ui/index.html` 的 `networkPathSummary`。
 *
 * 口径：`selectedHistory` 是真实选择轨迹，**末条**最能说明「实际用的」路径；没有时退回
 * `finalPaths` 里 selected 的那条。缺字段一律得体降级，不抛。
 */

import type { Envelope } from './types'
import { fmtBytes, fmtDuration, fmtEffectiveSpeed, fmtTime } from './format'
import { TERMINAL } from './status'

export function networkPathSummary(ev: Record<string, unknown>): string {
  const history = ev.selectedHistory as Array<{ path?: { relayUrl?: string } }> | undefined
  const finalPaths = ev.finalPaths as Array<{ selected?: boolean; relayUrl?: string }> | undefined
  const chosen = history?.length ? history[history.length - 1]?.path : finalPaths?.find((p) => p.selected)
  const relay = chosen?.relayUrl
  const transportKind = ev.transportKind as string | undefined
  const path = relay ? ` · relay ${relay}` : transportKind === 'http' ? ' · HTTP' : ' · 直连/自动选路'
  const changes = (ev.selectedChangeCount as number) > 0 ? ` · 期间切换过 ${ev.selectedChangeCount} 次路径` : ''
  const missed = (ev.missedEventCount as number) > 0 ? ` · 漏 ${ev.missedEventCount} 个路径事件` : ''
  return `${transportKind}${path}${changes}${missed}${ev.truncated ? ' · 路径历史已截断' : ''}`
}

/**
 * 同步进度事件（`sync_progress`）→ 面板上要显示的那一条。
 *
 * 口径搬自旧页面 `ui/index.html` 的 `onEnvelope`（`96393a76` 引入，`5e902f0c` 收口终态）：
 * **最后一个 `sync_progress` 胜出，终态事件一到就收起**——`sync_completed` / `completed` /
 * `error` / 终态 `status` 四类都算（终态集合复用 `lib/status.ts` 的 `TERMINAL`，不新发明第二套）。
 *
 * 🔴 **比旧实现严一格，这是有意的**：旧 `onEnvelope` 对 `sync_progress` 是**无条件覆盖**
 * `syncProgress`，于是终态之后迟到的进度事件会把面板**重新打开**；而同一次提交里，时间线那一侧
 * 却已经有 `syncClosed` 守卫挡着（`if (syncClosed) continue`）。同一份数据两处语义不一致，
 * 这里统一成**终态即永久关闭**——否则用户会看到一个已经结束的构建再次显示「同步传输中」。
 *
 * 🔴 **`seenAt` 是「本地第一次看到这条进度」的时刻，不是信封的 `recvAtMs`。**
 * 2026-09-11 真机验证抓到的：`recvAtMs` 是**服务端记录这条事件的时刻**，而 SSE 是**从头回放**的
 * （`eventsUrl` 不带 `after`）——打开一个已经跑了 10 分钟的构建时，最后一条 `sync_progress` 的
 * `recvAtMs` 就是 10 分钟前，于是 `elapsedMs`（10 分钟）又叠了一次 `now - recvAtMs`（10 分钟）
 * ⇒「已用」**翻倍**（实测那份数据里显示成了「已用 1 小时 46 分」，而真值是 29 秒）。
 * 旧页面用 `Date.now()` 取本地收到时刻，语义才对；这里等价地由调用方在**信封数组变化的那一刻**
 * 传进来（App 侧是 `useMemo(..., [envelopes])`，只在有新事件时重算）——语义一致，且可测。
 */
export { activeSyncProgress } from './sync-progress'

/** 时间线里那条「就地更新」的同步行摘要（旧页面 `syncProgressSummary`）。 */
export function syncProgressSummary(ev: Record<string, unknown>): string {
  const sent = Number(ev.bytesSent || 0)
  const total = Number(ev.bytesTotal || 0)
  const pct = total > 0 ? `${Math.min(100, Math.floor((sent * 100) / total))}%` : '准备中'
  const phase = ev.phase === 'applying' ? '等待 runner 落盘' : ev.phase === 'preparing' ? '扫描/打包' : '传输'
  const eta = ev.etaMs != null ? ` · ETA ${fmtDuration(Number(ev.etaMs))}` : ''
  return `${phase} · ${pct} · ${fmtBytes(sent)} / ${fmtBytes(total)}${eta}`
}

/** 概览时间线一行。 */
export interface TimelineRow {
  t: string
  phase: string
  extra: string
}

/**
 * 信封流 → 概览时间线（**同类事件最后一条胜出**，重复的出现留在诊断页）。
 *
 * 逐字搬自旧页面 `renderOverview` 的那串 if-else（含每类事件的文案与字段口径）。
 * 搬成纯函数是为了能单测——旧实现混在 DOM 渲染里，一条断言都挂不上。
 */
export function timelineRows(envelopes: Envelope[]): TimelineRow[] {
  const rows: TimelineRow[] = []
  // 同步进度行是**唯一一条会就地改写、且会被删掉**的行，所以单独记它的下标。
  let syncRowIndex: number | null = null
  let syncClosed = false
  /** 终态一到：永久停止再收 `sync_progress`，并把已占的那行删掉（由「同步完成」行接管）。 */
  const closeSyncRow = () => {
    syncClosed = true
    if (syncRowIndex != null) {
      rows.splice(syncRowIndex, 1)
      syncRowIndex = null
    }
  }
  for (const env of envelopes) {
    const ev = env.event || ({} as Envelope['event'])
    const t = fmtTime(env.recvAtMs)
    const num = (v: unknown) => (v == null ? '-' : String(v))
    // 信封 payload 是 `unknown`（各事件字段不同）；下面这几处只做展示，缺字段一律降级。
    const asNum = (v: unknown) => v as number | null | undefined
    // 🔴 同步进度**就地更新**，不是每条事件加一行：一次差量同步会发几十条 `sync_progress`，
    // 逐条入表会把时间线整个冲掉。首次出现时占位，之后原地改写；终态一到整行删除。
    if (ev.event === 'sync_progress') {
      if (syncClosed) continue
      const row: TimelineRow = { t, phase: '同步进度', extra: syncProgressSummary(ev) }
      if (syncRowIndex == null) {
        syncRowIndex = rows.length
        rows.push(row)
      } else {
        rows[syncRowIndex] = row
      }
      continue
    }
    switch (ev.event) {
      case 'job_submitted':
        rows.push({ t, phase: '提交', extra: `队列位次 ${num(ev.workspaceQueuePosition)}` })
        break
      case 'queue':
        rows.push({ t, phase: '排队', extra: `runner 位次 ${num(ev.runnerQueuePosition ?? ev.workspaceQueuePosition)}` })
        break
      case 'runner_allocated':
        rows.push({ t, phase: '分配 runner', extra: (ev.runnerName as string) || '' })
        break
      case 'status':
        rows.push({ t, phase: '状态 → ' + ((ev.jobStatus as string) || '?'), extra: ev.errorCode ? `错误码 ${ev.errorCode}` : '' })
        // 终态 status 同样要收起同步行——`sync_completed` 不是唯一的终点：提交失败 / 被取消的
        // job 会经 status 直接进终态，永远等不到 `sync_completed`。
        if (TERMINAL.has(ev.jobStatus as string)) closeSyncRow()
        break
      case 'sync_completed':
        closeSyncRow()
        rows.push({
          t,
          phase: '同步完成',
          extra: `${ev.mode} · ${ev.files} 文件 / ${fmtBytes(asNum(ev.bytes))} · ${fmtDuration(asNum(ev.durationMs))} · 端到端有效速度 ${fmtEffectiveSpeed(asNum(ev.throughputBytesPerSecond))}`,
        })
        break
      case 'network_path_reported':
        rows.push({ t, phase: '网络路径', extra: networkPathSummary(ev) })
        break
      case 'execution_stats':
        rows.push({ t, phase: '执行统计', extra: `镜像构建 ${ev.imageBuilt ? '是' : '否'} · ${fmtDuration(asNum(ev.durationMs))}` })
        break
      case 'warning':
        rows.push({ t, phase: '⚠ 警告', extra: `${ev.code}: ${ev.message}` })
        break
      case 'error':
        rows.push({ t, phase: '✕ 错误', extra: `${ev.stage}/${ev.code}: ${ev.message}` })
        break
      case 'completed':
        rows.push({ t, phase: '完成', extra: `${ev.jobStatus} · exit ${ev.exitCode}` })
        break
      default:
        break
    }
  }
  return rows
}

/** 信封流里最后一条指定类型的事件（概览顶部的状态 pill 用它）。 */
export function lastOfKind(envelopes: Envelope[], kind: string): Record<string, unknown> | null {
  for (let i = envelopes.length - 1; i >= 0; i--) {
    const ev = envelopes[i].event || ({} as Envelope['event'])
    if (ev.event === kind) return ev
  }
  return null
}
