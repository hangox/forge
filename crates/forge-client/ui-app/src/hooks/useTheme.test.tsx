// 用 vite 的 `?raw` 而不是 `node:fs` 读这两个文件：`tsconfig.app.json` 的 `types` 只给了
// `vite/client`（**故意不给 node**——给了之后 `process.env` 之类的 Node 全局在 app 代码里
// 会类型通过、一到浏览器就炸）。`?raw` 的类型也由 `vite/client` 提供，且走 vite 自己的解析，
// 所以不需要碰 tsconfig。
import htmlRaw from '../../index.html?raw'
import manifestRaw from '../../public/manifest.json?raw'
import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, describe, expect, it, vi } from 'vitest'
import {
  applyTheme,
  isThemeMode,
  nextThemeMode,
  readStoredTheme,
  resolveTheme,
  storeTheme,
  systemPrefersDark,
  THEME_CYCLE,
  THEME_LABEL,
  THEME_STORAGE_KEY,
  TOPBAR_COLOR,
  useTheme,
  type ThemeController,
} from './useTheme'

/**
 * 三态主题。
 *
 * 🔴 先说清测试环境的一件事：**jsdom 没有实现 `window.matchMedia`**（本文件实测
 * `typeof window.matchMedia === 'undefined'`）。所以「系统偏好」这条路径在单测里
 * **必须自己 stub**，而"不 stub 也不许炸"本身是一条判据（见 `systemPrefersDark` 那组）
 * ——不挡的话，任何渲染到本 hook 的测试都会当场抛异常，而"测试全红"看起来像功能坏了。
 *
 * 另一条贯穿全文件的判据：**存储不可用不是错误路径，是降级路径**。隐私模式下
 * `localStorage.getItem` 是**抛异常**（不是返回 null），降级后页面照常可用、
 * 只是不记忆。所以"不抛"和"降级到跟随系统"要分别验。
 */

;(globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT: boolean }).IS_REACT_ACT_ENVIRONMENT = true

let container: HTMLDivElement | null = null
let root: Root | null = null
let last: ThemeController | null = null

function Harness() {
  last = useTheme()
  return null
}

function mount(): void {
  container = document.createElement('div')
  document.body.appendChild(container)
  act(() => {
    root = createRoot(container as HTMLDivElement)
    root.render(<Harness />)
  })
}

afterEach(() => {
  act(() => root?.unmount())
  container?.remove()
  root = null
  container = null
  last = null
  // 主题落在 <html> 上，会跨用例残留——不清的话下一条断言看到的是上一条的结果
  document.documentElement.classList.remove('dark')
  document.documentElement.style.colorScheme = ''
  document.querySelector('meta[name="theme-color"]')?.setAttribute('content', '')
  window.localStorage.clear()
  vi.restoreAllMocks()
  vi.unstubAllGlobals()
})

/** 造一个可控的 matchMedia。`emit` 用来模拟用户中途切换系统主题。 */
function stubMatchMedia(matches: boolean) {
  const listeners = new Set<(e: MediaQueryListEvent) => void>()
  const mql = {
    matches,
    media: '(prefers-color-scheme: dark)',
    addEventListener: (_type: string, fn: (e: MediaQueryListEvent) => void) => listeners.add(fn),
    removeEventListener: (_type: string, fn: (e: MediaQueryListEvent) => void) => listeners.delete(fn),
  }
  vi.stubGlobal('matchMedia', () => mql)
  return {
    mql,
    listeners,
    emit: (next: boolean) => {
      mql.matches = next
      act(() => {
        listeners.forEach((fn) => fn({ matches: next } as MediaQueryListEvent))
      })
    },
  }
}

describe('循环与解析（纯函数）', () => {
  it('循环顺序就是用户拍的：浅 → 深 → 跟随系统 → 浅', () => {
    expect([...THEME_CYCLE]).toEqual(['light', 'dark', 'system'])
    expect(nextThemeMode('light')).toBe('dark')
    expect(nextThemeMode('dark')).toBe('system')
    expect(nextThemeMode('system')).toBe('light')
  })

  it('三种模式各有文案（顶栏按钮用，不许有空标签）', () => {
    for (const m of THEME_CYCLE) expect(THEME_LABEL[m], m).toBeTruthy()
  })

  it('显式的浅/深不受系统偏好影响；只有 system 跟着系统走', () => {
    expect(resolveTheme('light', true)).toBe('light')
    expect(resolveTheme('light', false)).toBe('light')
    expect(resolveTheme('dark', false)).toBe('dark')
    expect(resolveTheme('dark', true)).toBe('dark')
    expect(resolveTheme('system', true)).toBe('dark')
    expect(resolveTheme('system', false)).toBe('light')
  })

  it('isThemeMode 只认这三个字面量', () => {
    expect(isThemeMode('light')).toBe(true)
    expect(isThemeMode('dark')).toBe(true)
    expect(isThemeMode('system')).toBe(true)
    // 这些是**曾经想过但没采用**的取值，必须是 false——否则会被当成合法模式静默接管
    expect(isThemeMode('auto')).toBe(false)
    expect(isThemeMode('')).toBe(false)
    expect(isThemeMode(null)).toBe(false)
    expect(isThemeMode(undefined)).toBe(false)
    expect(isThemeMode({ mode: 'dark' })).toBe(false)
  })
})

describe('存储：读失败/写失败都降级，不抛异常', () => {
  it('没有存过 ⇒ 跟随系统', () => {
    expect(readStoredTheme()).toBe('system')
  })

  it('存过合法值 ⇒ 用它', () => {
    window.localStorage.setItem(THEME_STORAGE_KEY, 'dark')
    expect(readStoredTheme()).toBe('dark')
  })

  it('存了个不认识的值 ⇒ 跟随系统（不是当成浅色，也不是崩）', () => {
    window.localStorage.setItem(THEME_STORAGE_KEY, 'sepia')
    expect(readStoredTheme()).toBe('system')
  })

  it('🔴 localStorage.getItem 抛异常（隐私模式）⇒ 跟随系统，且不往外抛', () => {
    vi.spyOn(Storage.prototype, 'getItem').mockImplementation(() => {
      throw new DOMException('denied', 'SecurityError')
    })
    expect(() => readStoredTheme()).not.toThrow()
    expect(readStoredTheme()).toBe('system')
  })

  it('🔴 localStorage.setItem 抛异常 ⇒ 吞掉，不往外抛', () => {
    vi.spyOn(Storage.prototype, 'setItem').mockImplementation(() => {
      throw new DOMException('quota', 'QuotaExceededError')
    })
    expect(() => storeTheme('dark')).not.toThrow()
  })

  it('系统偏好取不到（jsdom 就是这种情况）⇒ 按浅色，不抛', () => {
    // 不 stub，直接用 jsdom 的真实状态：window.matchMedia === undefined
    expect(typeof window.matchMedia).toBe('undefined')
    expect(() => systemPrefersDark()).not.toThrow()
    expect(systemPrefersDark()).toBe(false)
  })

  it('matchMedia 存在但调用时抛 ⇒ 也按浅色', () => {
    vi.stubGlobal('matchMedia', () => {
      throw new Error('boom')
    })
    expect(systemPrefersDark()).toBe(false)
  })
})

describe('applyTheme：三处 DOM 落点', () => {
  it('深色 ⇒ html.dark + color-scheme + meta theme-color', () => {
    applyTheme('dark')
    expect(document.documentElement.classList.contains('dark')).toBe(true)
    expect(document.documentElement.style.colorScheme).toBe('dark')
    expect(document.querySelector('meta[name="theme-color"]')?.getAttribute('content')).toBe(TOPBAR_COLOR)
  })

  it('切回浅色 ⇒ 类被摘掉（不是叠加上去）', () => {
    applyTheme('dark')
    applyTheme('light')
    expect(document.documentElement.classList.contains('dark')).toBe(false)
    expect(document.documentElement.style.colorScheme).toBe('light')
    // 主题色两种主题相同，但**取值必须仍被写对**——判据是"meta 内容 === 顶栏色"，
    // 这样将来顶栏改成跟主题走时，这条断言会跟着变红/变绿，而不是悄悄失效。
    expect(document.querySelector('meta[name="theme-color"]')?.getAttribute('content')).toBe(TOPBAR_COLOR)
  })

  it('meta 被删掉时**就地补一个**，而不是静默不更新', () => {
    document.querySelector('meta[name="theme-color"]')?.remove()
    applyTheme('dark')
    expect(document.querySelector('meta[name="theme-color"]')?.getAttribute('content')).toBe(TOPBAR_COLOR)
  })
})

describe('useTheme（真渲染）', () => {
  it('没存过 ⇒ system；系统是浅色 ⇒ 不挂 dark', () => {
    stubMatchMedia(false)
    mount()
    expect(last?.mode).toBe('system')
    expect(last?.resolved).toBe('light')
    expect(document.documentElement.classList.contains('dark')).toBe(false)
  })

  it('跟随系统且系统是深色 ⇒ 挂上 dark', () => {
    stubMatchMedia(true)
    mount()
    expect(last?.mode).toBe('system')
    expect(last?.resolved).toBe('dark')
    expect(document.documentElement.classList.contains('dark')).toBe(true)
  })

  it('记忆生效：存过 dark ⇒ 直接深色，与系统偏好无关', () => {
    window.localStorage.setItem(THEME_STORAGE_KEY, 'dark')
    stubMatchMedia(false)
    mount()
    expect(last?.mode).toBe('dark')
    expect(document.documentElement.classList.contains('dark')).toBe(true)
  })

  it('cycle 按 浅 → 深 → 跟随系统 走，并写回记忆', () => {
    stubMatchMedia(false)
    mount()
    act(() => last?.setMode('light'))
    expect(document.documentElement.classList.contains('dark')).toBe(false)
    expect(window.localStorage.getItem(THEME_STORAGE_KEY)).toBe('light')

    act(() => last?.cycle())
    expect(last?.mode).toBe('dark')
    expect(document.documentElement.classList.contains('dark')).toBe(true)
    expect(window.localStorage.getItem(THEME_STORAGE_KEY)).toBe('dark')

    act(() => last?.cycle())
    expect(last?.mode).toBe('system')
    expect(window.localStorage.getItem(THEME_STORAGE_KEY)).toBe('system')

    act(() => last?.cycle())
    expect(last?.mode).toBe('light')
  })

  it('跟随系统时，系统偏好中途变化会跟着变', () => {
    const mq = stubMatchMedia(false)
    mount()
    expect(document.documentElement.classList.contains('dark')).toBe(false)
    mq.emit(true)
    expect(document.documentElement.classList.contains('dark')).toBe(true)
    mq.emit(false)
    expect(document.documentElement.classList.contains('dark')).toBe(false)
  })

  it('显式选了浅色后，系统偏好变化**不该**影响页面', () => {
    const mq = stubMatchMedia(false)
    mount()
    act(() => last?.setMode('light'))
    mq.emit(true)
    expect(document.documentElement.classList.contains('dark')).toBe(false)
  })

  it('🔴 存储写不进去时，切换仍然当场生效（降级为"不记忆"，不是"切换失灵"）', () => {
    vi.spyOn(Storage.prototype, 'setItem').mockImplementation(() => {
      throw new DOMException('quota', 'QuotaExceededError')
    })
    stubMatchMedia(false)
    mount()
    act(() => last?.setMode('light'))
    act(() => last?.cycle())
    expect(last?.mode).toBe('dark')
    expect(document.documentElement.classList.contains('dark')).toBe(true)
  })

  it('🔴 存储读不了时也能挂载（jsdom 无 matchMedia + 存储抛异常，双重降级）', () => {
    vi.spyOn(Storage.prototype, 'getItem').mockImplementation(() => {
      throw new DOMException('denied', 'SecurityError')
    })
    mount()
    expect(last?.mode).toBe('system')
    expect(last?.resolved).toBe('light')
  })
})

/**
 * 跨文件的常量一致性。
 *
 * 这三条守的是**同一份数据写在三个文件里**（`index.html` 的防闪脚本、`manifest.json`、
 * `useTheme.ts`）。它们之间**没有任何东西会报错**：键名写错 ⇒ 每次刷新闪一下白；
 * 类名写错 ⇒ 防闪脚本挂的类 CSS 不认 ⇒ 同样是闪一下；theme-color 不一致 ⇒
 * 标题栏和黑条是两个颜色。三种都只是"看起来有点不对"，而没人会去比对三个文件。
 *
 * 判据放在这里而不是三个文件各自的注释里：注释不会被执行（CLAUDE.md §㊽）。
 */
describe('index.html / manifest.json 与 useTheme 的常量一致', () => {
  const manifest = JSON.parse(manifestRaw) as { theme_color: string; background_color: string }

  it('防闪脚本用的存储键就是 THEME_STORAGE_KEY', () => {
    expect(htmlRaw).toContain(`'${THEME_STORAGE_KEY}'`)
  })

  it('防闪脚本挂的类名就是 CSS 认的那个（dark）', () => {
    expect(htmlRaw).toMatch(/classList\.add\('dark'\)/)
  })

  it('index.html 的 meta theme-color 初值就是 TOPBAR_COLOR', () => {
    expect(htmlRaw).toContain(`<meta name="theme-color" content="${TOPBAR_COLOR}">`)
  })

  it('manifest 的 theme_color 与顶栏色一致（PWA 标题栏要和页面黑条连成一片）', () => {
    expect(manifest.theme_color).toBe(TOPBAR_COLOR)
  })

  it('manifest 的 background_color 已不再是旧的浅蓝灰，且是合法十六进制', () => {
    expect(manifest.background_color).not.toBe('#f6f7f9')
    expect(manifest.background_color).toMatch(/^#[0-9a-f]{6}$/)
  })
})
