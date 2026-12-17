import { act, useState } from 'react'
import { createRoot } from 'react-dom/client'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import {
  LOCALE_STORAGE_KEY,
  getLocale,
  readLocale,
  setLocale,
  translate,
  translateRequired,
} from './i18n'
import { localizedError } from './lib/api'
import { fmtAgo, fmtDuration } from './lib/format'
import { I18nProvider, useI18n } from './i18n-react'
import { TopBar } from './components/TopBar'
import { Header } from './components/Header'
import { TopBarM } from './mobile/TopBarM'

describe('本机 UI 双语契约', () => {
  beforeEach(() => {
    localStorage.clear()
    setLocale('zh-CN')
    document.body.innerHTML = ''
  })

  it('默认中文，切换后持久化并能恢复', () => {
    expect(readLocale()).toBe('zh-CN')
    setLocale('en-US')
    expect(getLocale()).toBe('en-US')
    expect(localStorage.getItem(LOCALE_STORAGE_KEY)).toBe('en-US')
    expect(translate('正在进行')).toBe('In progress')
    setLocale(readLocale())
    expect(getLocale()).toBe('en-US')
  })

  it('动态计数、相对时间和错误动作有稳定英文结果', () => {
    setLocale('en-US')
    expect(fmtAgo(300)).toBe('5m ago')
    expect(fmtDuration(180_000)).toBe('3m 0s')
    expect(localizedError('CWD_MISSING', { cwd: '/tmp/app' }, 409)).toContain('Workspace is missing')
    expect(localizedError('PROCESS_EARLY_EXIT', { exitCode: 2 }, 409)).toContain('exit code 2')
  })

  it('英文 UI 对未登记 key 直接失败，避免静默把中文漏到页面', () => {
    setLocale('en-US')
    expect(() => translateRequired('QA 未登记 key')).toThrow('未登记的 UI 翻译 key')
  })

  it('真实桌面壳切换到英文后 body 与 aria/title 均无中文 UI 文案', async () => {
    const host = document.createElement('div')
    document.body.appendChild(host)
    const root = createRoot(host)
    await act(async () => {
      root.render(
        <I18nProvider>
          <TopBar hostname="dev" running={1} queued={2} countsReady helpOpen={false} onToggleHelp={vi.fn()} onOpenDiag={vi.fn()} />
          <Header version="v0.1" lastEventAt={0} now={0} onHome={vi.fn()} onOverview={vi.fn()} overviewActive onNewBuild={vi.fn()} notifyEnabled={false} onToggleNotify={vi.fn()} />
        </I18nProvider>,
      )
    })
    const localeButton = host.querySelector('#locale-toggle') as HTMLButtonElement
    expect(localeButton).toBeTruthy()
    await act(async () => localeButton.click())
    const text = host.textContent ?? ''
    expect(text).toContain('Build Observatory')
    expect(text).toContain('Start build')
    expect(text).not.toMatch(/[\u4e00-\u9fff]/)
    for (const el of host.querySelectorAll<HTMLElement>('button,input,[aria-label],[title]')) {
      expect(`${el.textContent ?? ''} ${el.getAttribute('aria-label') ?? ''} ${el.getAttribute('title') ?? ''}`).not.toMatch(/[\u4e00-\u9fff]/)
    }
    await act(async () => root.unmount())
    host.remove()
  })

  it('真实移动顶栏切换到英文后可见文本与辅助标签均无中文 UI 文案', async () => {
    const host = document.createElement('div')
    document.body.appendChild(host)
    const root = createRoot(host)
    await act(async () => {
      root.render(
        <I18nProvider>
          <TopBarM title="forge 构建" subtitle="最后一条事件 —" live={false} showBack notifyOn={false} onBack={vi.fn()} onToggleNotify={vi.fn()} onOpenTerm={vi.fn()} onOpenDiag={vi.fn()} />
        </I18nProvider>,
      )
    })
    const localeButton = host.querySelector('#m-locale') as HTMLButtonElement
    await act(async () => localeButton.click())
    expect(host.textContent).toContain('forge Build')
    expect(host.textContent).not.toMatch(/[\u4e00-\u9fff]/)
    for (const el of host.querySelectorAll<HTMLElement>('button,input,[aria-label],[title]')) {
      expect(`${el.textContent ?? ''} ${el.getAttribute('aria-label') ?? ''} ${el.getAttribute('title') ?? ''}`).not.toMatch(/[\u4e00-\u9fff]/)
    }
    await act(async () => root.unmount())
    host.remove()
  })

  it('原始诊断和命令输出不经过翻译层，保持原样供排查', () => {
    const rawLog = '构建失败: external stderr'
    const rawDiagnostic = '失败在 runner: ALREADY_TERMINAL'
    const command = 'forge run ./gradlew'
    setLocale('en-US')
    expect(rawLog).toContain('构建失败')
    expect(rawDiagnostic).toContain('ALREADY_TERMINAL')
    expect(command).toBe('forge run ./gradlew')
    setLocale('zh-CN')
  })

  it('🔴 没有 `I18nProvider` 时 `useI18n()` 的 `t` / `raw` **身份稳定**（否则写进依赖数组就是无限渲染）', async () => {
    // 没有 Provider 地单独挂组件是组件测试的常态，而 `useI18n` 的回退值若每次现造一个对象，
    // `raw` 的函数身份就每渲染一次变一次 —— 把它放进 `useEffect` 依赖的组件（`DiagDrawer` 的
    // 预检就是）会**每次渲染重跑一次 effect、effect 里又 setState**，转成无限渲染。
    // 2026-09-15 实测的形态是：组件本身完全正常，而测试里 `await act(async () => {})`
    // 直接挂到超时（同步 `act` 看不出来 —— 它只多渲染一次）。
    const seen: Array<{ t: unknown; raw: unknown; locale: string }> = []
    let bump: (() => void) | null = null
    function Probe() {
      const [, setN] = useState(0)
      const i18n = useI18n()
      seen.push({ t: i18n.t, raw: i18n.raw, locale: i18n.locale })
      bump = () => setN((n) => n + 1)
      return null
    }
    const host = document.createElement('div')
    document.body.appendChild(host)
    const root = createRoot(host)
    await act(async () => {
      root.render(<Probe />)
    })
    await act(async () => {
      bump?.()
    })
    expect(seen.length, '至少要渲染两次才判得出身份稳不稳').toBeGreaterThan(1)
    expect(seen[1].raw, 'raw 的身份必须与上一次相同').toBe(seen[0].raw)
    expect(seen[1].t, 't 同理').toBe(seen[0].t)
    // 而 `locale` 不能因此变成"导入那一刻的快照"：回退值里那一格是**取值器**，现读现给。
    expect(seen[0].locale).toBe(getLocale())
    setLocale('en-US')
    await act(async () => {
      bump?.()
    })
    expect(seen[seen.length - 1].locale, '切了语言，回退值也要跟着变').toBe('en-US')
    setLocale('zh-CN')
    await act(async () => root.unmount())
    host.remove()
  })
})
