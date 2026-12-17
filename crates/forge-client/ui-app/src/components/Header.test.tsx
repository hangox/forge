import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { Header } from './Header'

/**
 * 页头。
 *
 * 本阶段（阶段 1）这里有两个**故意禁用**的控件：「发起构建」「完成通知」，
 * 真实接线在阶段 3。判据是「看得见、点不动、说得出原因」三条都要成立——
 * 少了第三条（title），用户只会觉得按钮坏了。
 */

;(globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT: boolean }).IS_REACT_ACT_ENVIRONMENT = true

let container: HTMLDivElement | null = null
let root: Root | null = null

afterEach(() => {
  act(() => root?.unmount())
  container?.remove()
  root = null
  container = null
})

function renderHeader(props: Partial<Parameters<typeof Header>[0]> = {}): void {
  // 同一个用例里可能渲染两次（对照两次取值）——先卸掉上一次，否则查询命中的是
  // 留在文档里的**前一个**实例，断言看起来"没变"而实际是根本没看新的那个。
  act(() => root?.unmount())
  container?.remove()
  container = document.createElement('div')
  document.body.appendChild(container)
  root = createRoot(container)
  act(() => {
    root?.render(
      <Header
        version="v-test"
        lastEventAt={0}
        now={0}
        onHome={vi.fn()}
        onOverview={vi.fn()}
        overviewActive={false}
        onNewBuild={vi.fn()}
        notifyEnabled={false}
        onToggleNotify={vi.fn()}
        {...props}
      />,
    )
  })
}

describe('本阶段故意禁用的两个控件', () => {
  it('「发起构建」阶段 3 起可点，点击调用 onNewBuild', () => {
    const onNewBuild = vi.fn()
    renderHeader({ onNewBuild })
    const btn = document.querySelector('#new-build-btn') as HTMLButtonElement
    expect(btn, '按钮必须真的渲染出来').toBeTruthy()
    expect(btn.disabled).toBe(false)
    expect(btn.textContent).toContain('发起构建')
    act(() => {
      btn.dispatchEvent(new MouseEvent('click', { bubbles: true }))
    })
    expect(onNewBuild).toHaveBeenCalledTimes(1)
  })

  it('「完成通知」阶段 3 起可切：checked 跟着 notifyEnabled 走，切换调用 onToggleNotify', () => {
    const onToggleNotify = vi.fn()
    renderHeader({ notifyEnabled: false, onToggleNotify })
    const sw = document.querySelector('#notify-switch') as HTMLButtonElement
    expect(sw).toBeTruthy()
    expect(sw.disabled).toBe(false)
    expect(sw.getAttribute('aria-checked'), '关闭态用 aria-checked 表达（不嗅背景色）').toBe('false')
    const label = sw.closest('label')
    expect(label?.textContent).toContain('完成通知')
    expect(label?.getAttribute('title'), 'title 要说清首次打开会请求权限').toContain('权限')
    act(() => {
      sw.dispatchEvent(new MouseEvent('click', { bubbles: true }))
    })
    expect(onToggleNotify).toHaveBeenCalledTimes(1)

    // 打开态：正对照，证明上一个断言不是"恒 false"
    renderHeader({ notifyEnabled: true })
    expect((document.querySelector('#notify-switch') as HTMLElement).getAttribute('aria-checked')).toBe('true')
  })
})

describe('总览入口与连接状态徽标', () => {
  it('点「总览」调用 onOverview', () => {
    const onOverview = vi.fn()
    renderHeader({ onOverview })
    act(() => {
      ;(document.querySelector('#go-overview') as HTMLElement).dispatchEvent(new MouseEvent('click', { bubbles: true }))
    })
    expect(onOverview).toHaveBeenCalledTimes(1)
  })

  it('overviewActive 只影响外观，不影响可点性', () => {
    renderHeader({ overviewActive: true })
    const btn = document.querySelector('#go-overview') as HTMLButtonElement
    expect(btn.disabled).toBe(false)
    expect(btn.textContent).toContain('总览')
  })

  it('🔴 连接状态徽标沿用 lastEventAt 口径（>0 说多久之前，=0 说没有）', () => {
    renderHeader({ lastEventAt: 0, now: 1000 })
    expect(document.querySelector('#conn-state')?.textContent).toContain('最后一条事件 —')
    renderHeader({ lastEventAt: 1000, now: 1000 + 65_000 })
    expect(document.querySelector('#conn-state')?.textContent).toContain('1 分钟前')
  })

  /**
   * B3（visual-qa）：设计稿的状态徽标**同一枚**在断开时改说「离线」。
   *
   * ⚠️ 断言的是"同一枚徽标换内容"（`#conn-state` 仍在、文案变、`data-offline` 变），
   * **不是**"多了一个离线元素"——后者会让"到底连不连得上"要在两个元素之间比对。
   */
  it('🔴 断开时状态徽标说「离线」并带 warn 标记（数据不清空由外壳保证）', () => {
    renderHeader({ lastEventAt: 0, offline: true })
    const badge = document.querySelector('#conn-state') as HTMLElement
    // 设计稿原文：`离线 · 数据截至 hh:mm:ss`（不是光一个「离线」——带上停更时刻，
    // 用户才知道屏幕上这些数字是"截至什么时候"的）。
    expect(badge.textContent).toContain('离线 · 数据截至')
    expect(badge.getAttribute('data-offline')).toBe('true')
    expect(badge.className, '离线要走 warn 三件套（与"疑似中断"同一套语义）').toContain('bg-warn-bg')
  })

  it('🔴 断开时「发起构建」禁用（写操作），连上时可点', () => {
    renderHeader({ writesDisabled: true })
    expect((document.querySelector('#new-build-btn') as HTMLButtonElement).disabled).toBe(true)
    renderHeader({ writesDisabled: false })
    expect((document.querySelector('#new-build-btn') as HTMLButtonElement).disabled).toBe(false)
  })

  it('CLI 版本徽标仍在（值来自 /api/health，拿不到时是占位而不是空）', () => {
    renderHeader({ version: null })
    expect(document.querySelector('#cli-version')?.textContent).toBe('CLI —')
    renderHeader({ version: 'v0.14.1' })
    expect(document.querySelector('#cli-version')?.textContent).toBe('CLI v0.14.1')
  })
})
