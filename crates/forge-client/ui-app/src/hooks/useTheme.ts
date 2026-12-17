import { useCallback, useEffect, useState } from 'react'

/**
 * 三态主题：浅色 → 深色 → 跟随系统（设计稿 §5 与 13 号计划 D2/D3）。
 *
 * 三条纪律：
 * 1. **读写 localStorage 一律包 try/catch**。本页是"本机工具"，但它跑在浏览器里——
 *    隐私模式/企业策略/存储配额满时 `localStorage` 会**抛异常**（不是返回 null）。
 *    读失败 ⇒ 按「跟随系统」；写失败 ⇒ 本次会话内照常生效，下次打开回到跟随系统。
 *    ⚠️ 这两种降级都**不影响页面可用**，所以不该有任何东西报错——但也**不该假装记住了**。
 * 2. 主题状态只有一处：`<html>` 上的 `.dark` 类（CSS 的 `@custom-variant dark` 认它）
 *    + `<html>` 的 `color-scheme`（原生控件/滚动条）。
 * 3. 切换时同步 `<meta name="theme-color">`。
 *
 * 🔴 `index.html` 的 `<head>` 里有一段**同源的最小副本**（防首帧闪白，见那边的注释）：
 * 它只做"读偏好 + 挂 `.dark` + 设 color-scheme"，不参与循环/写回/主题色。
 * **键名与类名两边必须一致**，改这里要一起去改（反向也一样）。
 */

export type ThemeMode = 'light' | 'dark' | 'system'
export type ResolvedTheme = 'light' | 'dark'

/** 循环顺序（用户拍板：浅 → 深 → 跟随系统）。 */
export const THEME_CYCLE: readonly ThemeMode[] = ['light', 'dark', 'system']

/**
 * localStorage 键。
 * ⚠️ `index.html` 的防闪脚本里**逐字重复**了这个字符串（那段是经典的 `<head>` 内联脚本，
 * 没法 import 模块）——改这里必须一起改，否则「用户选的深色」和「首帧挂的 class」
 * 会各说各话，现象是"每次刷新闪一下白"。
 */
export const THEME_STORAGE_KEY = 'forge.ui.theme'

/**
 * 顶部黑条的颜色（设计稿顶栏 `background:#171717`）。
 * `<meta name="theme-color">` 取它，让浏览器/PWA 的标题栏与页面内的黑条连成一片。
 *
 * ⚠️ **两种主题下这个值相同**——顶栏是固定黑，不跟主题走。所以下面
 * `applyTheme()` 里的"同步"目前是**幂等**的。这不是没实现：一旦设计改成
 * "深色下顶栏变浅"，改 `TOPBAR_COLOR` 一处、那条同步路径就会真的开始变化，
 * 判据（`meta` 的内容 === 当前顶栏色）已经在单测里了。
 */
export const TOPBAR_COLOR = '#171717'

/** 按钮上的文案（顶栏那个三态切换器）。 */
export const THEME_LABEL: Record<ThemeMode, string> = {
  light: '浅色',
  dark: '深色',
  system: '跟随系统',
}

export function isThemeMode(v: unknown): v is ThemeMode {
  return v === 'light' || v === 'dark' || v === 'system'
}

/** 循环里的下一个（浅 → 深 → 跟随系统 → 浅）。 */
export function nextThemeMode(mode: ThemeMode): ThemeMode {
  const i = THEME_CYCLE.indexOf(mode)
  // 理论上 indexOf 永远 >= 0（mode 是联合类型）；真出现 -1 时按"从头开始"处理，
  // 而不是返回 undefined 让按钮静默失灵。
  return THEME_CYCLE[(i + 1) % THEME_CYCLE.length]
}

/** 三态 → 实际生效的两态。 */
export function resolveTheme(mode: ThemeMode, systemDark: boolean): ResolvedTheme {
  if (mode === 'system') return systemDark ? 'dark' : 'light'
  return mode
}

/**
 * 系统当前是不是深色偏好。
 *
 * ⚠️ **必须容错 `matchMedia` 不存在**：jsdom（本工程全部组件/hook 单测都跑在它上面）
 * 没有实现 `window.matchMedia`。不挡的话，任何渲染到本 hook 的测试都会当场抛异常
 * ——而"测试全红"看起来像功能坏了，实际是测试环境缺能力。
 * 取不到就当浅色（跟随系统 ⇒ 浅色），**不改变任何业务语义**。
 */
export function systemPrefersDark(): boolean {
  if (typeof window === 'undefined' || typeof window.matchMedia !== 'function') return false
  try {
    return window.matchMedia('(prefers-color-scheme: dark)').matches
  } catch {
    return false
  }
}

/** 读记忆的主题。存储不可用/值不合法 ⇒ 「跟随系统」（不猜、不报错）。 */
export function readStoredTheme(): ThemeMode {
  try {
    const v = window.localStorage.getItem(THEME_STORAGE_KEY)
    return isThemeMode(v) ? v : 'system'
  } catch {
    return 'system'
  }
}

/** 写回。失败时**吞掉**：本次会话照常生效，只是下次打开回到跟随系统。 */
export function storeTheme(mode: ThemeMode): void {
  try {
    window.localStorage.setItem(THEME_STORAGE_KEY, mode)
  } catch {
    /* 隐私模式/配额满：降级为"不记忆"，页面照常可用 */
  }
}

/**
 * 把解析后的主题**落到 DOM**。三处，缺一不可：
 * - `<html class="dark">`：CSS 的深色 token 全靠它（`@custom-variant dark (&:is(.dark *))`）
 * - `<html style="color-scheme">`：原生控件、系统滚动条、表单默认色
 * - `<meta name="theme-color">`：浏览器/PWA 标题栏
 *
 * 导出成独立函数（而不是塞在 effect 里）是为了让单测能直接验这三处，
 * 不用渲染整个 App 再猜 effect 跑没跑。
 */
export function applyTheme(resolved: ResolvedTheme, doc: Document = document): void {
  const root = doc.documentElement
  root.classList.toggle('dark', resolved === 'dark')
  root.style.colorScheme = resolved

  // meta 理论上由 index.html 提供；万一被删了（或将来抽掉那段 html），**就地补一个**
  // 而不是静默不更新——"theme-color 永远等于顶栏色"是个应该一直成立的不变式。
  let meta = doc.querySelector('meta[name="theme-color"]')
  if (!meta) {
    meta = doc.createElement('meta')
    meta.setAttribute('name', 'theme-color')
    doc.head.appendChild(meta)
  }
  meta.setAttribute('content', TOPBAR_COLOR)
}

export interface ThemeController {
  /** 用户选的三态。 */
  mode: ThemeMode
  /** 实际生效的两态（`mode === 'system'` 时由系统偏好解析）。 */
  resolved: ResolvedTheme
  setMode: (mode: ThemeMode) => void
  /** 按设计稿的顺序切到下一个。 */
  cycle: () => void
}

export function useTheme(): ThemeController {
  const [mode, setModeState] = useState<ThemeMode>(readStoredTheme)
  const [systemDark, setSystemDark] = useState<boolean>(systemPrefersDark)

  // 只在「跟随系统」时才有意义，但监听器常挂也无害（切到浅/深后事件照到，
  // resolved 由 mode 决定，不读 systemDark）——少一个"按模式挂/摘监听器"的分支，
  // 就少一处"切回 system 后不跟着系统变"的缺陷面。
  useEffect(() => {
    if (typeof window === 'undefined' || typeof window.matchMedia !== 'function') return
    const mq = window.matchMedia('(prefers-color-scheme: dark)')
    const onChange = (e: MediaQueryListEvent) => setSystemDark(e.matches)
    // ⚠️ 老 Safari 只有 addListener/removeListener；两者都在就都有，缺了就当"系统偏好
    // 不会中途变化"（开着页面时系统切换主题不跟随——可见的退化，不是错误结果）。
    if (typeof mq.addEventListener !== 'function') return
    mq.addEventListener('change', onChange)
    return () => mq.removeEventListener('change', onChange)
  }, [])

  const resolved = resolveTheme(mode, systemDark)

  useEffect(() => {
    applyTheme(resolved)
  }, [resolved])

  const setMode = useCallback((m: ThemeMode) => {
    setModeState(m)
    storeTheme(m)
  }, [])

  const cycle = useCallback(() => {
    setModeState((prev) => {
      const next = nextThemeMode(prev)
      storeTheme(next)
      return next
    })
  }, [])

  return { mode, resolved, setMode, cycle }
}
