/**
 * W 工作目录详情页的单测。全部假数据，不需要 daemon（14 号 §4.4）。
 *
 * harness 与项目其它组件测试同款（**没有 `@testing-library/react`**）：`react-dom/client` + `act`
 * + `IS_REACT_ACT_ENVIRONMENT`。
 */
import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'

import { WsPageM } from './WsPage'
import type { WsJobRow, WsPageMProps } from './contracts'

;(globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT: boolean }).IS_REACT_ACT_ENVIRONMENT = true

let container: HTMLDivElement
let root: Root

beforeEach(() => {
  container = document.createElement('div')
  document.body.appendChild(container)
  root = createRoot(container)
})
afterEach(() => {
  act(() => root.unmount())
  container.remove()
})

function row(over: Partial<WsJobRow> = {}): WsJobRow {
  return { id: 'job_1', cmdShort: 'forge run ./gradlew :app:assembleDebug', stateLabel: '成功', time: '09-13 19:29', dur: '2 分 42 秒', dotClass: 'status bg-ok', dotStatus: 'succeeded', ...over }
}

function props(over: Partial<WsPageMProps> = {}): WsPageMProps {
  return {
    folder: 'acme_android',
    cwd: '/Users/dev/acme-appProjects/acme_android',
    rate: '92%',
    avg: '2 分 42 秒',
    dotClass: 'status bg-ok',
    dotStatus: 'succeeded',
    jobs: [row()],
    onRerun: () => {},
    onNewBuild: () => {},
    onPickJob: () => {},
    onOpenMenu: () => {},
    ...over,
  }
}

function mount(p: WsPageMProps) {
  act(() => {
    root.render(<WsPageM {...p} />)
  })
}

const q = (sel: string) => container.querySelector(sel)
const qa = (sel: string) => Array.from(container.querySelectorAll(sel))

describe('WsPageM · 顶部卡片', () => {
  it('渲染目录名、成功率·平均耗时、记录条数', () => {
    mount(props({ jobs: [row({ id: 'a' }), row({ id: 'b' }), row({ id: 'c' })] }))
    expect(q('#m-ws-folder')!.textContent).toBe('acme_android')
    expect(q('#m-ws-folder')!.getAttribute('title')).toBe('acme_android')
    expect(q('#m-ws-rate')!.textContent).toBe('92% · 2 分 42 秒')
    expect(q('#m-ws-count')!.textContent).toBe('3 条')
    expect(qa('[data-m-ws-job]')).toHaveLength(3)
  })

  it('🔴 cwd 必须同时有 direction:rtl 与 <bdi>——否则路径尾部被截掉且看不出来', () => {
    // 设计稿原文：`direction:rtl;text-align:left` 且内容包在 `<bdi>` 里（`rtl` 把省略号挪到左端）。
    // 少任何一条，读到的就是"最后一段没了"的路径，而它看起来只是个普通的省略号。
    mount(props())
    const cwd = q('#m-ws-cwd') as HTMLElement
    expect(cwd.style.direction).toBe('rtl')
    expect(cwd.style.textAlign).toBe('left')
    expect(cwd.querySelector('bdi')).not.toBeNull()
    expect(cwd.textContent).toBe('/Users/dev/acme-appProjects/acme_android')
  })

  it('cwd 为空串时不崩（设计稿 CWD[folder] || 「空串」）', () => {
    mount(props({ cwd: '' }))
    expect(q('#m-ws-cwd')).not.toBeNull()
  })

  it('两个按钮各 40px，文案逐字，点击各自回调', () => {
    const calls: string[] = []
    mount(props({ onRerun: () => calls.push('rerun'), onNewBuild: () => calls.push('new') }))
    const rerun = q('#m-ws-rerun') as HTMLButtonElement
    const nb = q('#m-ws-newbuild') as HTMLButtonElement
    expect(rerun.textContent).toBe('↻ 重跑上次')
    expect(nb.textContent).toBe('▶ 新构建')
    expect((rerun as HTMLElement).style.height).toBe('40px')
    expect((nb as HTMLElement).style.height).toBe('40px')
    act(() => rerun.click())
    act(() => nb.click())
    expect(calls).toEqual(['rerun', 'new'])
  })

  it('无记录（计数 0、无行）时不崩', () => {
    mount(props({ jobs: [], dotClass: 'status bg-muted-foreground', dotStatus: 'unknown' }))
    expect(q('#m-ws-count')!.textContent).toBe('0 条')
    expect(qa('[data-m-ws-job]')).toHaveLength(0)
  })
})

describe('WsPageM · 记录行', () => {
  it('每行有状态点、命令摘要、状态·时间、耗时与 chevron', () => {
    mount(props({ jobs: [row()] }))
    const el = q('[data-m-ws-job]') as HTMLElement
    // 🔴 状态点是 **class 形态**（`statusVisual().dotClass`），**不是**"颜色 + 动画名"两个字段。
    // 全线 8 处用法都是 `className={vis.dotClass}`（`index.css` 的 `.status` 注释、
    // `DetailHeader.tsx:86` 都明写"不要再手拼 `status` 前缀、不要手加 animation"）。
    // 反证：一个自己拼 `status` + 内联 `animation` 的实现会在这里红（`style` 不为 null）。
    const dot = el.querySelector('[data-m-dot]') as HTMLElement
    expect(dot).not.toBeNull()
    expect(dot.className).toBe('status bg-ok')
    expect(dot.getAttribute('data-status')).toBe('succeeded')
    expect(dot.getAttribute('style')).toBeNull()
    expect(el.textContent).toContain('forge run ./gradlew :app:assembleDebug')
    expect(el.textContent).toContain('成功 · 09-13 19:29')
    expect(el.textContent).toContain('2 分 42 秒')
    expect(el.querySelector('svg')).not.toBeNull()
  })

  it('点某行回调 onPickJob，带**这一行**的 id', () => {
    const picked: string[] = []
    mount(props({ jobs: [row({ id: 'job_a' }), row({ id: 'job_b' })], onPickJob: (id) => picked.push(id) }))
    const rows = qa('[data-m-ws-job]') as HTMLButtonElement[]
    act(() => rows[1]!.click())
    // 正对照：传的是第二行的 id（写成"永远传第一行"会被这条打死）
    expect(picked).toEqual(['job_b'])
  })

  it('耗时用 tabular-nums（等宽数字，长短耗时不会让右侧抖动）', () => {
    mount(props({ jobs: [row()] }))
    const el = q('[data-m-ws-job]') as HTMLElement
    const durs = Array.from(el.querySelectorAll('span')).filter((s) => (s as HTMLElement).style.fontVariantNumeric === 'tabular-nums')
    expect(durs).toHaveLength(1)
    expect(durs[0]!.textContent).toBe('2 分 42 秒')
  })

  it('最后一行不画分隔线，其余画（设计稿每条都有 border-bottom，末条下方是圆角）', () => {
    mount(props({ jobs: [row({ id: 'a' }), row({ id: 'b' })] }))
    const rows = qa('[data-m-ws-job]') as HTMLElement[]
    expect(rows[0]!.style.borderBottom).toContain('1px solid')
    expect(rows[1]!.style.borderBottom).toBe('0px')
  })
})

describe('W · 页头「⋯」（2026-09-15）', () => {
  it('点 #m-ws-menu ⇒ onOpenMenu（菜单内容由外壳按 cwd 拼：隐藏此目录 / 复制路径）', () => {
    const onOpenMenu = vi.fn()
    mount(props({ onOpenMenu }))
    const btn = q('#m-ws-menu') as HTMLButtonElement
    expect(btn, '页头必须有这颗 ⋯').toBeTruthy()
    expect(btn.getAttribute('aria-label')).toBe('管理此目录')
    act(() => {
      btn.dispatchEvent(new MouseEvent('click', { bubbles: true }))
    })
    expect(onOpenMenu).toHaveBeenCalledTimes(1)
  })

  it('🔴 它不挤压同行那两格：目录名可省略、计数不收缩、⋯ 固定宽', () => {
    // 这三格是三种不同的宽度策略，混用会让长目录名把计数或 ⋯ 挤变形
    //（而"字被压扁了"在 jsdom 里量不出来，只能钉住策略本身）。
    mount(props())
    const folder = q('#m-ws-folder') as HTMLElement
    const rate = q('#m-ws-rate') as HTMLElement
    const menu = q('#m-ws-menu') as HTMLElement
    expect(folder.style.minWidth, '目录名可收缩').toBe('0px')
    expect(rate.style.flexShrink, '成功率不收缩').toBe('0')
    expect(menu.style.flexShrink, '⋯ 不收缩').toBe('0')
    expect(menu.style.width).toBe('28px')
  })
})
