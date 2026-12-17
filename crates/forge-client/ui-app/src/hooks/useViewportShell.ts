import { useEffect, useState } from 'react'
import { DESKTOP_MIN_WIDTH_PX, isDesktopViewport } from '@/lib/viewport'

/**
 * 外壳分流的**唯一**入口（14 号 §三）。
 *
 * 两套外壳（PC ⇄ 移动）按视口二选一，判据只有这一处；组件里**不要**再散写
 * `window.innerWidth` / `matchMedia` ——散写的代价是分叉：同一屏上两处判据一旦不一致，
 * 界面会一半按窄屏排、一半按宽屏排，而两边各自看都正常。
 *
 * ## 🔴 为什么是 `innerWidth + resize`，而不是 `matchMedia`
 * 14 号 §三 点名了这个坑：`hooks/useTheme.ts:73-79` 已经踩过一次——**jsdom 没有实现
 * `window.matchMedia`**，不容错会让所有渲染到它的单测当场抛异常（而"测试全红"看起来
 * 像功能坏了）。这里干脆**不使用 matchMedia**：`resize` 事件 + `window.innerWidth`
 * 在所有目标浏览器（含 iOS Safari、Chrome、Safari）都齐全，且方向变化
 * （`orientationchange`）也会触发 `resize`。
 * ⇒ 环境缺什么能力，就不依赖那个能力，而不是依赖了再补一层 try/catch。
 *
 * ## 判不出宽度时的回落：**PC 外壳**
 * "量不到"与"量到 0"在本页都不该发生（真机任何浏览器都有正的 `innerWidth`），
 * 所以这个分支只会落在测试环境与异常路径上。回落到 PC 的理由是**不把功能丢掉**：
 * PC 是既有行为（M0 之前所有人都走它），而移动外壳在本阶段还是一副骨架；
 * 反过来回落的话，一个量不准的宽度会把用户关进一副空壳里。
 *
 * ## 它还有第二个产物：`<body data-shell="desktop|mobile">`
 * 见下面 `useShellAttribute`——那是 visual-qa 约定的 768 断点验收锚点（纯属性断言）。
 */

export interface ViewportShell {
  /** true ⇒ 用 PC 外壳；false ⇒ 用移动外壳（判据是 `lib/viewport.ts` 的纯函数）。 */
  isDesktop: boolean
  /** 当前视口宽度（px）——给需要按宽度算尺寸的调用方（例如侧栏 `clampSidebarWidth`）。 */
  width: number
}

/** 当前渲染的是哪套外壳（进 `<body data-shell>`）。 */
export type ShellName = 'desktop' | 'mobile'

/**
 * `<body>` 上那个属性名。visual-qa 的移动端稳定 id 约定给的第一条就是它。
 *
 * ⚠️ 写的时候走 `setAttribute(SHELL_ATTR, …)` 而不是 `dataset.shell`（两者等价）：
 * 前者让这个常量**真的被生产代码用到**，于是"属性名"在整个仓库只有一处；
 * 后者会被压缩成 `dataset.shell`，**产物里搜不到 `data-shell` 这个字面量**
 * ——而"产物里有没有它"正是发版前最容易做的那条冒烟检查（搜不到会让人以为没打进去）。
 */
export const SHELL_ATTR = 'data-shell'

/** 判据 ⇒ 属性值。**纯函数**，好让测试直接钉住两个方向，不用挂载整个 App。 */
export function shellName(isDesktop: boolean): ShellName {
  return isDesktop ? 'desktop' : 'mobile'
}

/**
 * 把"现在渲染的是哪套外壳"同步到 `<body data-shell="desktop|mobile">`。
 *
 * 🔴 **为什么值得占一个真实属性**（visual-qa 的约定，team-lead 2026-09-13 要求 M0 就落实）：
 * 768 断点的验收因此变成两条**纯属性断言**（767 ⇒ `mobile`、768 ⇒ `desktop`），
 * 不必去猜布局细节——而"布局看起来像移动版"这种判据在两端样式接近时会两边都通过。
 * 它还顺带让"当前是哪套外壳"在**任何**一次 playwright 探针/截图里都可读，
 * 不必先知道某个具体组件的 id。
 *
 * ⚠️ 写在 effect 里（而不是渲染期直接改 DOM）：渲染期写 DOM 会在并发渲染下重复执行，
 * 而这里的目标是"DOM 与已提交的那一帧一致"。
 * ⚠️ 卸载时**只清掉自己写的那个值**——将来若有第二处也写这个属性，
 * 无条件 `delete` 会踩掉它的值，而那种踩踏在界面上完全看不出来。
 */
function useShellAttribute(isDesktop: boolean): void {
  useEffect(() => {
    if (typeof document === 'undefined' || !document.body) return
    const name = shellName(isDesktop)
    document.body.setAttribute(SHELL_ATTR, name)
    return () => {
      if (document.body?.getAttribute(SHELL_ATTR) === name) document.body.removeAttribute(SHELL_ATTR)
    }
  }, [isDesktop])
}

/**
 * 读当前视口宽度。**非有限 / 非正 ⇒ 返回 {@link DESKTOP_MIN_WIDTH_PX}**（见上面"回落"）。
 *
 * 导出成独立函数是为了让单测能直接验这条回退，不用挂载整个 hook。
 */
export function readViewportWidth(): number {
  if (typeof window === 'undefined') return DESKTOP_MIN_WIDTH_PX
  const w = window.innerWidth
  return Number.isFinite(w) && w > 0 ? w : DESKTOP_MIN_WIDTH_PX
}

/**
 * 当前该用哪套外壳。**在应用根部调用一次**（`App.tsx`），结论往下传。
 *
 * ⚠️ 它**只是判据**，不管"切换外壳时要保留什么"（选中项、URL、滚动位置）——
 * 那些是外壳各自的事；同一深链在两端都能直接打开，靠的是路由与 URL，不是这个 hook。
 */
export function useViewportShell(): ViewportShell {
  const [width, setWidth] = useState(readViewportWidth)

  useEffect(() => {
    if (typeof window === 'undefined') return
    const onChange = (): void => setWidth(readViewportWidth())
    // 挂载后再对齐一次：首帧到 effect 之间可能已经量过一次（也可能是测试改了 `innerWidth`
    // 但没派发 resize），对齐一次让"初值"与"监听期间的值"来自同一条读法。
    onChange()
    window.addEventListener('resize', onChange)
    // 方向变化在目标浏览器上也会触发 resize，这里再挂一条是为了覆盖"只在个别实现里触发
    // orientationchange"的情况——两条都只是调同一个读法，重复触发无害（`setWidth` 传同值
    // 时 React 会跳过重渲染）。
    window.addEventListener('orientationchange', onChange)
    return () => {
      window.removeEventListener('resize', onChange)
      window.removeEventListener('orientationchange', onChange)
    }
  }, [])

  const isDesktop = isDesktopViewport(width)
  useShellAttribute(isDesktop)

  return { isDesktop, width }
}
