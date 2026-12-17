import { Button } from '@/components/ui/button'
import type { ConfirmSheetMProps } from './contracts'

/**
 * M12b · 通用底部确认 sheet。
 *
 * ## 为什么不能直接复用 `CancelSheet`
 * `hooks/useDeleteJob.ts` 的 `ask` 带的是**它自己的**文案（标题「删除这条构建记录？」、
 * 确认键「删除」、`tone: 'destructive'`），而 `CancelSheet` 那一套（「取消这次构建？」/
 * 「继续等」/「取消构建」）是**写死的**、且是 M7 的验收基线（`contracts.ts` 的
 * `CancelSheetProps` + 稳定 id 约定 / `docs/client/移动端稳定id约定.md`）。
 * ⇒ 把取消那条通路的 `ask` 原样给删除用，用户会在一个写着"取消构建"的框里按下"删除"
 * ——这正是 CLAUDE.md §㉞ 那条「不是不说话，是说了但说错了」。
 * ⇒ 两个消费方各配一个 ask 适配器（外壳里就是这么接的）：`useCancel` → `CancelSheet`，
 * `useDeleteJob` → 这里。
 *
 * ## 与 `ActionSheetM`（M12a）的分工
 * 那个是**菜单**（一列可选动作、点一行即执行），这个是**确认**（一件事、两个答案）。
 * 不把两者合成一个组件：菜单没有"否"这个语义，而确认没有"N 选一"。
 *
 * ## 视觉
 * 与 `CancelSheet` 逐条同源（遮罩 `bg-black/50` + `rounded-t-2xl border-t border-border` +
 * 安全区 `calc(10px + env(safe-area-inset-bottom))` + 两颗 `h-11 flex-1` 按钮），
 * 只是文案与锚点不同。**正文用 `whitespace-pre-wrap` + mono**：它可能多行
 * （命令 / cwd / 说明三段），`whitespace-normal` 会把换行吃掉、把三段挤成一坨。
 *
 * ## 稳定属性
 * `#m-confirm-sheet` / `#m-confirm-sheet-backdrop` / `#m-confirm-sheet-msg` /
 * `#m-confirm-sheet-cancel` / `#m-confirm-sheet-ok`（语气进 `data-variant`，约定 ③）。
 */
export function ConfirmSheetM({
  title,
  message,
  confirmLabel,
  cancelLabel,
  tone = 'default',
  onDismiss,
  onConfirm,
}: ConfirmSheetMProps) {
  return (
    <div id="m-confirm-sheet" data-variant={tone} className="absolute inset-0 z-50 flex flex-col justify-end">
      {/* 遮罩：点它 = 否（与 `CancelSheet` 同一处置——一次确认的两个出口都通向同一个答案，
          不能一个能关一个不能）。 */}
      <div id="m-confirm-sheet-backdrop" className="absolute inset-0 bg-black/50" onClick={onDismiss} />
      <div className="relative rounded-t-2xl border-t border-border bg-background p-4 pb-[calc(10px+env(safe-area-inset-bottom))]">
        <div className="text-sm font-semibold">{title}</div>
        <div
          id="m-confirm-sheet-msg"
          className="mt-2 font-mono text-xs leading-relaxed break-words whitespace-pre-wrap text-muted-foreground"
        >
          {message}
        </div>
        <div className="mt-4 flex gap-2">
          <Button id="m-confirm-sheet-cancel" type="button" variant="outline" onClick={onDismiss} className="h-11 flex-1">
            {cancelLabel ?? '取消'}
          </Button>
          <Button
            id="m-confirm-sheet-ok"
            type="button"
            // 不可逆动作走 destructive 语气（10% 底 + 红字）——与 `CancelSheet` 的确认键
            // 同一套类串（`variant="destructive"`），不是这里另定的配色。
            variant={tone === 'destructive' ? 'destructive' : 'default'}
            onClick={onConfirm}
            className="h-11 flex-1"
          >
            {confirmLabel}
          </Button>
        </div>
      </div>
    </div>
  )
}
