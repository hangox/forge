import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { ActionSheetM } from './ActionSheetM'
import type { ActionSheetItem, ActionSheetMProps } from './contracts'

/**
 * M12a · 通用底部菜单（五处入口共用，见组件文件头）。
 *
 * 判据一样走**稳定属性**：`[data-m-sheet-item]`（值 = `key`）、`data-state`、
 * `data-variant`；不嗅 class（例外只有一处 `min-h-11`，那是 §5.7 的触控高度契约，
 * jsdom 不做布局 ⇒ 量不出真实高度，只能查这个类）。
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

function item(over: Partial<ActionSheetItem> & { key: string }): ActionSheetItem {
  return { label: over.key, onSelect: vi.fn(), ...over }
}

function mount(over: Partial<ActionSheetMProps> = {}): { onDismiss: ReturnType<typeof vi.fn> } {
  const onDismiss = vi.fn()
  const p: ActionSheetMProps = { title: '更多操作', items: [item({ key: 'copy' })], onDismiss, ...over }
  container = document.createElement('div')
  document.body.appendChild(container)
  root = createRoot(container)
  act(() => {
    root?.render(<ActionSheetM {...p} />)
  })
  return { onDismiss }
}

const q = (sel: string): HTMLElement | null => container!.querySelector(sel)
const qa = (sel: string): HTMLElement[] => Array.from(container!.querySelectorAll(sel))
const sheetItem = (key: string): HTMLElement => q(`[data-m-sheet-item="${key}"]`) as HTMLElement
const click = (el: HTMLElement): void => {
  act(() => {
    el.dispatchEvent(new MouseEvent('click', { bubbles: true }))
  })
}

describe('M12a ActionSheetM · 结构与内容', () => {
  it('标题 / 说明 / 取消行都在，且取消行是**独立的**一颗（不属于动作清单）', () => {
    mount({ title: '回收站', note: '2 条 · 共 1.1 MB', items: [item({ key: 'a' }), item({ key: 'b' })] })
    expect(q('#m-action-sheet-title')!.textContent).toBe('回收站')
    expect(q('#m-action-sheet-note')!.textContent).toBe('2 条 · 共 1.1 MB')
    expect(q('#m-action-sheet-cancel')!.textContent).toBe('取消')
    expect(qa('[data-m-sheet-item]').map((e) => e.getAttribute('data-m-sheet-item'))).toEqual(['a', 'b'])
  })

  it('`title` / `note` 为 null ⇒ 那一行**不渲染**（不是留一个空行）', () => {
    mount({ title: null, note: null })
    expect(q('#m-action-sheet-title')).toBeNull()
    expect(q('#m-action-sheet-note')).toBeNull()
  })

  it('🔴 每一行 44px 高（`min-h-11`，§5.7 那条触控下限）', () => {
    mount({ items: [item({ key: 'a' }), item({ key: 'b' })] })
    for (const el of qa('[data-m-sheet-item]')) {
      expect(el.className, `${el.getAttribute('data-m-sheet-item')} 应 ≥44px`).toContain('min-h-11')
    }
    // 取消行同样是 44px——它是这一屏最常点的一格，比动作行更需要够得着。
    expect(q('#m-action-sheet-cancel')!.className).toContain('min-h-11')
  })
})

describe('M12a ActionSheetM · 交互', () => {
  it('点一行 ⇒ 只调它自己的 onSelect（渲染了但没接线长得一样）', () => {
    const a = item({ key: 'a' })
    const b = item({ key: 'b' })
    mount({ items: [a, b] })
    click(sheetItem('a'))
    expect(a.onSelect).toHaveBeenCalledTimes(1)
    expect(b.onSelect).not.toHaveBeenCalled()
  })

  it('遮罩与取消行都通向 onDismiss（一次关闭的两个出口必须同一个答案）', () => {
    const { onDismiss } = mount()
    click(q('#m-action-sheet-cancel')!)
    click(q('#m-action-sheet-backdrop')!)
    expect(onDismiss).toHaveBeenCalledTimes(2)
  })

  it('危险动作进 `data-variant="destructive"`，普通行是 `normal`', () => {
    mount({ items: [item({ key: 'copy' }), item({ key: 'delete', destructive: true })] })
    expect(sheetItem('copy').getAttribute('data-variant')).toBe('normal')
    expect(sheetItem('delete').getAttribute('data-variant')).toBe('destructive')
  })

  it('🔴 禁用行：`disabled` + 原因**渲染在行内**（不只进 title——触屏没有 hover）', () => {
    const it = item({ key: 'delete', disabled: true, disabledReason: '还在进行中，先取消再删' })
    mount({ items: [it] })
    const b = sheetItem('delete') as HTMLButtonElement
    expect(b.disabled).toBe(true)
    expect(b.title).toBe('还在进行中，先取消再删')
    expect(b.textContent).toContain('还在进行中，先取消再删')
    click(b)
    expect(it.onSelect, '禁用行不该被点到').not.toHaveBeenCalled()
  })

  it('没有 `disabledReason` 的禁用行只禁用、不编一句原因', () => {
    mount({ items: [item({ key: 'x', disabled: true })] })
    const b = sheetItem('x')
    expect((b as HTMLButtonElement).disabled).toBe(true)
    expect(b.getAttribute('title')).toBeNull()
  })

  it('🔴 有行在飞时：容器 `data-state=busy`，遮罩**不再**可关闭（请求已经发出去了）', () => {
    const { onDismiss } = mount({ items: [item({ key: 'a' }), item({ key: 'b', busy: true })] })
    expect(q('#m-action-sheet')!.getAttribute('data-state')).toBe('busy')
    expect(sheetItem('b').getAttribute('data-state')).toBe('busy')
    expect((sheetItem('b') as HTMLButtonElement).disabled).toBe(true)
    click(q('#m-action-sheet-backdrop')!)
    expect(onDismiss, '有请求在飞时点遮罩不该把它藏起来（会被读成"没反应"）').not.toHaveBeenCalled()
    // 但取消行仍然能关（用户明确表达"我不看了"）——两种意图不该被同一个开关一刀切。
    click(q('#m-action-sheet-cancel')!)
    expect(onDismiss).toHaveBeenCalledTimes(1)
  })

  it('`hint` 渲染在行尾（回收站/已隐藏那两屏"点一行就恢复"的说明）', () => {
    mount({ items: [item({ key: 'job_x', hint: '1.1 MB · 恢复' })] })
    expect(sheetItem('job_x').textContent).toContain('1.1 MB · 恢复')
  })

  it('空 items 也渲染标题与取消行（不是整屏消失）', () => {
    // 「已隐藏的项目与目录」在一条都没隐藏时就是这个形态：标题 + 一句空态说明 + 取消。
    mount({ title: '已隐藏的项目与目录', note: '没有隐藏任何东西', items: [] })
    expect(q('#m-action-sheet-title')).toBeTruthy()
    expect(q('#m-action-sheet-cancel')).toBeTruthy()
    expect(qa('[data-m-sheet-item]')).toEqual([])
  })
})
