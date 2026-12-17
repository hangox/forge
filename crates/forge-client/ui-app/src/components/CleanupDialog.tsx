import { useEffect, useState } from 'react'
import { Loader2 } from 'lucide-react'
import { Button } from '@/components/ui/button'
import { ModalShell } from '@/components/Feedback'
import { fetchHistoryUsage, postCleanup } from '@/lib/api'
import { fmtBytes } from '@/lib/format'
import type { CleanupReport, HistoryUsage } from '@/lib/types'
import { useI18n } from '@/i18n-react'
import { getLocale } from '@/i18n'

/**
 * 「清理历史记录」对话框（设计稿 520px）。
 *
 * ## 🔴 与设计稿的一处**实质**差异：只有一个策略，不是三个
 * 设计稿画了三个单选（「7 天前的日志正文」/「已成功构建的日志」/「全部 build.log」）。
 * 但**服务端只有一个动作**：`POST /api/history/cleanup` 收空体、只删 `build.log` 正文、
 * 跳过看起来还在跑的构建（`file_sink::cleanup_log_bodies`），没有策略参数。
 * 画三个选项而它们做同一件事，是在界面上说一句假话——用户会以为自己选了"只删 7 天前的"，
 * 而实际上全删了。所以这里**只给一个动作**，并把真实数字与真实后果写清楚。
 * （要三种策略得先在服务端加参数，那是新接口。）
 *
 * ## 数字从哪来
 * `GET /api/history/usage` 的**真实值**（`totalBytes` / `logBytes` / 条数 / 三条上限）。
 * 🔴 **不自己算、不写常量**：上限从服务端的 `Limits` 现取，两份迟早分叉，
 * 而分叉的表现是「页面说还能放，实际已经被回收了」。
 */
export function CleanupDialog({
  open,
  onClose,
  onDone,
  toast,
  disabledReason = null,
}: {
  open: boolean
  onClose: () => void
  /** 清理成功后把报告交回外壳（底栏用响应值更新占用）。 */
  onDone: (report: CleanupReport) => void
  toast: (t: string, k?: 'info' | 'error') => void
  /**
   * 写操作不可用的原因（断开 / 这台机器上还没有记录）。带值时**确认键禁用并说明原因**——
   * 那时候按下去也只会得到一个"daemon 不可达"的报错（§㉞：说了但说错，比不说更糟）。
   */
  disabledReason?: string | null
}) {
  const { t } = useI18n()
  const [usage, setUsage] = useState<HistoryUsage | null>(null)
  const [err, setErr] = useState<string | null>(null)
  const [busy, setBusy] = useState(false)

  useEffect(() => {
    if (!open) return
    let alive = true
    setErr(null)
    fetchHistoryUsage()
      .then((u) => {
        if (alive) setUsage(u)
      })
      .catch((e: unknown) => {
        // 服务端的原话**原样给用户**（和 presets 那条同一条纪律）。
        if (alive) setErr(String((e as Error)?.message ?? e))
      })
    return () => {
      alive = false
    }
  }, [open])

  const run = async () => {
    if (busy) return
    setBusy(true)
    try {
      const r = await postCleanup()
      if (r.ok) {
        const report: CleanupReport = {
          ok: true,
          removedLogs: Number(r.data.removedLogs ?? 0),
          freedBytes: Number(r.data.freedBytes ?? 0),
          skippedActive: Number(r.data.skippedActive ?? 0),
        }
        onDone(report)
        onClose()
        // 文案与设计稿一致：说的是"记录仍在左栏"——那正是这个操作的边界。
        const skipped = report.skippedActive > 0 ? (getLocale() === 'en-US' ? `; skipped ${report.skippedActive} active builds` : `，跳过 ${report.skippedActive} 个还在跑的`) : ''
        toast(getLocale() === 'en-US' ? `Freed ${fmtBytes(report.freedBytes)} (${report.removedLogs} log bodies)${skipped}; records remain in the sidebar` : `已释放 ${fmtBytes(report.freedBytes)}（${report.removedLogs} 份日志正文）${skipped}，记录仍在左栏`)
      } else {
        setErr(r.error)
        toast(`${t('清理失败')}：${r.error}`, 'error')
      }
    } finally {
      setBusy(false)
    }
  }

  return (
    <ModalShell
      open={open}
      title={t('清理历史记录')}
      width="md"
      onDismiss={onClose}
      footer={
        <div className="flex justify-end gap-2">
          <Button type="button" variant="outline" id="cleanup-cancel" onClick={onClose}>
            {t('取消')}
          </Button>
          <Button
            type="button"
            id="cleanup-confirm"
            disabled={busy || !!err || !usage || !!disabledReason}
            title={disabledReason ?? undefined}
            onClick={run}
          >
            {busy ? t('清理中…') : usage ? (getLocale() === 'en-US' ? `Free ${fmtBytes(usage.logBytes)}` : `释放 ${fmtBytes(usage.logBytes)}`) : t('释放')}
          </Button>
        </div>
      }
    >
      <div className="text-xs text-muted-foreground">
        {t('只删 build.log 正文，保留 meta 与事件——左栏不会少一行，只是那条构建看不到日志了。')}{' '}
        <b>{t('看起来还在跑的构建会被跳过')}</b>。
      </div>

      {disabledReason ? (
        <div id="cleanup-blocked" className="rounded-lg border border-warn-bd bg-warn-bg px-2.5 py-2 text-xs text-warn">
          {disabledReason}
        </div>
      ) : null}

      {err ? (
        <div id="cleanup-error" className="rounded-lg border border-err-bd bg-err-bg px-2.5 py-2 text-xs break-words text-destructive">
          {err}
        </div>
      ) : usage ? (
        <div id="cleanup-usage" className="rounded-lg border border-border bg-muted/40 px-3 py-2 text-xs">
          <div className="flex items-baseline gap-1.5">
            <span className="text-muted-foreground">{t('可释放')}</span>
            <b className="font-mono text-sm">{fmtBytes(usage.logBytes)}</b>
            <span className="text-muted-foreground">
              {getLocale() === 'en-US' ? `(log bodies; history total ${fmtBytes(usage.totalBytes)}, the rest is metadata and events)` : `（日志正文；整个 history 共 ${fmtBytes(usage.totalBytes)}，其余是 meta 与事件）`}
            </span>
          </div>
          <div className="mt-1 text-muted-foreground">
            {getLocale() === 'en-US' ? `${usage.jobCount} records${usage.pendingCount > 0 ? ` + ${usage.pendingCount} pending` : ''} · auto cleanup limit ${fmtBytes(usage.limitBytes)} / ${usage.limitJobs} records / ${usage.limitDays} days` : `共 ${usage.jobCount} 条记录${usage.pendingCount > 0 ? ` + ${usage.pendingCount} 条待提交` : ''} · 自动回收上限 ${fmtBytes(usage.limitBytes)} / ${usage.limitJobs} 条 / ${usage.limitDays} 天`}
          </div>
        </div>
      ) : (
        <div className="flex items-center gap-1.5 text-xs text-muted-foreground">
          <Loader2 className="size-3 animate-spin" />
          {t('正在读历史占用…')}
        </div>
      )}
    </ModalShell>
  )
}
