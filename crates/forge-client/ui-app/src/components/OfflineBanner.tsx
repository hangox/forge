import { AlertTriangle } from 'lucide-react'
import { Button } from '@/components/ui/button'
import { useCopy } from '@/components/useCopy'
import { FORGE_UI_CMD } from '@/lib/connection'
import { useI18n } from '@/i18n-react'
import { getLocale } from '@/i18n'

/**
 * 「与本机 forge 失去连接」的横幅（设计稿 B3，文案逐字取自原型）。
 *
 * ## 它为什么必须存在
 * 这个页面本身是 daemon 发的 ⇒ "页面还开着、daemon 已经没了"是**真实状态**。
 * 没有这条横幅时，用户看到的是一屏**一直不更新的旧数据**——而它看起来像"构建还在跑"
 * （列表里那条确实还写着 `running`，只是时间戳不再前进）。这是最坏的一类失效：
 * 不是"什么都不说"，而是"说了但说错了"。
 *
 * ## 位置与形态（设计稿原文）
 * **页头正下方**、横跨整页宽、不遮挡内容；flex + gap 10px、可换行；
 * 下边框 1px `--warn-bd`、底 `--warn-bg`、字 `--warn`、padding 7px 16px、12px、出现时 slidein .2s。
 *
 * ⚠️ 与设计稿的**一处内部差异**（肉眼看不出，但要说清）：触发信号这里用的是
 * `/api/health` 探活失败（`useConnection`），而交接文档 §2.4 写的是「EventSource onerror
 * 或 `/api/jobs` 连续 2 次失败」。三者在本机是同一次 daemon 消失的三个侧面；用独立探活口
 * 的好处是它**不掺别的失败原因**（`/api/jobs` 还可能因为服务端 5xx / 解析错而失败，
 * 那些跟"连不连得上"是两件事）。退避节奏 1s→2s→4s→…≤15s 与设计稿一致。
 */
export function OfflineBanner({
  nextProbeMs,
  probing,
  onRetry,
  toast,
}: {
  /** 下一次自动重试的间隔（ms）——设计稿的倒计时就是它。 */
  nextProbeMs: number
  /** 正在重试（探针在飞）⇒ 文案换成「正在重试…」。 */
  probing: boolean
  onRetry: () => void
  toast: (t: string, k?: 'info' | 'error') => void
}) {
  const { copy } = useCopy()
  const { t } = useI18n()
  const seconds = Math.max(0, Math.round(nextProbeMs / 1000))

  return (
    <div
      id="offline-banner"
      role="status"
      aria-live="polite"
      className="animate-in slide-in-from-top-1 fade-in flex shrink-0 flex-wrap items-center gap-x-2.5 gap-y-1 border-b border-warn-bd bg-warn-bg px-4 py-[7px] text-xs text-warn duration-200"
    >
      <AlertTriangle className="size-3.5 shrink-0" />
      <b className="font-semibold whitespace-nowrap">{t('与本机 forge 失去连接')}</b>
      <span className="min-w-[260px] flex-1">
        {t('已显示的数据仍然有效；发起、取消、重跑暂时不可用。')}{' '}
        {probing ? t('正在重试…') : getLocale() === 'en-US' ? `Retrying automatically in ${seconds}s…` : `${seconds} 秒后自动重试…`}
      </span>
      <Button
        type="button"
        variant="outline"
        size="sm"
        id="offline-retry"
        className="h-6 shrink-0 rounded-md border-warn-bd bg-background px-2 text-[11px] text-foreground"
        onClick={onRetry}
      >
        {t('立即重试')}
      </Button>
      {/* 「forge ui」是**复制命令**、不是链接：浏览器里跑不了 shell，而那条命令正是
          "daemon 换了端口、旧页面再也连不回去"的出路（`cli/ui.rs` 的模块头写着它的职责：
          确保 daemon 在跑，并把带 token 的新链接打开）。 */}
      <Button
        type="button"
        variant="outline"
        size="sm"
        id="offline-forge-ui"
        className="h-6 shrink-0 rounded-md border-warn-bd bg-background px-2 font-mono text-[11px] text-foreground"
          onClick={() => copy(FORGE_UI_CMD, { flash: t('已复制'), ok: `${t('已复制')}：${FORGE_UI_CMD}`, fail: t('复制失败') }, toast)}
      >
        forge ui
      </Button>
    </div>
  )
}
