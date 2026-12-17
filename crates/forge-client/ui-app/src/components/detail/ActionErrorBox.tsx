import type { ActionFailure } from '@/lib/api'
import { Button } from '@/components/ui/button'
import { useI18n } from '@/i18n-react'

/**
 * 「上一次操作失败了」的**常驻**提示（取消 / 重新接上）。
 *
 * ## 为什么不能只靠 toast
 * `useToast` 的提示 **1.8 秒后自动消失** ⇒ 里面**放不了可展开的原始输出**（用户来不及点，
 * 展开的瞬间它也没了）。而服务端从 2026-09-12 起把 `error` 收成一句人话、把 stderr 留回
 * 它自己的字段（`SpawnForgeError::body` 的契约注释）——**原始机器码（如 `ALREADY_TERMINAL`）
 * 只存在于 stderr**。所以必须有一块能停留的地方，否则那份信息就真丢了。
 *
 * ## 为什么是"可展开"而不是直接摊开
 * 原始输出可能多行、可能很长（服务端 `stderr` 字段的语义是**原始输出**：stderr 优先、
 * 没有则用 stdout 兜底——2026-09-12 dev-client 把 stdout 也接进管道之后如此）。直接铺开会把详情页顶下去；折叠起来又必须
 * **让人知道里面有东西** ⇒ 入口文案写死「查看原始输出」（§㊹：不要让人猜那里有事）。
 *
 * ⚠️ **没有 stderr 时整块折叠都不渲染**：渲染一个点开是空的折叠块，比不渲染更糟
 *（用户会以为"原始输出被吞了"）。
 */
export function ActionErrorBox({
  failure,
  onDismiss,
}: {
  failure: ActionFailure | null
  onDismiss: () => void
}) {
  const { t } = useI18n()
  if (!failure) return null
  return (
    <div
      id="action-error"
      className="flex flex-wrap items-start gap-2 rounded-lg border border-err-bd bg-err-bg px-3 py-2 text-xs text-destructive"
    >
      <span className="min-w-0 flex-1 break-words" id="action-error-text">
        {failure.error}
      </span>
      {/* ⚠️ 有 stderr 才渲染（见文件头）。 */}
      {failure.stderr ? (
        <details className="w-full" id="action-error-detail">
          <summary className="cursor-pointer text-[11px] text-muted-foreground">
            {t('查看原始输出')}（{failure.action}）
          </summary>
          <pre
            id="action-error-stderr"
            className="mt-1 max-h-40 overflow-auto rounded-md bg-muted px-2 py-1.5 font-mono text-[10px] break-words whitespace-pre-wrap text-foreground"
          >
            {failure.stderr}
          </pre>
        </details>
      ) : null}
      <Button type="button" variant="outline" size="sm" className="h-6 px-2 text-[11px]" id="action-error-dismiss" onClick={onDismiss}>
        {t('知道了')}
      </Button>
    </div>
  )
}
