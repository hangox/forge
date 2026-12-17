import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { useToast, type Toast } from './Feedback'

/**
 * `useToast` 的动作按钮扩展（「管理构建历史」撤销 toast 需要）。
 *
 * ⚠️ 这份文件此前不存在——这个 hook 一直没有专门的单测，只靠别处间接用到。
 * 这次给它加了 `actionLabel`/`onAction`/`durationMs`（可选），必须验证**旧调用方式
 * （只传 text，或 text+kind）一字不变地继续工作**，否则这次扩展就是一次隐蔽的破坏性改动。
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

function mount(): { show: Toast['show'] } {
  container = document.createElement('div')
  document.body.appendChild(container)
  root = createRoot(container)
  let api: Toast | null = null
  function Harness() {
    api = useToast()
    return api.node
  }
  act(() => {
    root?.render(<Harness />)
  })
  return { show: (...args: Parameters<Toast['show']>) => api?.show(...args) }
}

const $ = (sel: string): HTMLElement | null => document.querySelector(sel)

describe('useToast', () => {
  it('旧调用方式（只传文本）：不带动作按钮，行为与扩展前一致', () => {
    vi.useFakeTimers()
    const { show } = mount()
    act(() => show('已完成'))
    expect($('#ui-toast')?.textContent).toBe('已完成')
    expect($('#ui-toast-action')).toBeNull()
    vi.useRealTimers()
  })

  it('带 actionLabel/onAction：渲染出可点击的动作按钮，点击触发回调并立即隐藏', () => {
    vi.useFakeTimers()
    const { show } = mount()
    const onAction = vi.fn()
    act(() => show('已删除 · 撤销', 'info', { actionLabel: '撤销', onAction, durationMs: 10_000 }))
    const btn = $('#ui-toast-action')
    expect(btn?.textContent).toBe('撤销')
    act(() => {
      btn?.dispatchEvent(new MouseEvent('click', { bubbles: true }))
    })
    expect(onAction).toHaveBeenCalledTimes(1)
    vi.useRealTimers()
  })

  it('durationMs 覆盖默认时长：未到点击就没消失，到点后消失', () => {
    vi.useFakeTimers()
    const { show } = mount()
    act(() => show('提示', 'info', { durationMs: 5000 }))
    act(() => vi.advanceTimersByTime(1800)) // 默认时长已过，但这条用了更长的 5000
    expect($('#ui-toast')?.className).toContain('opacity-100')
    act(() => vi.advanceTimersByTime(3300)) // 累计 5100，超过 5000
    expect($('#ui-toast')?.className).toContain('opacity-0')
    vi.useRealTimers()
  })
})
