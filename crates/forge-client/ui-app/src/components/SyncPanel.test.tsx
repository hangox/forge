import { act, type ReactNode } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, describe, expect, it } from 'vitest'
import { SyncPanel } from '@/components/SyncPanel'

/**
 * 同步进度面板（旧页面 `renderSyncPanel` / `#sync-panel-host`）。
 *
 * 对应 main 上那条 Rust 契约测试 `sync_progress_ui_contract_keeps_panel_and_single_timeline_row`
 * 里**与面板有关的那几条**（面板存在、位置、三态文案、elapsed 走字）。那条测试的被测对象是
 * 单文件 `index.html`，工程化后已删除；这里用**真渲染**接管，判据落在行为上而不是源码子串上
 * ——旧那几条是 `html.contains("…")`，模块化之后那层对应关系不存在了。
 *
 * 时间线那半边（占位 / 就地更新 / 终态删行）在 `lib/network.test.ts`。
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

/** 重新渲染（同一个 root）——用于验「now 前进 ⇒ elapsed 继续走字」。 */
function rerender(node: ReactNode) {
  act(() => {
    root!.render(node)
  })
}

function bar(): HTMLElement {
  return container!.querySelector('.sync-panel-bar') as HTMLElement
}

afterEach(() => {
  act(() => root?.unmount())
  container?.remove()
  root = null
  container = null
})

describe('SyncPanel', () => {
  it('🔴 M21：窄列（右侧检查器）里不会折行——竖排版式的三条结构性判据', () => {
    // 真机缺陷：这张卡被搬进 300px 宽的检查器后，标题被压成「同步 / 传输 / 中」三行。
    // 根因是两条**布局**（jsdom 量不到宽度，所以这里钉它们的结构性代理判据）：
    // ① 宿主自己还带着旧位置（页面顶部）的内边距 `px-4`，与检查器的内边距叠加把卡片挤窄；
    // ② 卡片是「标题 + `ml-auto` 详情」的**横排**，两段放不下就折。
    render(<SyncPanel progress={{ phase: 'transferring', bytesSent: 512, bytesTotal: 1024 }} now={1000} />)
    const h = document.querySelector('#sync-panel-host') as HTMLElement
    expect(h, '宿主必须在').toBeTruthy()
    expect(h.className, '宿主不该有自己的内边距（宽度由检查器统一给）').not.toMatch(/\bp[xy]?-/)
    const title = document.querySelector('.sync-panel-title') as HTMLElement
    expect(title.className, '标题要禁止折行').toContain('whitespace-nowrap')
    const detail = document.querySelector('.sync-panel-detail') as HTMLElement
    expect(detail, '详情行必须存在（transferring 有百分比）').toBeTruthy()
    expect(detail.closest('.sync-panel-head'), '详情行不在标题那一行里（横排是折行的根因）').toBeNull()
  })

  it('没有进度时不渲染面板，但**宿主仍在**（`#sync-panel-host` 是稳定钩子）', () => {
    render(<SyncPanel progress={null} now={0} />)
    expect(container!.querySelector('#sync-panel-host')).toBeTruthy()
    expect(container!.querySelector('.sync-panel')).toBeNull()
  })

  it('preparing：文案明确，且不编造百分比（总量还不知道）', () => {
    render(<SyncPanel progress={{ phase: 'preparing', recvAtMs: 0, seenAt: 0 }} now={0} />)
    const panel = container!.querySelector('.sync-panel')!
    expect(panel.textContent).toContain('正在准备同步')
    expect(panel.textContent).toContain('正在扫描/打包')
    expect(panel.textContent).not.toContain('%')
    expect(bar().style.width).toBe('35%')
  })

  it('transferring：给百分比、已发/总量与进度条宽度', () => {
    render(<SyncPanel progress={{ phase: 'transferring', bytesSent: 512, bytesTotal: 1024, recvAtMs: 0, seenAt: 0 }} now={0} />)
    const panel = container!.querySelector('.sync-panel')!
    expect(panel.textContent).toContain('同步传输中')
    expect(panel.textContent).toContain('50% · 512B / 1.0KB')
    expect(panel.textContent).toContain('已发送（不代表 runner 已应用）')
    expect(bar().style.width).toBe('50%')
  })

  it('applying：文案是「等待 runner 落盘」，进度条满格（传输已完成）', () => {
    render(<SyncPanel progress={{ phase: 'applying', bytesSent: 100, bytesTotal: 100, recvAtMs: 0, seenAt: 0 }} now={0} />)
    const panel = container!.querySelector('.sync-panel')!
    expect(panel.textContent).toContain('等待 runner 落盘')
    expect(panel.textContent).toContain('传输已完成')
    expect(bar().style.width).toBe('100%')
  })

  it('🔴 elapsed 在两条事件之间**继续走字**（now 前进 ⇒ 已用变大）', () => {
    const progress = { phase: 'transferring', elapsedMs: 1000, seenAt: 5000 }
    render(<SyncPanel progress={progress} now={5000} />)
    expect(container!.textContent).toContain('已用 1.0s')
    rerender(<SyncPanel progress={progress} now={8000} />)
    expect(container!.textContent).toContain('已用 4.0s')
  })

  it('🔴 elapsed 的基准是 seenAt（本地看到时刻），**不是**信封的 recvAtMs', () => {
    // 真机验证抓到的那次：SSE 回放 10 分钟前的历史事件时，若拿 recvAtMs 当基准，
    // elapsedMs 会再叠一遍整段构建时长 ⇒「已用」翻倍。这里把它钉住。
    render(<SyncPanel progress={{ phase: 'transferring', elapsedMs: 29000, seenAt: 100000, recvAtMs: 1 }} now={100000} />)
    expect(container!.textContent).toContain('已用 29.0s')
    expect(container!.textContent).not.toContain('已用 1')
  })

  it('速度与 ETA：有才显示', () => {
    render(
      <SyncPanel
        progress={{ phase: 'transferring', bytesSent: 1, bytesTotal: 10, throughputBytesPerSecond: 2097152, etaMs: 65000, recvAtMs: 0, seenAt: 0 }}
        now={0}
      />,
    )
    expect(container!.textContent).toContain('2.00 MiB/s')
    expect(container!.textContent).toContain('ETA 1 分 5 秒')
  })

  it('phase 类名进 DOM（`.sync-panel-<phase>`，旧页面的样式/探针钩子）', () => {
    render(<SyncPanel progress={{ phase: 'applying', recvAtMs: 0, seenAt: 0 }} now={0} />)
    expect(container!.querySelector('.sync-panel.sync-panel-applying')).toBeTruthy()
  })
})
