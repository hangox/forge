import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { TopBar } from './TopBar'
import { THEME_STORAGE_KEY, TOPBAR_COLOR } from '@/hooks/useTheme'

/**
 * 顶部黑条。
 *
 * 两条判据值得单说：
 * - **主机名拿不到时不许显示任何名字**：`/api/health` 的 `hostname` 是后加的字段，
 *   老 daemon 不返回。兜底成常量的话，它会在**别人的机器上**显示成这里写死的那个名字，
 *   而那种错不会报任何东西。所以下面有一条**负向**断言（不许出现某个具体名字）
 *   和一条正对照（正常拿到时要显示出来）。
 * - **主题按钮真接线**：点一下不只是"文案变了"，`<html>` 上的 `.dark` 也要跟着变
 *   （切了但样式没切 = 看起来按了没反应）。
 */

;(globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT: boolean }).IS_REACT_ACT_ENVIRONMENT = true

let container: HTMLDivElement | null = null
let root: Root | null = null

afterEach(() => {
  act(() => root?.unmount())
  container?.remove()
  root = null
  container = null
  document.documentElement.classList.remove('dark')
  document.documentElement.style.colorScheme = ''
  window.localStorage.clear()
  vi.unstubAllGlobals()
})

function renderTopBar(props: Partial<Parameters<typeof TopBar>[0]> = {}): void {
  const onToggleHelp = props.onToggleHelp ?? vi.fn()
  // 与 `onToggleHelp` 同一个形态：`Partial<>` 摊开之后每个回调都成了 `(() => void) | undefined`，
  // 先落一个具体值再 spread（§67：同一件事在这一处怎么做，别处照做）。
  const onOpenDiag = props.onOpenDiag ?? vi.fn()
  container = document.createElement('div')
  document.body.appendChild(container)
  root = createRoot(container)
  act(() => {
    root?.render(
      <TopBar
        hostname={null}
        running={0}
        queued={0}
        countsReady
        helpOpen={false}
        onToggleHelp={onToggleHelp}
        onOpenDiag={onOpenDiag}
        {...props}
      />,
    )
  })
}

const text = (sel: string): string => document.querySelector(sel)?.textContent ?? ''
const click = (sel: string): void => {
  const el = document.querySelector(sel)
  if (!el) throw new Error(`找不到 ${sel}`)
  act(() => {
    el.dispatchEvent(new MouseEvent('click', { bubbles: true }))
  })
}

describe('底色：与 PWA 标题栏同一个常量', () => {
  it('🔴 黑条的底色就是 TOPBAR_COLOR（不是另外写的一个颜色）', () => {
    renderTopBar()
    const bar = document.querySelector('#topbar') as HTMLElement
    // 期望值**从常量推**，不在测试里再抄一遍十六进制
    // （抄一遍就等于又多了个副本，改常量时这条会假红/假绿）。
    const probe = document.createElement('div')
    probe.style.backgroundColor = TOPBAR_COLOR
    expect(bar.style.backgroundColor).toBe(probe.style.backgroundColor)
    // 正对照：证明上面那两行不是"两个空串相等"——探针自己必须解析出一个真颜色。
    expect(probe.style.backgroundColor).toBe('rgb(23, 23, 23)')
  })
})

describe('主机名：有就显示，没有就只留「本机」', () => {
  it('拿到 hostname ⇒ 「本机 <名字> · daemon 运行中」', () => {
    renderTopBar({ hostname: 'dev-workstation-02' })
    const bar = text('#topbar')
    expect(bar).toContain('本机 dev-workstation-02')
    expect(bar).toContain('daemon 运行中')
  })

  it('🔴 拿不到 hostname ⇒ 只显示「本机」，**不出现任何具体机器名**', () => {
    renderTopBar({ hostname: null })
    expect(text('#topbar')).toContain('本机 · daemon 运行中')
    // 负向断言：这些是"顺手兜底"最可能被写进去的值，一个都不许出现
    const bar = text('#topbar')
    for (const bogus of ['dev-workstation-02', 'localhost', '127.0.0.1', 'unknown', '未知']) {
      expect(bar, `不该出现兜底主机名 ${bogus}`).not.toContain(bogus)
    }
  })
})

describe('右侧计数', () => {
  it('显示「N 个构建进行中 · M 个排队」', () => {
    renderTopBar({ running: 2, queued: 5 })
    expect(text('#topbar-counts')).toBe('2 个构建进行中 · 5 个排队')
  })

  it('0 也照常显示（整块消失会让人不确定是没构建还是这一格坏了）', () => {
    renderTopBar({ running: 0, queued: 0 })
    expect(text('#topbar-counts')).toBe('0 个构建进行中 · 0 个排队')
  })
})

describe('主题三态按钮：真接线（文案 + `<html>` 类一起变）', () => {
  it('按钮上写的是**当前**模式，点一下切到下一档并真的改了 html 的类', () => {
    renderTopBar()
    // 没存过 ⇒ 跟随系统
    expect(text('#theme-toggle')).toContain('跟随系统')
    expect(document.documentElement.classList.contains('dark')).toBe(false)

    click('#theme-toggle') // system → light
    expect(text('#theme-toggle')).toContain('浅色')
    expect(window.localStorage.getItem(THEME_STORAGE_KEY)).toBe('light')

    click('#theme-toggle') // light → dark
    expect(text('#theme-toggle')).toContain('深色')
    expect(document.documentElement.classList.contains('dark'), '切到深色后 <html> 必须真的带上 .dark').toBe(true)
    expect(window.localStorage.getItem(THEME_STORAGE_KEY)).toBe('dark')
  })

  it('title 说清点一下会变成什么（三态下按钮文字只是"当前值"，光看它不知道下一档）', () => {
    renderTopBar()
    const btn = document.querySelector('#theme-toggle') as HTMLButtonElement
    expect(btn.title).toContain('主题：跟随系统')
    expect(btn.title).toContain('点击切到')
    expect(btn.title).toContain('浅色') // 点击后的目标
    expect(btn.getAttribute('aria-label')).toContain('跟随系统')
  })
})

describe('使用说明按钮', () => {
  it('点击调用 onToggleHelp；aria-pressed 反映开关状态', () => {
    const onToggleHelp = vi.fn()
    renderTopBar({ onToggleHelp })
    expect(document.querySelector('#help-toggle')?.getAttribute('aria-pressed')).toBe('false')
    click('#help-toggle')
    expect(onToggleHelp).toHaveBeenCalledTimes(1)
  })

  it('helpOpen=true 时 aria-pressed=true（不是只看背景色）', () => {
    renderTopBar({ helpOpen: true })
    expect(document.querySelector('#help-toggle')?.getAttribute('aria-pressed')).toBe('true')
  })

  it('🔴 「排障」按钮在顶栏，点一下进抽屉（设计稿 §11.1 的入口之一）', () => {
    // 这一条防的是"按钮画了但没接线"——那在界面上跟"功能还没做"完全同形，
    // 而它不会有任何东西报错（没断言的话连渲染出来都算过）。
    const onOpenDiag = vi.fn()
    renderTopBar({ onOpenDiag })
    const btn = document.querySelector('#diag-toggle')
    expect(btn, '顶栏要有排障入口').not.toBeNull()
    expect(btn?.textContent, '文案是设计稿里那两个字').toContain('排障')
    click('#diag-toggle')
    expect(onOpenDiag).toHaveBeenCalledTimes(1)
  })
})

describe('计数的可信度：未就绪时整句隐藏', () => {
  /**
   * 🔴 「列表还没就绪」和「列表确实是空的」是两件事——前者显示 0 是一句**我们并不知道真假**的
   * 断言（daemon 拉不到时它会一直挂着）。team-lead 2026-09-12 裁定：未就绪 ⇒ 整句隐藏。
   * ⚠️ 与"就绪时 0 也照常显示"**不冲突**，两条一起才有意义（下面第二条就是那条）。
   */
  it('🔴 未就绪 ⇒ 整句隐藏', () => {
    renderTopBar({ countsReady: false })
    expect(document.querySelector('#topbar-counts'), '未就绪时不许显示计数').toBeNull()
    expect(document.body.textContent, '连"个构建进行中"这几个字都不该出现').not.toContain('个构建进行中')
  })

  it('对照：就绪时 0 照常显示（0 是真值，不是未知）', () => {
    renderTopBar({ countsReady: true, running: 0, queued: 0 })
    expect(text('#topbar-counts')).toBe('0 个构建进行中 · 0 个排队')
  })
})
