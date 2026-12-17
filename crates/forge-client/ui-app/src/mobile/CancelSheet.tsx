import { Button } from '@/components/ui/button'
import type { CancelSheetProps } from './contracts'
import { useI18n } from '@/i18n-react'

/**
 * M7 · 取消确认 sheet（**底部 sheet，不是居中对话框**，§一 那张表）。
 *
 * 三条不可改的文案/语义（`contracts.ts` 的 `CancelSheetProps` 注释逐条列过，这里只写为什么）：
 *
 * 1. 🔴 **说明里必须有「不可撤销」**：这句话是用户按下确认前唯一一次被告知"这一步收不回来"。
 *    省略它 = 把一次不可逆操作做成一次普通点击。
 * 2. 🔴 **左边那颗按钮叫「继续等」，不叫「取消」**：这一屏上"取消"有两个意思
 *    （取消构建 / 取消这个 sheet）。PC 侧同一个确认框（`Feedback.tsx` 的 `ModalShell`）
 *    与 M17 那条断言都是「继续等」，两端是同一套数据、另一套外壳 ⇒ 口径必须一致。
 * 3. 🔴 **文案是原样命令（mono）**：用户要能一眼确认"我取消的是哪一条"。
 *    没有命令（`command === null`）时**不显示那一行**，而不是显示一个空框。
 *
 * 与 PC 侧 `hooks/useCancel.ts` 的分工：这里**只负责问**；请求怎么发、失败怎么讲、
 * 终态从哪来，全在调用方（`onConfirm`）。所以这个组件没有 loading→success 状态机，
 * 只有一个 `busy`（请求在飞）——避免"界面上自己把状态改成已取消"那种伪造。
 */
export function CancelSheet({ open, command, busy, onDismiss, onConfirm }: CancelSheetProps) {
  const { t } = useI18n()
  if (!open) return null
  const cmd = command && command.length > 0 ? command.join(' ') : null
  return (
    <div id="m-cancel-sheet" data-state={busy ? 'busy' : 'open'} className="absolute inset-0 z-50 flex flex-col justify-end">
      {/* 遮罩：点它 = 继续等（同一件事的两个入口，不能一个能关一个不能）。 */}
      <div
        id="m-cancel-sheet-backdrop"
        className="absolute inset-0 bg-black/50"
        onClick={busy ? undefined : onDismiss}
      />
      <div className="relative rounded-t-2xl border-t border-border bg-background p-4 pb-[calc(10px+env(safe-area-inset-bottom))]">
        <div className="text-sm font-semibold">{t('取消这次构建？')}</div>

        {cmd ? (
          <div
            id="m-cancel-sheet-cmd"
            className="mt-2 rounded-lg bg-muted px-2.5 py-2 font-mono text-xs break-words text-muted-foreground"
          >
            {cmd}
          </div>
        ) : null}

        <div className="mt-2 text-xs leading-relaxed text-muted-foreground">
          {t('正在运行的构建会被要求停止；已产生的产物会被丢弃。请求发给 manager，不可撤销。')}
        </div>

        <div className="mt-4 flex gap-2">
          <Button
            id="m-cancel-sheet-keep"
            type="button"
            variant="outline"
            disabled={busy}
            onClick={onDismiss}
            className="h-11 flex-1"
          >
            {t('继续等')}
          </Button>
          <Button
            id="m-cancel-sheet-confirm"
            type="button"
            // 不可逆动作走 destructive 语气（10% 底 + 红字），与 PC 侧 M17 断言的是同一套类串。
            variant="destructive"
            disabled={busy}
            aria-busy={busy}
            data-state={busy ? 'busy' : 'idle'}
            onClick={onConfirm}
            className={`h-11 flex-1${busy ? ' opacity-50' : ''}`}
          >
            {busy ? t('取消中…') : t('取消构建')}
          </Button>
        </div>
      </div>
    </div>
  )
}
