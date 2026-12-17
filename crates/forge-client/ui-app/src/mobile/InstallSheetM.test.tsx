import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { InstallSheetM } from './InstallSheetM'
import type { InstallSheetProps } from './contracts'
import type { Artifact } from '@/lib/types'

/**
 * 移动端「安装到设备」底部 sheet。
 *
 * 与 PC 侧 `InstallDialog.test.tsx` 断言同一批产品要求（数据/状态层共用同一个
 * `hooks/useInstallFlow`），这里只额外钉两条移动端专属的东西：
 * ① `open=false` 或 `artifact=null` 时**整个 sheet 不渲染**（不是渲染出来但隐藏）；
 * ② 遮罩点击 = 取消（与 `CancelSheet`/`ActionSheetM` 同一处置）。
 */

;(globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT: boolean }).IS_REACT_ACT_ENVIRONMENT = true

const DEFAULT_PREFS = {
  version: 1,
  reinstall: true,
  allowDowngrade: false,
  grantPermissions: true,
  launchDebug: true,
  lastDeviceLabel: null,
}

const ARTIFACT: Artifact = { event: 'artifact_completed', index: 3, name: 'app-debug.apk', size: 12_345_678, localPath: '/tmp/app-debug.apk' }

let container: HTMLDivElement | null = null
let root: Root | null = null

afterEach(() => {
  act(() => root?.unmount())
  container?.remove()
  root = null
  container = null
  vi.unstubAllGlobals()
})

function render(over: Partial<InstallSheetProps> = {}) {
  const onDismiss = vi.fn()
  const toast = vi.fn()
  container = document.createElement('div')
  document.body.appendChild(container)
  root = createRoot(container)
  act(() => {
    root?.render(<InstallSheetM open jobId="job_1" artifact={ARTIFACT} onDismiss={onDismiss} toast={toast} {...over} />)
  })
  return { onDismiss, toast }
}

const $ = (sel: string): HTMLElement | null => document.querySelector(sel)
const click = (sel: string): void => {
  const el = $(sel)
  if (!el) throw new Error(`找不到 ${sel}`)
  act(() => {
    el.dispatchEvent(new MouseEvent('click', { bubbles: true }))
  })
}
const flush = async (): Promise<void> => {
  await act(async () => {
    await new Promise((r) => setTimeout(r, 20))
  })
}

function mockFetch(opts: {
  devices?: Array<{ serial: string; state: string; model?: string | null }>
  install?: { status: number; body: unknown }
}) {
  const devices = opts.devices ?? [{ serial: 'R58N', state: 'device', model: 'Pixel 6' }]
  return vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/adb/devices') return new Response(JSON.stringify({ ok: true, devices }), { status: 200 })
    if (url === '/api/install-prefs' && (!init || init.method == null)) return new Response(JSON.stringify(DEFAULT_PREFS), { status: 200 })
    if (url === '/api/install-prefs' && init?.method === 'PUT') return new Response(JSON.stringify(DEFAULT_PREFS), { status: 200 })
    if (url.includes('/install')) {
      const outcome = opts.install ?? { status: 200, body: { ok: true, installed: true, launch: null } }
      return new Response(JSON.stringify(outcome.body), { status: outcome.status })
    }
    return new Response('nope', { status: 404 })
  })
}

describe('可见性', () => {
  it('open=false ⇒ 整个 sheet 不渲染', () => {
    vi.stubGlobal('fetch', mockFetch({}))
    render({ open: false })
    expect($('#m-install-sheet')).toBeNull()
  })

  it('artifact=null ⇒ 整个 sheet 不渲染（即使 open=true）', () => {
    vi.stubGlobal('fetch', mockFetch({}))
    render({ artifact: null })
    expect($('#m-install-sheet')).toBeNull()
  })

  it('点遮罩 = 取消（与 CancelSheet/ActionSheetM 同一处置）', async () => {
    vi.stubGlobal('fetch', mockFetch({}))
    const { onDismiss } = render()
    await flush()
    click('#m-install-sheet-backdrop')
    expect(onDismiss).toHaveBeenCalledTimes(1)
  })

  it('🔴 明确点破"装在电脑上，不是这部手机"（待办验收标准：SSH/手机访问那一行）', async () => {
    vi.stubGlobal('fetch', mockFetch({}))
    render()
    await flush()
    const hint = $('#m-install-host-hint')?.textContent ?? ''
    expect(hint, '要点①：执行动作在 daemon 所在电脑').toContain('daemon')
    expect(hint, '要点②：设备列表不是手机本身').toContain('不是这部手机')
  })

  it('安装出结果之后那句提醒不再需要占地方，随表单一起收起', async () => {
    vi.stubGlobal('fetch', mockFetch({ install: { status: 200, body: { ok: true, installed: true, launch: null } } }))
    render()
    await flush()
    click('#m-install-confirm')
    await flush()
    expect($('#m-install-host-hint')).toBeNull()
  })
})

describe('设备选择（与 PC 侧同一条产品要求）', () => {
  it('多台在线设备 ⇒ 不预选，确认按钮保持禁用直到用户点一台', async () => {
    vi.stubGlobal(
      'fetch',
      mockFetch({ devices: [{ serial: 'A', state: 'device', model: 'Pixel 6' }, { serial: 'B', state: 'device', model: 'Pixel 8' }] }),
    )
    render()
    await flush()
    expect(($('#m-install-confirm') as HTMLButtonElement).disabled).toBe(true)
    click('[data-m-install-device="A"]')
    await flush()
    expect(($('#m-install-confirm') as HTMLButtonElement).disabled).toBe(false)
  })

  it('恰好一台在线 ⇒ 自动选中', async () => {
    vi.stubGlobal('fetch', mockFetch({ devices: [{ serial: 'ONLY', state: 'device', model: 'Pixel 6' }] }))
    render()
    await flush()
    expect($('[data-m-install-device="ONLY"]')?.getAttribute('data-state')).toBe('selected')
    expect(($('#m-install-confirm') as HTMLButtonElement).disabled).toBe(false)
  })
})

describe('安装结果的三种终局', () => {
  it('安装成功、Debug 启动也成功', async () => {
    vi.stubGlobal(
      'fetch',
      mockFetch({
        install: { status: 200, body: { ok: true, installed: true, launch: { attempted: true, ok: true, package: 'com.example.app', activity: 'com.example.app.MainActivity' } } },
      }),
    )
    render()
    await flush()
    click('#m-install-confirm')
    await flush()
    expect($('#m-install-success')).not.toBeNull()
    expect($('#m-install-launch-ok')?.textContent).toContain('com.example.app')
    expect($('#m-install-done')).not.toBeNull()
  })

  it('🔴 安装成功但 Debug 启动没成功 ⇒ 安装结果仍是成功，同时明确说启动没成功', async () => {
    vi.stubGlobal(
      'fetch',
      mockFetch({
        install: { status: 200, body: { ok: true, installed: true, launch: { attempted: true, ok: false, reason: '在 /opt/sdk 下没有找到可用的 aapt' } } },
      }),
    )
    render()
    await flush()
    click('#m-install-confirm')
    await flush()
    expect($('#m-install-success')).not.toBeNull()
    expect($('#m-install-launch-failed')?.textContent).toContain('aapt')
    expect($('#m-install-launch-ok')).toBeNull()
  })

  it('adb install 本身失败 ⇒ 显示原因、不进入"成功"态', async () => {
    vi.stubGlobal(
      'fetch',
      mockFetch({ install: { status: 422, body: { ok: false, error: '安装失败：Failure [INSTALL_FAILED_ALREADY_EXISTS]', errorCode: 'INSTALL_FAILED' } } }),
    )
    const { onDismiss } = render()
    await flush()
    click('#m-install-confirm')
    await flush()
    expect($('#m-install-error')?.textContent).toContain('ALREADY_EXISTS')
    expect($('#m-install-success')).toBeNull()
    expect(onDismiss).not.toHaveBeenCalled()
  })
})
