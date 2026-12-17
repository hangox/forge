import { act, type ReactNode } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { GuideCardM } from '@/mobile/GuideCardM'

/**
 * B3 · 「没有进行中的构建」引导卡（14 号 §5.2）。
 *
 * 判据挑的是"这张卡唯一能错的地方"：**文案是不是设计稿逐字**（它是给用户的操作指引，
 * 说错了用户就照着错做）与**点了有没有真的接到复制**（§㊸：一个"渲染了但没接线"的实现
 * 同样能满足"元素存在"那半）。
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

const card = (): HTMLElement => {
  const el = document.getElementById('m-guide')
  if (!el) throw new Error('找不到 #m-guide')
  return el
}

describe('GuideCardM', () => {
  it('文案是设计稿逐字（标题 / 说明 / 行内 `--open`）', () => {
    render(<GuideCardM command="forge run ./gradlew :app:assembleDebug --open" onCopy={() => {}} />)
    const text = card().textContent || ''
    expect(text).toContain('没有进行中的构建')
    expect(text).toContain('在手机终端进入项目目录后运行下面的命令，这个页面会在几秒内出现进度')
    expect(text).toContain('会直接把浏览器拉到那条构建')
    // 行内 code 的那半：`--open` 要**在 <code> 里**（设计稿是行内代码样式，不是普通文字）
    const code = card().querySelector('code')
    expect(code?.textContent).toBe('--open')
  })

  it('命令块展示整条命令（含 `$ ` 前缀），并整块可点', () => {
    const cmd = 'forge run ./gradlew :app:assembleDebug --open'
    render(<GuideCardM command={cmd} onCopy={() => {}} />)
    const btn = document.getElementById('m-guide-copy') as HTMLElement
    expect(btn.textContent).toContain(cmd)
    expect(btn.textContent).toContain('$')
    expect(btn.tagName, '整块是按钮（手机上点 14px 的图标太难命中）').toBe('BUTTON')
  })

  it('🔴 点了真的会调到 onCopy（渲染了但没接线 = 最常见的坏法）', () => {
    const onCopy = vi.fn()
    render(<GuideCardM command="forge run x --open" onCopy={onCopy} />)
    act(() => {
      ;(document.getElementById('m-guide-copy') as HTMLElement).dispatchEvent(new MouseEvent('click', { bubbles: true }))
    })
    expect(onCopy).toHaveBeenCalledTimes(1)
  })
})
