import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { readViewportWidth, useViewportShell, type ViewportShell } from './useViewportShell'
import { DESKTOP_MIN_WIDTH_PX } from '@/lib/viewport'

/**
 * 外壳分流的判据接线（14 号 §三、§五 5.0）。
 *
 * 🔴 这个文件里最值钱的一条是**"环境没有 matchMedia 也必须照常工作"**——
 * 14 号 §三 点名了 `hooks/useTheme.ts:73-79` 踩过的那次坑：jsdom 没有实现
 * `window.matchMedia`，一旦判据依赖它，所有渲染到外壳的单测会当场抛异常，
 * 而那个现象**看起来像功能坏了**（测试全红），不是像环境缺能力。
 * 这里不是"试着调用再容错"，而是**几条一起钉住**：
 * ① 环境里确实没有 `matchMedia` 时判据照常工作；
 * ② 就算有人给 `matchMedia` 塞一个**会抛异常**的实现，本 hook 也完全不受影响
 *    （它一次都没碰过那个 API）——这条是回归钉：谁把它改成用 `matchMedia`，这里会红。
 *
 * ⚠️ 与 `lib/viewport.test.ts` 的分工：那里验**纯判据**（768 边界、NaN 方向），
 * 这里验**接线**（读的是哪个量、跟随 resize、卸载后不再监听）。
 * 判据对而读错了量（例如去读 `screen.width`）在那边的所有用例里都看不出来。
 */

;(globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT: boolean }).IS_REACT_ACT_ENVIRONMENT = true

let container: HTMLDivElement | null = null
let root: Root | null = null

/** 把视口宽度钉成指定值并派发一次 resize（jsdom 的 `innerWidth` 是只读 getter）。 */
function setWidth(w: number, event = 'resize'): void {
  Object.defineProperty(window, 'innerWidth', { configurable: true, writable: true, value: w })
  act(() => {
    window.dispatchEvent(new Event(event))
  })
}

/** 渲染一个只调这个 hook 的探针组件，返回可读的最新结论。 */
function renderShell(): { readonly current: ViewportShell | null } {
  const out: { current: ViewportShell | null } = { current: null }
  function Probe(): null {
    out.current = useViewportShell()
    return null
  }
  container = document.createElement('div')
  document.body.appendChild(container)
  root = createRoot(container)
  act(() => {
    root?.render(<Probe />)
  })
  return out
}

beforeEach(() => {
  // 本文件会改动 `window.innerWidth`，每个用例都从一个明确值出发（顺序无关）。
  Object.defineProperty(window, 'innerWidth', { configurable: true, writable: true, value: 1024 })
})

afterEach(() => {
  act(() => {
    root?.unmount()
  })
  root = null
  container?.remove()
  container = null
  Object.defineProperty(window, 'innerWidth', { configurable: true, writable: true, value: 1024 })
  vi.restoreAllMocks()
})

describe('useViewportShell', () => {
  it('宽 1024（jsdom 默认）⇒ PC 外壳；宽 390（设计稿预览视口）⇒ 移动外壳', () => {
    const shell = renderShell()
    expect(shell.current?.isDesktop).toBe(true)
    expect(shell.current?.width).toBe(1024)

    setWidth(390)
    expect(shell.current?.isDesktop).toBe(false)
    expect(shell.current?.width).toBe(390)
  })

  it('跟随 resize 变化，且方向可以来回切（不是"只认首帧"）', () => {
    setWidth(1440)
    const shell = renderShell()
    expect(shell.current?.isDesktop).toBe(true)

    setWidth(DESKTOP_MIN_WIDTH_PX - 1)
    expect(shell.current?.isDesktop).toBe(false)
    // ⚠️ 768 本身算 PC（设计稿：「≥768px 自动跳到 PC 版式」）——用 `>` 的实现会在这里红。
    setWidth(DESKTOP_MIN_WIDTH_PX)
    expect(shell.current?.isDesktop).toBe(true)
    setWidth(1200)
    expect(shell.current?.isDesktop).toBe(true)
  })

  it('方向变化（orientationchange）也跟随 —— 手机横屏 >768 会跳 PC 版式（14 号 §七 Q6）', () => {
    setWidth(390)
    const shell = renderShell()
    expect(shell.current?.isDesktop).toBe(false)
    setWidth(844, 'orientationchange')
    expect(shell.current?.isDesktop).toBe(true)
  })

  it('🔴 环境里没有 matchMedia 时照常工作（jsdom 的事实）', () => {
    // 先证明这条用例的前提**真的成立**：jsdom 此刻就是没有 `matchMedia`。
    // 少了这一句，将来 jsdom 补上它之后，这条用例会变成一条什么都没验的绿灯。
    expect(typeof window.matchMedia).toBe('undefined')
    setWidth(390)
    const shell = renderShell()
    expect(shell.current?.isDesktop).toBe(false)
    setWidth(1024)
    expect(shell.current?.isDesktop).toBe(true)
  })

  it('🔴 就算 matchMedia 会抛异常也不受影响（本 hook 一次都没碰它）', () => {
    // 这条是回归钉：谁把判据改成用 `matchMedia`，这里会红。
    const boom = vi.fn(() => {
      throw new Error('matchMedia 不可用')
    })
    Object.defineProperty(window, 'matchMedia', { configurable: true, writable: true, value: boom })
    try {
      setWidth(390)
      const shell = renderShell()
      expect(shell.current?.isDesktop).toBe(false)
      expect(boom).not.toHaveBeenCalled()
    } finally {
      // 把 API 还回"不存在"，免得污染同文件后面的用例。
      Reflect.deleteProperty(window, 'matchMedia')
    }
  })

  it('卸载后不再监听 resize（否则关掉外壳后还有一份状态在更新）', () => {
    const add = vi.spyOn(window, 'addEventListener')
    const remove = vi.spyOn(window, 'removeEventListener')
    renderShell()
    expect(add.mock.calls.filter((c) => c[0] === 'resize')).toHaveLength(1)
    act(() => {
      root?.unmount()
    })
    expect(remove.mock.calls.filter((c) => c[0] === 'resize')).toHaveLength(1)
  })
})

describe('readViewportWidth 的回退', () => {
  it('非有限 / 非正 ⇒ 回落成 PC 的阈值（"判不出"不把用户关进空壳）', () => {
    Object.defineProperty(window, 'innerWidth', { configurable: true, writable: true, value: Number.NaN })
    expect(readViewportWidth()).toBe(DESKTOP_MIN_WIDTH_PX)
    Object.defineProperty(window, 'innerWidth', { configurable: true, writable: true, value: 0 })
    expect(readViewportWidth()).toBe(DESKTOP_MIN_WIDTH_PX)
    // 正对照：正常值原样读出（不然上面两条"回退"可能只是读了个常量）。
    Object.defineProperty(window, 'innerWidth', { configurable: true, writable: true, value: 390 })
    expect(readViewportWidth()).toBe(390)
  })
})

/**
 * `<body data-shell="desktop|mobile">`（visual-qa 的稳定 id 约定，team-lead 2026-09-13 要求
 * M0 落实）。
 *
 * 🔴 为什么值得单独钉：**768 断点的验收从此是两条纯属性断言**，不必去猜布局细节
 * ——而"布局看起来像移动版"这种判据在两套外壳样式接近时**两边都会通过**。
 * 这两条同时也是本文件其它用例的天然正对照：判据对了但属性没同步，别处的断言仍会绿。
 */
describe('body[data-shell]（断点验收的锚点）', () => {
  it('🔴 767 ⇒ mobile、768 ⇒ desktop（约定的两条验收断言，逐字）', () => {
    setWidth(767)
    renderShell()
    expect(document.body.dataset.shell).toBe('mobile')
    setWidth(768)
    expect(document.body.dataset.shell).toBe('desktop')
  })

  it('跟随视口来回切，不是"只认首帧"', () => {
    setWidth(1440)
    renderShell()
    expect(document.body.dataset.shell).toBe('desktop')
    setWidth(390)
    expect(document.body.dataset.shell).toBe('mobile')
    setWidth(1024)
    expect(document.body.dataset.shell).toBe('desktop')
  })

  it('卸载后清掉自己写的那个值（不留一个说谎的属性）', () => {
    setWidth(390)
    renderShell()
    expect(document.body.dataset.shell).toBe('mobile')
    act(() => {
      root?.unmount()
    })
    expect(document.body.dataset.shell).toBeUndefined()
  })
})
