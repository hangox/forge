import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { ConfirmSheetM } from './ConfirmSheetM'
import type { ConfirmSheetMProps } from './contracts'

/**
 * M12b · 通用确认 sheet（删除那条通路用它，取消那条用 `CancelSheet`——见组件文件头）。
 *
 * 这里验的是**搬运**：文案来自 `useDeleteJob` 的 `ConfirmOptions`，组件一个字段都不该自己编。
 * 判据走 `#m-confirm-sheet*` 五个稳定 id 与 `data-variant`。
 */

;(globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT: boolean }).IS_REACT_ACT_ENVIRONMENT = true

let container: HTMLDivElement | null = null
let root: Root | null = null

afterEach(() => {
  act(() => root?.unmount())
  container?.remove()
  root = null
  container = null
  vi.restoreAllMocks()
})

function mount(over: Partial<ConfirmSheetMProps> = {}): {
  onDismiss: ReturnType<typeof vi.fn>
  onConfirm: ReturnType<typeof vi.fn>
} {
  const onDismiss = vi.fn()
  const onConfirm = vi.fn()
  const p: ConfirmSheetMProps = {
    title: '删除这条构建记录？',
    message: 'echo done\n/ws/A1_1\n\n只影响本机；10 秒内可撤销。',
    confirmLabel: '删除',
    tone: 'destructive',
    onDismiss,
    onConfirm,
    ...over,
  }
  container = document.createElement('div')
  document.body.appendChild(container)
  root = createRoot(container)
  act(() => {
    root?.render(<ConfirmSheetM {...p} />)
  })
  return { onDismiss, onConfirm }
}

const q = (sel: string): HTMLElement | null => container!.querySelector(sel)
const click = (el: HTMLElement | null): void => {
  act(() => {
    el!.dispatchEvent(new MouseEvent('click', { bubbles: true }))
  })
}

describe('M12b ConfirmSheetM', () => {
  it('标题 / 正文 / 两颗按键的文字来自 props（顺序：取消在左、确认在右）', () => {
    mount()
    expect(q('#m-confirm-sheet-msg')!.textContent).toContain('echo done')
    const cancel = q('#m-confirm-sheet-cancel')!
    const ok = q('#m-confirm-sheet-ok')!
    expect(cancel.textContent).toBe('取消')
    expect(ok.textContent).toBe('删除')
    // 顺序也是语义：左边那格永远是"不做这件事"。
    expect(cancel.compareDocumentPosition(ok) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy()
  })

  it('🔴 正文保留换行（命令 / cwd / 说明三段；`whitespace-normal` 会把它们挤成一坨）', () => {
    mount()
    const msg = q('#m-confirm-sheet-msg')!
    expect(msg.className).toContain('whitespace-pre-wrap')
    expect(msg.textContent!.split('\n').length).toBeGreaterThan(1)
  })

  it('`tone: destructive` 进 `data-variant`，确认键走 destructive 语气（不是黑底 primary）', () => {
    mount()
    expect(q('#m-confirm-sheet')!.getAttribute('data-variant')).toBe('destructive')
    const cls = q('#m-confirm-sheet-ok')!.className
    expect(cls).toContain('bg-destructive/10')
    expect(cls).toContain('text-destructive')
    expect(cls).not.toContain('bg-primary')
  })

  it('不传 `tone` ⇒ `default`，确认键不是红的（普通确认不该被渲染成危险动作）', () => {
    mount({ tone: undefined })
    expect(q('#m-confirm-sheet')!.getAttribute('data-variant')).toBe('default')
    expect(q('#m-confirm-sheet-ok')!.className).not.toContain('bg-destructive/10')
  })

  it('不传 `cancelLabel` ⇒ 「取消」（与 `ConfirmOptions.cancelLabel` 的默认值同一个词）', () => {
    mount({ cancelLabel: null })
    expect(q('#m-confirm-sheet-cancel')!.textContent).toBe('取消')
  })

  it('`cancelLabel` 传了就用它（取消构建那一路是「继续等」——同一个组件两种叫法）', () => {
    mount({ cancelLabel: '继续等' })
    expect(q('#m-confirm-sheet-cancel')!.textContent).toBe('继续等')
  })

  it('确认 / 取消 / 遮罩三个出口各自只触发一次对应的回调', () => {
    const { onDismiss, onConfirm } = mount()
    click(q('#m-confirm-sheet-ok'))
    expect(onConfirm).toHaveBeenCalledTimes(1)
    expect(onDismiss).not.toHaveBeenCalled()

    click(q('#m-confirm-sheet-cancel'))
    click(q('#m-confirm-sheet-backdrop'))
    expect(onDismiss).toHaveBeenCalledTimes(2)
    expect(onConfirm).toHaveBeenCalledTimes(1)
  })

  it('两颗按键 44px 高且等分（与 `CancelSheet` 同一套尺寸）', () => {
    mount()
    for (const id of ['#m-confirm-sheet-cancel', '#m-confirm-sheet-ok']) {
      const b = q(id)!
      expect(b.className, `${id} 应 44px 高`).toContain('h-11')
      expect(b.className, `${id} 应等分`).toContain('flex-1')
    }
  })
})
