import { act, type ReactNode } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { CancelSheet } from '@/mobile/CancelSheet'
import type { CancelSheetProps } from '@/mobile/contracts'

/**
 * M7 · 取消确认 sheet（14 号 §五 5.7）。
 *
 * 这一屏最重要的是**文案与语气**：它是不可逆操作前唯一一次告知。
 * 所以判据落在"那句话在不在、按钮叫什么、确认键是什么语气"上，而不是"组件渲染出来了"。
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

function props(over: Partial<CancelSheetProps> = {}): CancelSheetProps {
  return {
    open: true,
    command: ['sh', '-c', 'sleep 90'],
    busy: false,
    onDismiss: vi.fn(),
    onConfirm: vi.fn(),
    ...over,
  }
}

const el = <T extends HTMLElement = HTMLElement>(id: string) => document.querySelector(id) as T | null

describe('M7 CancelSheet', () => {
  it('open=false 时什么都不渲染', () => {
    render(<CancelSheet {...props({ open: false })} />)
    expect(el('#m-cancel-sheet')).toBeNull()
    expect(document.body.textContent).not.toContain('取消这次构建？')
  })

  it('标题 / 原样命令 / 不可撤销说明 / 两颗按钮文案 逐字一致', () => {
    render(<CancelSheet {...props()} />)
    expect(document.body.textContent).toContain('取消这次构建？')
    // 命令是原样 argv 拼接，进 mono 行（用户要能一眼确认取消的是哪一条）。
    expect(el('#m-cancel-sheet-cmd')!.textContent).toBe('sh -c sleep 90')
    expect(el('#m-cancel-sheet-cmd')!.className).toContain('font-mono')
    // 🔴 「不可撤销」是这一屏存在的理由，不能省。
    expect(document.body.textContent).toContain('请求发给 manager，不可撤销')
    expect(el('#m-cancel-sheet-keep')!.textContent).toBe('继续等')
    expect(el('#m-cancel-sheet-confirm')!.textContent).toBe('取消构建')
  })

  it('🔴 左边那颗**不能**叫「取消」（这一屏上"取消"有两个意思）', () => {
    render(<CancelSheet {...props()} />)
    expect(el('#m-cancel-sheet-keep')!.textContent).not.toBe('取消')
  })

  it('没有命令时**不渲染那一行**，而不是渲染一个空框', () => {
    render(<CancelSheet {...props({ command: null })} />)
    expect(el('#m-cancel-sheet-cmd')).toBeNull()
    // 对照：说明与按钮仍在——否则"整块没渲染"也会让上面那条通过。
    expect(document.body.textContent).toContain('不可撤销')
    expect(el('#m-cancel-sheet-confirm')).toBeTruthy()
  })

  it('命令是空数组时同样不显示（空数组与 null 一个待遇）', () => {
    render(<CancelSheet {...props({ command: [] })} />)
    expect(el('#m-cancel-sheet-cmd')).toBeNull()
  })

  it('确认键是 destructive 语气（10% 底 + 红字）', () => {
    render(<CancelSheet {...props()} />)
    const cls = el('#m-cancel-sheet-confirm')!.className
    expect(cls).toContain('bg-destructive/10')
    expect(cls).toContain('text-destructive')
  })

  it('busy：确认键「取消中…」+ 禁用 + data-state=busy；两颗都不可点', () => {
    const p = props({ busy: true })
    render(<CancelSheet {...p} />)
    const confirm = el<HTMLButtonElement>('#m-cancel-sheet-confirm')!
    const keep = el<HTMLButtonElement>('#m-cancel-sheet-keep')!
    expect(confirm.textContent).toBe('取消中…')
    expect(confirm.disabled).toBe(true)
    expect(confirm.getAttribute('data-state')).toBe('busy')
    expect(el('#m-cancel-sheet')!.getAttribute('data-state')).toBe('busy')
    expect(keep.disabled).toBe(true)
    act(() => confirm.click())
    act(() => keep.click())
    expect(p.onConfirm).not.toHaveBeenCalled()
    expect(p.onDismiss).not.toHaveBeenCalled()
  })

  it('🔴 两个入口都真接到回调：继续等 / 取消构建 / 点遮罩', () => {
    const p = props()
    render(<CancelSheet {...p} />)
    act(() => el<HTMLButtonElement>('#m-cancel-sheet-keep')!.click())
    expect(p.onDismiss).toHaveBeenCalledTimes(1)
    expect(p.onConfirm).not.toHaveBeenCalled()
    act(() => el<HTMLButtonElement>('#m-cancel-sheet-confirm')!.click())
    expect(p.onConfirm).toHaveBeenCalledTimes(1)
    // 遮罩 = 继续等（同一件事的两个入口，不能一个能关一个不能）。
    act(() => el('#m-cancel-sheet-backdrop')!.click())
    expect(p.onDismiss).toHaveBeenCalledTimes(2)
  })

  it('非 busy 时 data-state 是 open（busy 与"开着但没在飞"是两种状态）', () => {
    render(<CancelSheet {...props()} />)
    expect(el('#m-cancel-sheet')!.getAttribute('data-state')).toBe('open')
  })
})
