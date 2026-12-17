import { createContext, useContext, useEffect, useMemo, useState, type ReactNode } from 'react'
import {
  getLocale,
  LOCALE_EVENT,
  readLocale,
  setLocale as setGlobalLocale,
  subscribeLocale,
  translate, translateAny, translateRequired,
  type I18nKey, type Locale,
} from './i18n'

export interface I18nContextValue {
  locale: Locale
  setLocale: (locale: Locale) => void
  toggleLocale: () => void
  t: (key: I18nKey) => string
  raw: (value: string) => string
}

const I18nContext = createContext<I18nContextValue | null>(null)

export function I18nProvider({ children }: { children: ReactNode }) {
  const [locale, setLocaleState] = useState<Locale>(() => {
    const initial = readLocale()
    setGlobalLocale(initial)
    return initial
  })

  useEffect(() => {
    const update = () => setLocaleState(getLocale())
    const unsubscribe = subscribeLocale(update)
    const onExternal = () => update()
    window.addEventListener(LOCALE_EVENT, onExternal)
    return () => {
      unsubscribe()
      window.removeEventListener(LOCALE_EVENT, onExternal)
    }
  }, [])

  useEffect(() => {
    document.documentElement.lang = locale
    document.title = locale === 'en-US' ? 'forge Build Observatory' : 'forge 构建观察台'
  }, [locale])

  const value = useMemo<I18nContextValue>(() => ({
    locale,
    setLocale: (next) => {
      setGlobalLocale(next)
      setLocaleState(next)
    },
    toggleLocale: () => {
      const next = locale === 'zh-CN' ? 'en-US' : 'zh-CN'
      setGlobalLocale(next)
      setLocaleState(next)
    },
    t: (key) => translateRequired(key, locale),
    raw: (value) => translateAny(value, locale),
  }), [locale])

  return <I18nContext.Provider value={value}>{children}</I18nContext.Provider>
}

/**
 * 没有 `I18nProvider` 时的回退值（组件测试单独挂叶子、以及将来嵌入别处时用）。
 *
 * 🔴 **它必须是个模块级常量，不能每次 `useI18n()` 现造一个。**
 * 现造的话，`t` 与 `raw` 的**函数身份每次渲染都变**；任何把 `raw` 写进 `useEffect` 依赖数组的
 * 组件（`DiagDrawer` 的预检就是）于是每渲染一次就重跑一次 effect、effect 里又 `setState`
 * ⇒ **无限渲染**。2026-09-15 实测的形态是：组件本身没有任何问题，而测试里
 * `await act(async () => {})` **直接挂到超时**（同步 `act` 看不出来——它只多渲染一次）。
 * ⚠️ 真实应用里看不到这个循环：Provider 那一份是 `useMemo` 的、身份稳定
 * ——**只有"没有 Provider 地单独挂载"时才发作，而那正是组件测试的常态**，
 * 也就是这个回退值存在的理由本身。
 *
 * `locale` 用取值器保留"切语言后回退值也跟着变"的行为（`t`/`raw` 都是调用时现读
 * `getLocale()`，本来就不会陈旧）。
 */
const FALLBACK_I18N: I18nContextValue = {
  get locale() {
    return getLocale()
  },
  setLocale: setGlobalLocale,
  toggleLocale: () => setGlobalLocale(getLocale() === 'zh-CN' ? 'en-US' : 'zh-CN'),
  t: (key) => translateRequired(key, getLocale()),
  raw: (value) => translateAny(value, getLocale()),
}

export function useI18n(): I18nContextValue {
  const value = useContext(I18nContext)
  // 组件测试会在没有完整外壳的情况下单独挂载叶子组件；这里的回退值让这些测试
  // 与其它嵌入场景仍然可用，正式应用则总是由 main.tsx 提供 Provider。
  // ⚠️ 返回**同一个常量**（理由见上面那段），不要在这里写对象字面量。
  if (value) return value
  return FALLBACK_I18N
}
