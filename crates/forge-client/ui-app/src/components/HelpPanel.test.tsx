import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { HelpPanel } from './HelpPanel'

/**
 * 「使用说明」面板。
 *
 * 🔴 这组断言的重点不是"有五条文字"，是**它说给谁听**。计划里写的是
 * 「内容面向使用者：去掉实现细节」，而"面向使用者"这件事**没有编译器、没有测试能自动判**
 * ——写的人自己觉得已经面向使用者了，读的人（和下一个改的人）不会知道。
 * 所以这里把它变成两条可执行的判据：
 * ① 用户真正会撞上的每一个现象，都能在面板里找到（**逐条点名**，不是数个数）；
 * ② 不许出现实现词汇（SSE / file_sink / /api/ / ndjson …）——出现即红。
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

function renderHelp(open: boolean, onClose = vi.fn()): void {
  container = document.createElement('div')
  document.body.appendChild(container)
  root = createRoot(container)
  act(() => {
    root?.render(<HelpPanel open={open} onClose={onClose} />)
  })
}

const panelText = (): string => document.querySelector('#help-panel')?.textContent ?? ''

describe('开关', () => {
  it('open=false ⇒ 完全不渲染（不是"渲染了但藏起来"）', () => {
    renderHelp(false)
    expect(document.querySelector('#help-panel')).toBeNull()
  })

  it('open=true ⇒ 渲染出来', () => {
    renderHelp(true)
    expect(document.querySelector('#help-panel')).toBeTruthy()
  })

  it('✕ 调用 onClose', () => {
    const onClose = vi.fn()
    renderHelp(true, onClose)
    act(() => {
      ;(document.querySelector('#help-close') as HTMLElement).dispatchEvent(new MouseEvent('click', { bubbles: true }))
    })
    expect(onClose).toHaveBeenCalledTimes(1)
  })
})

describe('内容：用户会撞上的五件事，逐条点名', () => {
  it('① Esc 的优先级：先关对话框，再退日志全屏', () => {
    renderHelp(true)
    const t = panelText()
    expect(t).toContain('Esc')
    expect(t).toContain('对话框')
    expect(t).toContain('全屏')
  })

  it('② 日志往上翻会自动暂停跟随、翻回底部自动恢复', () => {
    renderHelp(true)
    const t = panelText()
    expect(t).toContain('暂停跟随')
    expect(t).toContain('恢复')
  })

  it('③ 取消要等 manager 确认，徽标才变「已取消」', () => {
    renderHelp(true)
    const t = panelText()
    expect(t).toContain('取消')
    expect(t).toContain('manager 确认')
    expect(t).toContain('已取消')
  })

  it('④ 清理只删 build.log 正文，记录仍在左栏', () => {
    renderHelp(true)
    const t = panelText()
    expect(t).toContain('清理')
    expect(t).toContain('build.log')
    expect(t).toContain('左栏')
  })

  it('⑤ 超过 10 分钟没有新事件 = 疑似中断，可以用 forge attach 接上', () => {
    renderHelp(true)
    const t = panelText()
    expect(t).toContain('10 分钟')
    expect(t).toContain('疑似中断')
    expect(t).toContain('forge attach')
  })
})

describe('🔴 面向使用者：不许出现实现词汇', () => {
  it('面板正文里没有任何后端/协议名词', () => {
    renderHelp(true)
    const t = panelText()
    // 这些词对"使用者"没有任何可操作性。写进去的代价不是难看，是让人以为
    // 自己得懂这些才能用（而这页的读者是"想跑个构建"的人）。
    for (const jargon of ['SSE', 'file_sink', 'ndjson', '/api/', 'meta.json', 'EventSource', 'localStorage', 'fetch']) {
      expect(t, `使用说明里不该出现实现词汇 ${jargon}`).not.toContain(jargon)
    }
  })

  it('「10 分钟」说的是用户能感知的时长，不是毫秒常量', () => {
    renderHelp(true)
    expect(panelText()).not.toContain('600000')
  })
})
