import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { InstallDialog } from './InstallDialog'
import type { Artifact } from '@/lib/types'

/**
 * APK 一键安装对话框。
 *
 * 四条最要紧的（对应待办里的产品要求）：
 * ① **多台在线设备不能预选**——必须用户显式点一台才能确认。
 * ② **只有一台在线才自动选中**。
 * ③ **Debug 启动失败不能冒充安装失败，也不能冒充启动成功**——三种终局分得开。
 * ④ **无论成功失败都把这次的参数选择写回 `install-prefs`**。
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
  if (container) container.remove()
  root = null
  container = null
  document.querySelectorAll('[data-slot="dialog-content"]').forEach((n) => n.remove())
  vi.unstubAllGlobals()
})

function render(over: Partial<Parameters<typeof InstallDialog>[0]> = {}) {
  const onClose = vi.fn()
  const toast = vi.fn()
  container = document.createElement('div')
  document.body.appendChild(container)
  root = createRoot(container)
  act(() => {
    root?.render(<InstallDialog open onClose={onClose} jobId="job_1" artifact={ARTIFACT} toast={toast} {...over} />)
  })
  return { onClose, toast }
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

/** 造一个按 URL 分发的假 fetch。`install` 未给时默认返回一个"安装成功、不带 launch"的响应。 */
function mockFetch(opts: {
  devices?: Array<{ serial: string; state: string; model?: string | null }>
  devicesStatus?: number
  prefs?: typeof DEFAULT_PREFS
  install?: { status: number; body: unknown }
  onInstallBody?: (body: unknown) => void
  onPutPrefsBody?: (body: unknown) => void
}) {
  const devices = opts.devices ?? [{ serial: 'R58N', state: 'device', model: 'Pixel 6' }]
  const prefs = opts.prefs ?? DEFAULT_PREFS
  return vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    if (url === '/api/adb/devices') {
      return new Response(JSON.stringify({ ok: true, devices }), { status: opts.devicesStatus ?? 200 })
    }
    if (url === '/api/install-prefs' && (!init || init.method == null)) {
      return new Response(JSON.stringify(prefs), { status: 200 })
    }
    if (url === '/api/install-prefs' && init?.method === 'PUT') {
      const body: unknown = init.body ? JSON.parse(String(init.body)) : null
      opts.onPutPrefsBody?.(body)
      return new Response(JSON.stringify({ ...prefs, ...(body as object) }), { status: 200 })
    }
    if (url.includes('/install')) {
      const body: unknown = init?.body ? JSON.parse(String(init.body)) : null
      opts.onInstallBody?.(body)
      const outcome = opts.install ?? { status: 200, body: { ok: true, installed: true, launch: null } }
      return new Response(JSON.stringify(outcome.body), { status: outcome.status })
    }
    return new Response('nope', { status: 404 })
  })
}

describe('设备列表', () => {
  it('多台在线设备 ⇒ 不预选，确认按钮保持禁用直到用户点一台', async () => {
    vi.stubGlobal(
      'fetch',
      mockFetch({ devices: [{ serial: 'A', state: 'device', model: 'Pixel 6' }, { serial: 'B', state: 'device', model: 'Pixel 8' }] }),
    )
    render()
    await flush()
    expect(($('#install-confirm') as HTMLButtonElement).disabled, '多台在线不能默认选中').toBe(true)
    click('[data-install-device="A"]')
    await flush()
    expect(($('#install-confirm') as HTMLButtonElement).disabled).toBe(false)
    expect($('[data-install-device="A"]')?.getAttribute('data-state')).toBe('selected')
    expect($('[data-install-device="B"]')?.getAttribute('data-state')).toBe('idle')
  })

  it('恰好一台在线 ⇒ 自动选中，确认按钮可用', async () => {
    vi.stubGlobal('fetch', mockFetch({ devices: [{ serial: 'ONLY', state: 'device', model: 'Pixel 6' }] }))
    render()
    await flush()
    expect($('[data-install-device="ONLY"]')?.getAttribute('data-state')).toBe('selected')
    expect(($('#install-confirm') as HTMLButtonElement).disabled).toBe(false)
  })

  it('离线/未授权设备不可点、显示原因，且不计入"自动选中"的判断', async () => {
    vi.stubGlobal(
      'fetch',
      mockFetch({
        devices: [
          { serial: 'OFF', state: 'offline' },
          { serial: 'UNAUTH', state: 'unauthorized' },
        ],
      }),
    )
    render()
    await flush()
    const off = $('[data-install-device="OFF"]') as HTMLButtonElement
    const unauth = $('[data-install-device="UNAUTH"]') as HTMLButtonElement
    expect(off.disabled).toBe(true)
    expect(unauth.disabled).toBe(true)
    // 一台在线都没有 ⇒ 不该因为"只有一台设备"就把不可选的那台当成选中。
    expect(($('#install-confirm') as HTMLButtonElement).disabled).toBe(true)
  })

  it('列设备失败 ⇒ 显示服务端原因，确认按钮禁用', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: RequestInfo | URL) => {
        const url = String(input)
        if (url === '/api/adb/devices') return new Response(JSON.stringify({ ok: false, error: '找不到 adb 可执行文件' }), { status: 503 })
        if (url === '/api/install-prefs') return new Response(JSON.stringify(DEFAULT_PREFS), { status: 200 })
        return new Response('nope', { status: 404 })
      }),
    )
    render()
    await flush()
    expect($('#install-devices-error')?.textContent).toContain('adb')
    expect(($('#install-confirm') as HTMLButtonElement).disabled).toBe(true)
  })

  it('🔴 列设备/安装失败的原因文案不带那句"请求没送到 daemon"的误导性后缀（qa 验收找到的缺陷）', async () => {
    // `writeFailureText` 是给 forge 子进程 spawn 契约设计的（有 exitCode ⇒ 命令自己拒绝；
    // 没有 ⇒ 恒定一句"请求没送到 daemon，或 daemon 在入口就拒了它"）。adb 相关端点从设计上
    // 就不带 exitCode（不是 spawn_forge 语义），走那个函数会永远落进后一个分支——即使 adb
    // 已经给出明确原因，也会被拼上这句误导性后缀、把用户带偏去怀疑网络/CSRF。
    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: RequestInfo | URL) => {
        const url = String(input)
        if (url === '/api/adb/devices') return new Response(JSON.stringify({ ok: false, error: '架构不匹配：设备是 arm64-v8a，这台 adb 只认 x86_64' }), { status: 500 })
        if (url === '/api/install-prefs') return new Response(JSON.stringify(DEFAULT_PREFS), { status: 200 })
        return new Response('nope', { status: 404 })
      }),
    )
    render()
    await flush()
    const devErr = $('#install-devices-error')?.textContent ?? ''
    expect(devErr).toContain('架构不匹配')
    expect(devErr).not.toContain('请求没送到 daemon')
  })
})

describe('参数记忆', () => {
  it('打开时用服务端返回的偏好预填四个开关', async () => {
    vi.stubGlobal(
      'fetch',
      mockFetch({ prefs: { version: 1, reinstall: false, allowDowngrade: true, grantPermissions: false, launchDebug: false, lastDeviceLabel: null } }),
    )
    render()
    await flush()
    expect($('#install-toggle-reinstall')?.getAttribute('aria-checked')).toBe('false')
    expect($('#install-toggle-downgrade')?.getAttribute('aria-checked')).toBe('true')
    expect($('#install-toggle-grant')?.getAttribute('aria-checked')).toBe('false')
    expect($('#install-toggle-launch')?.getAttribute('aria-checked')).toBe('false')
  })

  it('安装成功后把当前选择 PUT 回 install-prefs', async () => {
    let putBody: unknown = null
    vi.stubGlobal('fetch', mockFetch({ onPutPrefsBody: (b) => (putBody = b) }))
    render()
    await flush()
    click('#install-confirm')
    await flush()
    expect(putBody).toMatchObject({ reinstall: true, allowDowngrade: false, grantPermissions: true, launchDebug: true })
    expect((putBody as { lastDeviceLabel?: string }).lastDeviceLabel).toContain('R58N')
  })

  it('🔴 adb install 本身失败时同样把当前选择 PUT 回 install-prefs（"无论成功失败"不是只对成功那半生效）', async () => {
    // reviewer mutation 实测：把这行为改成"只在成功时才写"，21 个前端测试原本全绿不受影响
    // ——说明失败分支上这个承诺此前没有任何测试钉住，这条补上。
    let putCalled = false
    let putBody: unknown = null
    vi.stubGlobal(
      'fetch',
      mockFetch({
        install: { status: 422, body: { ok: false, error: '安装失败：Failure [INSTALL_FAILED_ALREADY_EXISTS]', errorCode: 'INSTALL_FAILED' } },
        onPutPrefsBody: (b) => {
          putCalled = true
          putBody = b
        },
      }),
    )
    render()
    await flush()
    click('#install-confirm')
    await flush()
    expect(putCalled, 'install 失败也该写回一次 install-prefs').toBe(true)
    expect(putBody).toMatchObject({ reinstall: true, allowDowngrade: false, grantPermissions: true, launchDebug: true })
    // 顺带确认失败本身仍然照常展示，写偏好没有把失败结果吞掉。
    expect($('#install-error')?.textContent).toContain('ALREADY_EXISTS')
  })
})

describe('安装结果的三种终局', () => {
  it('安装成功、未勾选 Debug 启动 ⇒ 只显示安装成功，没有 launch 相关内容', async () => {
    vi.stubGlobal('fetch', mockFetch({ install: { status: 200, body: { ok: true, installed: true, launch: null } } }))
    render()
    await flush()
    click('#install-confirm')
    await flush()
    expect($('#install-success')).not.toBeNull()
    expect($('#install-launch-ok')).toBeNull()
    expect($('#install-launch-failed')).toBeNull()
  })

  it('安装成功、Debug 启动也成功 ⇒ 明确展示包名/Activity', async () => {
    vi.stubGlobal(
      'fetch',
      mockFetch({
        install: { status: 200, body: { ok: true, installed: true, launch: { attempted: true, ok: true, package: 'com.example.app', activity: 'com.example.app.MainActivity' } } },
      }),
    )
    render()
    await flush()
    click('#install-confirm')
    await flush()
    expect($('#install-success')).not.toBeNull()
    expect($('#install-launch-ok')?.textContent).toContain('com.example.app')
    expect($('#install-launch-failed')).toBeNull()
  })

  it('🔴 安装成功但 Debug 启动没成功 ⇒ 安装结果仍是成功，同时明确说启动没成功（不是"安装失败"，也不是冒充"启动了"）', async () => {
    vi.stubGlobal(
      'fetch',
      mockFetch({
        install: {
          status: 200,
          body: { ok: true, installed: true, launch: { attempted: true, ok: false, reason: '在 /opt/sdk 下没有找到可用的 aapt' } },
        },
      }),
    )
    const { toast } = render()
    await flush()
    click('#install-confirm')
    await flush()
    expect($('#install-success'), '安装本身必须仍然是成功').not.toBeNull()
    expect($('#install-launch-failed')?.textContent).toContain('aapt')
    expect($('#install-launch-ok')).toBeNull()
    const lastToast = toast.mock.calls.at(-1)?.[0] as string
    expect(lastToast).not.toContain('安装成功')
  })

  it('adb install 本身失败 ⇒ 显示原因、对话框不进入"成功"态（可以重试）', async () => {
    vi.stubGlobal(
      'fetch',
      mockFetch({
        install: { status: 422, body: { ok: false, error: '安装失败：Failure [INSTALL_FAILED_ALREADY_EXISTS]', errorCode: 'INSTALL_FAILED' } },
      }),
    )
    const { onClose } = render()
    await flush()
    click('#install-confirm')
    await flush()
    const errText = $('#install-error')?.textContent ?? ''
    expect(errText).toContain('ALREADY_EXISTS')
    expect(errText, '不该走 writeFailureText 那套"没送到 daemon"的误导性后缀').not.toContain('请求没送到 daemon')
    expect($('#install-success')).toBeNull()
    expect($('#install-done')).toBeNull()
    expect(onClose).not.toHaveBeenCalled()
  })
})

describe('请求形状', () => {
  it('确认安装时把选中的设备与四个开关一起发给服务端', async () => {
    let sent: unknown = null
    vi.stubGlobal('fetch', mockFetch({ onInstallBody: (b) => (sent = b) }))
    render()
    await flush()
    // 切一下开关，确认它们真的被带上（不是发一份写死的默认值）。
    click('#install-toggle-downgrade')
    await flush()
    click('#install-confirm')
    await flush()
    expect(sent).toMatchObject({ serial: 'R58N', reinstall: true, allowDowngrade: true, grantPermissions: true, launchDebug: true })
  })
})
