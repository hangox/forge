import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { CleanupDialog } from './CleanupDialog'

/**
 * 清理对话框。
 *
 * 两条最要紧的：
 * ① **数字必须来自服务端**（`/api/history/usage`），不自己算、不写常量——
 *    上限在服务端是 `Limits`，两份迟早分叉，而分叉的表现是「页面说还能放，实际已经被回收了」。
 * ② **只有一个动作**：服务端 `POST /api/history/cleanup` 收空体、没有策略参数。
 *    设计稿画了三个单选，但画三个而它们做同一件事是在界面上说假话。
 */

;(globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT: boolean }).IS_REACT_ACT_ENVIRONMENT = true

const USAGE = {
  totalBytes: 1_300_000_000,
  logBytes: 800_000_000,
  jobCount: 12,
  pendingCount: 2,
  limitBytes: 1_073_741_824,
  limitJobs: 50,
  limitDays: 7,
}

let container: HTMLDivElement | null = null
let root: Root | null = null

afterEach(() => {
  act(() => root?.unmount())
  if (container) container.remove()
  root = null
  container = null
  // ModalShell 走 radix Portal，节点挂在 body 上（不在 container 里）
  document.querySelectorAll('[data-slot="dialog-content"]').forEach((n) => n.remove())
  vi.unstubAllGlobals()
})

function render(over: Partial<Parameters<typeof CleanupDialog>[0]> = {}) {
  const onDone = vi.fn()
  const onClose = vi.fn()
  const toast = vi.fn()
  container = document.createElement('div')
  document.body.appendChild(container)
  root = createRoot(container)
  act(() => {
    root?.render(<CleanupDialog open onClose={onClose} onDone={onDone} toast={toast} {...over} />)
  })
  return { onDone, onClose, toast }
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

describe('读真实占用', () => {
  it('打开时读 /api/history/usage 并显示**服务端给的**数字', async () => {
    vi.stubGlobal('fetch', vi.fn(async () => new Response(JSON.stringify(USAGE), { status: 200 })))
    render()
    await flush()
    const text = $('#cleanup-usage')?.textContent ?? ''
    expect(text).toContain('12')           // jobCount
    expect(text).toContain('50')           // limitJobs（来自服务端，不是前端常量）
    expect(text).toContain('7')            // limitDays
    // 确认按钮上要写清能释放多少（拿真实值算的，不是写死的）
    expect($('#cleanup-confirm')?.textContent).toContain('MB')
  })

  it('🔴 读占用失败 ⇒ **原样显示服务端那句话**，且确认按钮禁用', async () => {
    vi.stubGlobal('fetch', vi.fn(async () => new Response('没有这个构建', { status: 500 })))
    render()
    await flush()
    expect($('#cleanup-error')?.textContent).toContain('没有这个构建')
    expect(($('#cleanup-confirm') as HTMLButtonElement).disabled, '读不到就别让点').toBe(true)
  })

  it('🔴 只有一个动作：**没有**策略单选（服务端没有策略参数，画三个就是假话）', async () => {
    vi.stubGlobal('fetch', vi.fn(async () => new Response(JSON.stringify(USAGE), { status: 200 })))
    render()
    await flush()
    expect(document.querySelectorAll('input[type="radio"]').length).toBe(0)
    expect(document.querySelectorAll('[role="radio"]').length).toBe(0)
  })
})

describe('清理', () => {
  it('确认 ⇒ POST /api/history/cleanup，报告交回外壳，文案说清"记录仍在左栏"', async () => {
    const calls: string[] = []
    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: RequestInfo | URL) => {
        const url = String(input)
        calls.push(url)
        if (url === '/api/history/usage') return new Response(JSON.stringify(USAGE), { status: 200 })
        if (url === '/api/history/cleanup') return new Response(JSON.stringify({ ok: true, removedLogs: 21, freedBytes: 812_000_000, skippedActive: 2 }), { status: 200 })
        return new Response('nope', { status: 404 })
      }),
    )
    const { onDone, onClose, toast } = render()
    await flush()
    click('#cleanup-confirm')
    await flush()

    expect(calls).toContain('/api/history/cleanup')
    expect(onDone).toHaveBeenCalledWith({ ok: true, removedLogs: 21, freedBytes: 812_000_000, skippedActive: 2 })
    expect(onClose).toHaveBeenCalled()
    const msg = toast.mock.calls[0][0] as string
    expect(msg, '文案要说明记录还在').toContain('记录仍在左栏')
    expect(msg, '跳过的那几条也要说').toContain('跳过 2 个还在跑的')
  })

  it('清理失败 ⇒ 显示原因、不关闭（用户能看见发生了什么）', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: RequestInfo | URL) => {
        const url = String(input)
        if (url === '/api/history/usage') return new Response(JSON.stringify(USAGE), { status: 200 })
        return new Response('缺少写端点要求的同源凭据', { status: 403 })
      }),
    )
    const { onDone, onClose } = render()
    await flush()
    click('#cleanup-confirm')
    await flush()
    expect(onDone).not.toHaveBeenCalled()
    expect(onClose).not.toHaveBeenCalled()
    expect($('#cleanup-error')?.textContent).toContain('同源凭据')
  })
})
