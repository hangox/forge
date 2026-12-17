import { act, type ReactNode } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { ActionBarM } from '@/mobile/ActionBarM'
import type { ActionBarMProps } from '@/mobile/contracts'

/**
 * M7 · 底部操作栏（14 号 §五 5.7）。
 *
 * 判据都是**行为**：按钮在不在、禁用不放行、点下去有没有真的接到回调。
 * ⚠️ 只断言"按钮存在"会放过最常见的那个坏法——**按钮画出来了但 `onClick` 没接上**
 * （§㊸：有没有一个更笨的实现也能通过这条？"渲染了但没接线"就是）。
 */

;(globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT: boolean }).IS_REACT_ACT_ENVIRONMENT = true

let container: HTMLDivElement | null = null
let root: Root | null = null

function render(node: ReactNode) {
  container = document.createElement('div')
  document.body.appendChild(container)
  root = createRoot(container)
  act(() => {
    root!.render(node)
  })
}

afterEach(() => {
  if (root) act(() => root!.unmount())
  container?.remove()
  container = null
  root = null
})

/** 默认全开；每条用例只覆盖自己关心的字段。 */
function props(over: Partial<ActionBarMProps> = {}): ActionBarMProps {
  return {
    canCancel: true,
    cancelBusy: false,
    rerunBusy: false,
    writesDisabled: false,
    writeBlockReason: null,
    onCancel: vi.fn(),
    onRerun: vi.fn(),
    onTermHere: vi.fn(),
    onOpenMenu: vi.fn(),
    ...over,
  }
}

const el = <T extends HTMLElement = HTMLElement>(id: string) => document.querySelector(id) as T | null

describe('M7 ActionBarM', () => {
  it('进行中：三颗按钮齐全，文案与 §5.7 逐字一致', () => {
    render(<ActionBarM {...props()} />)
    expect(el('#m-action-cancel')!.textContent).toBe('取消')
    expect(el('#m-action-rerun')!.textContent).toBe('重跑')
    expect(el('#m-action-term')!.textContent).toBe('在终端重跑')
  })

  it('🔴 非进行中：取消那一格**不存在**（不是变灰）', () => {
    render(<ActionBarM {...props({ canCancel: false })} />)
    expect(el('#m-action-cancel'), 'canCancel=false 时取消不该出现').toBeNull()
    // 对照：另外两颗仍在——否则"整条栏没渲染"也会让上面那条通过。
    expect(el('#m-action-rerun')).toBeTruthy()
    expect(el('#m-action-term')).toBeTruthy()
  })

  it('底部定位与安全区：absolute 贴底 + calc(10px + env(safe-area-inset-bottom))', () => {
    render(<ActionBarM {...props()} />)
    const bar = el('#m-actionbar')!
    // 🔴 判据是 absolute 而不是 fixed：fixed 会脱离 max-w-[480px] 的外壳跑到整页底部。
    expect(bar.className).toContain('absolute')
    expect(bar.className).not.toContain('fixed')
    expect(bar.className).toContain('bottom-0')
    expect(bar.style.paddingBottom).toBe('calc(10px + env(safe-area-inset-bottom))')
  })

  it('三颗按钮 44px 高且等分（h-11 + flex-1）', () => {
    render(<ActionBarM {...props()} />)
    for (const id of ['#m-action-cancel', '#m-action-rerun', '#m-action-term']) {
      const b = el(id)!
      expect(b.className, `${id} 应 44px 高`).toContain('h-11')
      expect(b.className, `${id} 应等分`).toContain('flex-1')
    }
  })

  it('取消是 destructive 语气（10% 底 + 红字），不是黑底 primary', () => {
    render(<ActionBarM {...props()} />)
    const cls = el('#m-action-cancel')!.className
    // 断言**那套语气的类串**而不是"不是黑的"：后者在把 primary 换成红色的主题里会假绿。
    expect(cls).toContain('bg-destructive/10')
    expect(cls).toContain('text-destructive')
    expect(cls).not.toContain('bg-primary')
  })

  it('取消在飞：「取消中…」+ opacity .5 + 禁用（防重复请求）', () => {
    render(<ActionBarM {...props({ cancelBusy: true })} />)
    const b = el<HTMLButtonElement>('#m-action-cancel')!
    expect(b.textContent).toBe('取消中…')
    expect(b.className).toContain('opacity-50')
    expect(b.disabled).toBe(true)
    expect(b.getAttribute('data-state')).toBe('busy')
    expect(b.getAttribute('aria-busy')).toBe('true')
  })

  it('重跑在飞：「发起中…」+ 禁用', () => {
    render(<ActionBarM {...props({ rerunBusy: true })} />)
    const b = el<HTMLButtonElement>('#m-action-rerun')!
    expect(b.textContent).toBe('发起中…')
    expect(b.disabled).toBe(true)
    expect(b.getAttribute('data-state')).toBe('busy')
  })

  it('🔴 写操作整体禁用：三颗全禁用 + title 写明原因 + 容器 data-state=disabled', () => {
    render(<ActionBarM {...props({ writesDisabled: true, writeBlockReason: '与本机 forge 断开' })} />)
    expect(el('#m-actionbar')!.getAttribute('data-state')).toBe('disabled')
    for (const id of ['#m-action-cancel', '#m-action-rerun', '#m-action-term']) {
      const b = el<HTMLButtonElement>(id)!
      expect(b.disabled, `${id} 应被禁用`).toBe(true)
      // 原因必须说得出：底部栏是移动端唯一写入口，只变灰不说原因 = 用户不知道去修什么。
      expect(b.title, `${id} 应带原因`).toBe('与本机 forge 断开')
    }
  })

  it('不禁用时**不该**挂 title（别把没人看的解释挂在能点的按钮上）', () => {
    render(<ActionBarM {...props({ writeBlockReason: '断开了' })} />)
    expect(el('#m-action-rerun')!.getAttribute('title')).toBeNull()
  })

  it('🔴 三颗按钮各自真的接到回调（渲染了但没接线也长得一样）', () => {
    const p = props()
    render(<ActionBarM {...p} />)
    act(() => el<HTMLButtonElement>('#m-action-cancel')!.click())
    act(() => el<HTMLButtonElement>('#m-action-rerun')!.click())
    act(() => el<HTMLButtonElement>('#m-action-term')!.click())
    expect(p.onCancel).toHaveBeenCalledTimes(1)
    expect(p.onRerun).toHaveBeenCalledTimes(1)
    expect(p.onTermHere).toHaveBeenCalledTimes(1)
  })

  it('禁用时点击不触发任何回调', () => {
    const p = props({ writesDisabled: true, writeBlockReason: '断开' })
    render(<ActionBarM {...p} />)
    act(() => el<HTMLButtonElement>('#m-action-term')!.click())
    expect(p.onTermHere).not.toHaveBeenCalled()
  })
})

describe('M7 ActionBarM · 第 4 颗「⋯」（2026-09-15）', () => {
  it('存在，点了报 onOpenMenu', () => {
    const p = props()
    render(<ActionBarM {...p} />)
    const more = el<HTMLButtonElement>('#m-action-more')!
    expect(more).toBeTruthy()
    // 没有可见文字 ⇒ 无障碍名只能靠这两个属性，缺一个都会让"这颗是什么"在树里空着。
    expect(more.getAttribute('aria-label')).toBe('更多操作')
    expect(more.getAttribute('title')).toBe('更多操作')
    act(() => more.click())
    expect(p.onOpenMenu).toHaveBeenCalledTimes(1)
  })

  it('🔴 它是**固定宽度**的图标键，不参与那三颗的等分', () => {
    // 任务书点名的那条风险：加上第 4 颗之后，原来的三等分不能被挤坏。
    // 判据（jsdom 量不出真实宽度，钉的是策略）：三颗 `flex-1` + 第 4 颗**没有** `flex-1`
    // 且带固定宽度；四颗都是 `h-11`（44px 触控高度，一个都不许被挤矮）。
    render(<ActionBarM {...props()} />)
    for (const id of ['#m-action-cancel', '#m-action-rerun', '#m-action-term']) {
      const b = el(id)!
      expect(b.className, `${id} 仍应等分`).toContain('flex-1')
      expect(b.className, `${id} 仍应 44px 高`).toContain('h-11')
    }
    const more = el('#m-action-more')!
    expect(more.className, '⋯ 不参与等分').not.toContain('flex-1')
    expect(more.className).toContain('w-11')
    expect(more.className).toContain('h-11')
  })

  it('🔴 断连时 ⋯ 依然可点（复制两个动作离线照样该能用）——该禁用的是菜单里那一行', () => {
    const p = props({ writesDisabled: true, writeBlockReason: '与本机 forge 断开' })
    render(<ActionBarM {...p} />)
    const more = el<HTMLButtonElement>('#m-action-more')!
    expect(more.disabled, '⋯ 不随写操作禁用').toBe(false)
    expect(more.getAttribute('title'), '它不该挂写操作的原因（那句解释在这里不成立）').toBe('更多操作')
    act(() => more.click())
    expect(p.onOpenMenu).toHaveBeenCalledTimes(1)
  })
})
