import { fmtBytes, fmtDuration, fmtEffectiveSpeed } from '@/lib/format'
import { useI18n } from '@/i18n-react'

/**
 * 同步进度面板（旧页面 `#sync-panel-host` / `renderSyncPanel`）。
 *
 * 迁移自 `96393a76`（展示同步进度）+ `5e902f0c`（收口终态与退化语义），保留那 10 条契约：
 * 面板在 **tabs 之外**（日志页、诊断页也看得见——同步是整次构建的阶段，不专属概览页）；
 * `preparing` / `transferring` / `applying` 三态各有明确文案；**elapsed 在两条事件之间
 * 继续走字**（由 `useNow(1000)` 驱动，见 App 传入的 `now`）；终态由 `activeSyncProgress`
 * 收起（它返回 null 时这里不渲染任何东西）。
 *
 * 三态文案是**判据不是美化**：`preparing` 与 `applying` 都没有可信的百分比——前者在
 * 扫描/打包（还不知道总量），后者传输已完成、在等 runner 落盘（进度由 runner 决定）。
 * 这两种情况下把进度条画成 0% 或 100% 都会**说谎**，所以各自给固定形态 + 一句人话。
 */
export function SyncPanel({ progress, now }: { progress: Record<string, unknown> | null; now: number }) {
  return (
    // 🔴 宿主**始终渲染**（`#sync-panel-host` 是 E2E 与旧页面的稳定钩子），
    // 没进度时靠 `empty:hidden` 收起——等价于旧页面 `#sync-panel-host:empty { display: none }`。
    // ⚠️ **不要再给它加内边距**（2026-09-12，visual-qa M21）：这里原先是 `px-4 pt-2.5`，
    // 那是它还在**页面顶部**时写的；搬进右侧检查器后，内边距与外层叠加把卡片挤到 243px
    // （检查器 300 - 右内边距 20 - 两层 16×2），标题当场折成「同步 / 传输 / 中」三行。
    // 现在它与检查器里其它卡片一样**直接落在容器上**，宽度由容器统一决定。
    <div id="sync-panel-host" className="shrink-0 empty:hidden">
      {progress ? <SyncPanelBody progress={progress} now={now} /> : null}
    </div>
  )
}

function SyncPanelBody({ progress: p, now }: { progress: Record<string, unknown>; now: number }) {
  const { t } = useI18n()
  const total = Number(p.bytesTotal || 0)
  const sent = Number(p.bytesSent || 0)
  const pct = total > 0 ? Math.min(100, Math.floor((sent * 100) / total)) : 0
  // 已用 = 服务端给的 elapsed + 本地这一侧的等待时间。基准是 **`seenAt`**（本地首次看到这条
  // 进度的时刻），不是信封的 `recvAtMs`——后者是服务端记录时刻，SSE 回放时会差出整段构建时长
  // （详见 lib/network.ts `activeSyncProgress` 的注释）。
  const seenAt = Number(p.seenAt || now)
  const elapsed = Number(p.elapsedMs || 0) + Math.max(0, now - seenAt)

  const phase = String(p.phase || 'preparing')
  const title = t(phase === 'preparing' ? '正在准备同步' : phase === 'applying' ? '等待 runner 落盘' : '同步传输中')
  const note = t(phase === 'preparing' ? '正在扫描/打包' : phase === 'applying' ? '传输已完成' : '已发送（不代表 runner 已应用）')
  // 只有 transferring 的百分比可信；preparing 固定 35%（"在动，但说不准"），applying 是 100%。
  const barWidth = phase === 'applying' ? 100 : phase === 'preparing' ? 35 : pct

  const detail = phase === 'transferring' ? `${pct}% · ${fmtBytes(sent)} / ${fmtBytes(total)}` : ''
  const speed = Number(p.throughputBytesPerSecond) > 0 ? ` · ${fmtEffectiveSpeed(Number(p.throughputBytesPerSecond))}` : ''
  const eta = p.etaMs != null ? ` · ETA ${fmtDuration(Number(p.etaMs))}` : ''

  // 详情行（百分比 / 字节 / 速度 / ETA）——**不放在标题同一行**，见下面注释。
  const detailLine = `${detail}${speed}${eta}`

  return (
    // 🔴 版式照设计稿「右侧检查器」里的同步卡（原型 §详情·右侧检查器）：**竖排**
    // 标题 12px/600 独占一行 → 进度条 h6 → 详情行（mono 11px）→ 「已用 X · 说明」。
    // ⚠️ 原先是「标题 + `ml-auto` 详情」的**横排**：在 300px 宽的检查器里那两段放不下，
    // 标题被压成三行（visual-qa M21 的真机截图）。这里改成竖排后，窄列里也不会再折。
    // 卡片外观也换成与检查器其它卡一致的那套（`bg-card` + `ring-1`，原来是半透明的 `bg-muted/50`）。
    <div data-sync-panel className={`sync-panel sync-panel-${phase} rounded-lg bg-card p-3 ring-1 ring-foreground/10`}>
      <div className="sync-panel-head">
        <div className="sync-panel-title text-xs font-semibold whitespace-nowrap">{title}</div>
      </div>
      <div className="sync-panel-track my-2 h-1.5 overflow-hidden rounded-full bg-border">
        <div
          className={`sync-panel-bar h-full rounded-full bg-primary transition-[width] duration-150 ease-linear${
            phase === 'preparing' ? ' animate-pulse' : ''
          }`}
          style={{ width: `${barWidth}%` }}
        />
      </div>
      {detailLine ? (
        // `break-all`：窄列里 `112 KB/s · ETA 10 秒` 这种串必须能断，否则又会把卡片撑宽。
        <div className="sync-panel-detail font-mono text-[11px] break-all text-muted-foreground tabular-nums">{detailLine}</div>
      ) : null}
      <div className="sync-panel-meta mt-1 text-[11px] text-muted-foreground">
        {t('已用')} {fmtDuration(elapsed)} · {note}
      </div>
    </div>
  )
}
