import { useCallback, useEffect, useRef, useState, type ReactNode } from 'react'
import { Dialog as DialogPrimitive } from 'radix-ui'
import { shouldIgnoreModalBackdropClick } from '@/lib/viewport'
import { Button } from '@/components/ui/button'
import { DialogOverlay } from '@/components/ui/dialog'
import { cn } from 'cn'
import { useI18n } from '@/i18n-react'

/**
 * toast + 确认框（shadcn Dialog）。
 *
 * ## 为什么不用 `window.confirm`
 * 旧页面就明确不用原生 confirm（不可控、会被"阻止此页面弹出更多对话框"静默吞掉），
 * 自建 modal 才有确定的行为。这里用 radix Dialog（与 `ui/dialog.tsx` 同一套原语与类串）。
 *
 * ## 两条被真实回归打出来的行为
 * ① **遮罩点击有 250ms 宽限**：原生双击的第二下会落在 modal 渲染之后的遮罩上，
 *    无宽限时用户体感是"确认框开了又立刻消失"（POST 根本没发，看起来却像没点上）。
 *    确认按钮**不受**宽限影响。
 * ② **Esc 的优先级**：先收确认框、再收日志最大化——顺序反了会让 Esc 只收日志、
 *    确认框留在原地，用户再按 Esc 才关，像"要按两次"。
 *
 * ⚠️ **两处刻意的实现选择**（不是"没用好 shadcn"，改动前先读这里）：
 *   - 没有直接用 `ui/dialog.tsx` 的 `DialogContent`：它内部自带 `DialogPortal + DialogOverlay`，
 *     而 `id="ui-modal"` 这个**既有测试钩子**只能挂在遮罩上（页面级测试用
 *     "target === currentTarget" 判定"点的是遮罩"）。所以这里手工组合
 *     `DialogOverlay`（来自 ui/dialog.tsx）+ radix 的 `Content`，类串与 `DialogContent`
 *     逐字相同 ⇒ 视觉一致、钩子还在。
 *   - `onPointerDownOutside` 一律 `preventDefault`：否则 radix 会在**任何**外部按下时直接
 *     关掉，绕过上面那条 250ms 宽限。宽限由遮罩自己的 onClick 实现。
 */

/**
 * 「管理构建历史」的撤销 toast（设计稿 §9.3）：`actionLabel`/`onAction` 给一个可点击的动作
 * （如「撤销」），`durationMs` 覆盖默认的 1.8 秒（撤销窗口要求 10 秒）。
 * **可选、向后兼容**——不传时行为与原来完全一致。
 */
export interface ToastOptions {
  actionLabel?: string
  onAction?: () => void
  durationMs?: number
}

export interface Toast {
  show: (text: string, kind?: 'info' | 'error', opts?: ToastOptions) => void
  node: ReactNode
}

const DEFAULT_TOAST_MS = 1800

export function useToast(): Toast {
  const [toast, setToast] = useState<{ text: string; kind: string; show: boolean; opts: ToastOptions }>({
    text: '',
    kind: 'info',
    show: false,
    opts: {},
  })
  const timerRef = useRef<number | null>(null)

  const show = useCallback((text: string, kind: 'info' | 'error' = 'info', opts: ToastOptions = {}) => {
    setToast({ text, kind, show: true, opts })
    if (timerRef.current != null) window.clearTimeout(timerRef.current)
    timerRef.current = window.setTimeout(
      () => setToast((t) => ({ ...t, show: false })),
      opts.durationMs ?? DEFAULT_TOAST_MS,
    )
  }, [])

  useEffect(() => () => {
    if (timerRef.current != null) window.clearTimeout(timerRef.current)
  }, [])

  return {
    show,
    node: (
      <div
        id="ui-toast"
        role="status"
        aria-live="polite"
        data-kind={toast.kind}
        className={cn(
          'pointer-events-none fixed right-4 bottom-4 z-30 flex items-center gap-2 rounded-md px-3 py-1.5 text-xs shadow-lg transition-all duration-150',
          toast.kind === 'error' ? 'bg-destructive text-white' : 'bg-foreground text-background',
          toast.show ? 'translate-y-0 opacity-100' : 'translate-y-1.5 opacity-0',
        )}
      >
        <span>{toast.text}</span>
        {toast.opts.actionLabel && toast.opts.onAction ? (
          <button
            type="button"
            id="ui-toast-action"
            // toast 本体是 `pointer-events-none`（不挡下面的内容），动作按钮要能点，单独打开。
            className="pointer-events-auto shrink-0 cursor-pointer font-medium underline underline-offset-2"
            onClick={() => {
              toast.opts.onAction?.()
              setToast((t) => ({ ...t, show: false }))
            }}
          >
            {toast.opts.actionLabel}
          </button>
        ) : null}
      </div>
    ),
  }
}

export interface ConfirmOptions {
  title?: string
  message?: string
  confirmLabel?: string
  /**
   * 左边那个按钮的文案。默认「取消」，**取消构建那一路传「继续等」**（设计稿 §5.2）：
   * 那个场合下用户真正在选的是"是现在停下，还是让它继续跑"——
   * 「取消」在这一屏有歧义（取消什么？取消这次构建，还是取消这个对话框？）。
   */
  cancelLabel?: string
  /**
   * 确认按钮的语气。`'destructive'` 走 shadcn 的 `destructive` variant
   * （10% 底 + 红字，**不是**黑底 primary）——设计稿对"会造成不可逆动作"的确认框给的就是这一档。
   */
  tone?: 'default' | 'destructive'
}

/**
 * 对话框外壳：遮罩 + 卡片 + radix 的 Esc / 焦点管理。
 *
 * 🔴 抽出来是因为阶段 3 有四个对话框（发起构建 / 取消 / 清理 / 确认重跑），
 * 而它们的**遮罩语义必须一致**——`#ui-modal` 这个 id 另有三个消费者：
 * ① 页面级测试用它判"对话框开着"；
 * ② `RawEventsOverlay` 用它决定 Esc 该不该归自己（**对话框优先**）；
 * ③ 250ms 遮罩宽限（`lib/viewport.ts` 的 `shouldIgnoreModalBackdropClick`）。
 * 各写一遍必然分叉，而分叉的表现是"某个对话框的 Esc 抢走了日志全屏"这类只在特定
 * 叠加顺序下才出现的行为。
 *
 * ⚠️ **同一时刻只允许一个对话框**（`#ui-modal` 是唯一 id）。由调用方保证——
 * `App` 用单一的 `dlg` 状态，不要同时挂两个。
 *
 * ⚠️ 宽度按设计稿分三档（确认框 384 / 清理 520 / 发起构建 560），**不是随便给的**：
 * 发起构建那张要放"工作目录 chips + 命令输入 + task 列表"，窄了会挤成一列。
 */
export function ModalShell({
  open,
  title,
  message,
  children,
  footer,
  onDismiss,
  width = 'sm',
}: {
  open: boolean
  title: string
  /** 纯文本说明（用 `whitespace-pre-wrap` 显示）。要放表单/列表就用 `children`。 */
  message?: string
  children?: ReactNode
  footer: ReactNode
  onDismiss: () => void
  width?: 'sm' | 'md' | 'lg'
}) {
  const openedAtRef = useRef(0)
  useEffect(() => {
    if (open) openedAtRef.current = performance.now()
  }, [open])

  const maxW = { sm: 'sm:max-w-sm', md: 'sm:max-w-[520px]', lg: 'sm:max-w-[560px]' }[width]

  return (
    <DialogPrimitive.Root open={open} onOpenChange={(next) => { if (!next) onDismiss() }}>
      <DialogPrimitive.Portal>
        <DialogOverlay
          id="ui-modal"
          onClick={(e) => {
            // 只有点在遮罩本身（不是卡片内部）才算取消。
            if (e.target !== e.currentTarget) return
            if (shouldIgnoreModalBackdropClick(performance.now() - openedAtRef.current)) return
            onDismiss()
          }}
        />
        <DialogPrimitive.Content
          data-slot="dialog-content"
          onPointerDownOutside={(e) => e.preventDefault()}
          className={cn(
            // `max-h-[85vh] + overflow-y-auto` 是**兜底**（visual-qa Q4）：对话内容一长
            // （例如 50+ 个工作目录的 chips），卡片会长到把页脚按钮推出视口——
            // 那时用户既看不到「提交」，又没有任何东西提示下面还有内容。
            // 真正该限高的地方是内容本身（见 NewBuildDialog 的 chips），这里只保证"最坏情况下
            // 仍然够得到按钮"。
            'scroll-thin fixed top-1/2 left-1/2 z-50 grid max-h-[85vh] w-full max-w-[calc(100%-2rem)] -translate-x-1/2 -translate-y-1/2 gap-4 overflow-y-auto rounded-xl bg-popover p-4 text-sm text-popover-foreground ring-1 ring-foreground/10 duration-100 outline-none data-open:animate-in data-open:fade-in-0 data-open:zoom-in-95 data-closed:animate-out data-closed:fade-out-0 data-closed:zoom-out-95',
            maxW,
          )}
        >
          <DialogPrimitive.Title id="ui-modal-title" className="text-sm font-semibold">
            {title}
          </DialogPrimitive.Title>
          {message ? (
            <DialogPrimitive.Description
              id="ui-modal-message"
              // 🔴 `[overflow-wrap:anywhere]` **不许改回 `break-words`**——这两者的唯一区别正是
              // 这里要的那个：`break-word` **不参与 min-content 宽度计算**，`anywhere` 参与。
              //
              // 本行的消息里常有**长 cwd / 长命令**（三处调用点都带着，见 GroupBuildButton.tsx、
              // hooks/useDeleteJob.ts、hooks/useCancel.ts）。用 `break-word` 时，那个长 token 让
              // 本行的**最小宽度超过卡片给它的可用宽度**（实测 352 → 374~425，⚠️ **不是**"等于
              // token 的完整宽度"——浏览器仍会在某些位置断行，只是断得不够）⇒ 撑破 `max-w-sm`；
              // 而卡片是上面那行 class 里的 `grid`（本行是它的 grid item，`min-width:auto`），
              // 且 `overflow-y-auto` 会把另一轴也算成 `auto` ⇒ 卡片横向溢出，
              // **页脚 `justify-end` 的按钮被推到卡片右边界之外**（实测 confirmRight 838.4 >
              // cardRight 832）——上面那句"最坏情况下仍然够得到按钮"就此失效，
              // 而页面上没有任何东西提示右边还有内容。
              //
              // 判据与证伪（改这一行之前先跑一次，它会把本类名换回 `break-words` 再验回来）：
              //     bash crates/forge-client/ui-app/scripts/mutation-selftest-modal.sh
              className="font-mono text-xs leading-relaxed [overflow-wrap:anywhere] whitespace-pre-wrap"
            >
              {message}
            </DialogPrimitive.Description>
          ) : null}
          {children}
          {footer}
        </DialogPrimitive.Content>
      </DialogPrimitive.Portal>
    </DialogPrimitive.Root>
  )
}

export interface Confirm {
  ask: (opts: ConfirmOptions) => Promise<boolean>
  cancel: () => void
  isOpen: boolean
  node: ReactNode
}

export function useConfirm(): Confirm {
  const { t, raw } = useI18n()
  const [state, setState] = useState<{ open: boolean; opts: ConfirmOptions }>({ open: false, opts: {} })
  const resolveRef = useRef<((ok: boolean) => void) | null>(null)
  const buttonRef = useRef<HTMLButtonElement | null>(null)

  const settle = useCallback((ok: boolean) => {
    setState((s) => ({ ...s, open: false }))
    const resolve = resolveRef.current
    resolveRef.current = null
    if (resolve) resolve(ok)
  }, [])

  const ask = useCallback((opts: ConfirmOptions) => {
    setState({ open: true, opts })
    // 焦点落到确认按钮：键盘用户直接回车即可，且与旧页面行为一致。
    window.setTimeout(() => buttonRef.current?.focus(), 0)
    return new Promise<boolean>((resolve) => {
      resolveRef.current = resolve
    })
  }, [])

  const cancel = useCallback(() => settle(false), [settle])

  const node = (
    <ModalShell
      open={state.open}
      title={state.opts.title ? raw(state.opts.title) : t('确认操作')}
      message={state.opts.message ? raw(state.opts.message) : ''}
      onDismiss={() => settle(false)}
      footer={
        <div className="flex justify-end gap-2">
          <Button type="button" variant="outline" id="ui-modal-cancel" onClick={() => settle(false)}>
            {state.opts.cancelLabel ? raw(state.opts.cancelLabel) : t('取消')}
          </Button>
          <Button
            type="button"
            variant={state.opts.tone === 'destructive' ? 'destructive' : 'default'}
            id="ui-modal-confirm"
            ref={buttonRef}
            onClick={() => settle(true)}
          >
            {state.opts.confirmLabel ? raw(state.opts.confirmLabel) : t('确定')}
          </Button>
        </div>
      }
    />
  )

  return { ask, cancel, isOpen: state.open, node }
}
