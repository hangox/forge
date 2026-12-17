import { useState, act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { CANCEL_UNCONFIRMED_MS, useCancel, type CancelController } from './useCancel'
import type { Job } from '@/lib/types'

/**
 * 取消的生命周期。
 *
 * 🔴 这一层**唯一**要紧的语义是：**中间态不伪造**。
 * hook 只管按钮；"已取消"只能由服务端的终态给出（界面读 `job.status`）。
 * 所以下面有一条**结构性**断言：调用方拿到的返回值里**没有**任何能改 job 状态的东西
 * ——它只有 `isPending` / `isUnconfirmed` / `request` 三个成员。
 */

;(globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT: boolean }).IS_REACT_ACT_ENVIRONMENT = true

let container: HTMLDivElement | null = null
let root: Root | null = null
let api: CancelController | null = null
let setJobs: ((j: Job[]) => void) | null = null
let setNow: ((n: number) => void) | null = null
let toasts: Array<[string, string | undefined]> = []

function Harness({ initial, now0, ask }: { initial: Job[]; now0: number; ask: Parameters<typeof useCancel>[0]['ask'] }) {
  const [jobs, sj] = useState(initial)
  const [nowMs, sn] = useState(now0)
  setJobs = sj
  setNow = sn
  api = useCancel({ jobs, nowMs, ask, toast: (t, k) => toasts.push([t, k]) })
  return null
}

const job = (over: Partial<Job> & { id: string }): Job => ({ startedAt: 1, lastEventAt: 1, ...over })

function render(initial: Job[], ask = vi.fn(async () => true), now0 = 1_000_000): void {
  container = document.createElement('div')
  document.body.appendChild(container)
  root = createRoot(container)
  act(() => {
    root?.render(<Harness initial={initial} now0={now0} ask={ask} />)
  })
}

afterEach(() => {
  act(() => root?.unmount())
  container?.remove()
  root = null
  container = null
  api = null
  setJobs = null
  setNow = null
  toasts = []
  vi.unstubAllGlobals()
})

describe('useCancel', () => {
  it('🔴 接口面**只有**按钮状态，没有任何能改 job 状态的东西（中间态不伪造的结构保证）', () => {
    render([job({ id: 'j', status: 'running' })])
    expect(Object.keys(api!).sort()).toEqual(['isPending', 'isUnconfirmed', 'request'])
  })

  it('走确认框；点"继续等"（ask=false）⇒ 不发请求', async () => {
    const ask = vi.fn(async () => false)
    const f = vi.fn(async () => new Response('{"ok":true}', { status: 200 }))
    vi.stubGlobal('fetch', f)
    render([job({ id: 'j', status: 'running' })], ask)
    let sent = true
    await act(async () => {
      sent = await api!.request('j')
    })
    expect(ask).toHaveBeenCalled()
    expect(sent).toBe(false)
    expect(f, '取消确认就不该发 POST').not.toHaveBeenCalled()
  })

  it('确认 ⇒ POST /api/jobs/{id}/cancel，随后进入「取消中」', async () => {
    const f = vi.fn(async () => new Response('{"ok":true,"runId":"r","spawnedPid":1}', { status: 200 }))
    vi.stubGlobal('fetch', f)
    render([job({ id: 'j', status: 'running' })], undefined, 1_000_000)
    await act(async () => {
      await api!.request('j')
    })
    expect((f.mock.calls[0] as unknown as [string])[0]).toBe('/api/jobs/j/cancel')
    expect(api!.isPending('j'), '请求发出后按钮进"取消中"').toBe(true)
    expect(api!.isUnconfirmed('j')).toBe(false)
  })

  it('取消失败（403）⇒ 不进"取消中"（否则按钮会一直禁用，而请求根本没发出去）', async () => {
    vi.stubGlobal('fetch', vi.fn(async () => new Response('缺少写端点要求的同源凭据', { status: 403 })))
    render([job({ id: 'j', status: 'running' })])
    await act(async () => {
      await api!.request('j')
    })
    expect(api!.isPending('j')).toBe(false)
  })

  it('🔴 超过 30 秒仍无终态 ⇒ `isUnconfirmed`（按钮恢复可点、可重试）', async () => {
    vi.stubGlobal('fetch', vi.fn(async () => new Response('{"ok":true}', { status: 200 })))
    render([job({ id: 'j', status: 'running' })], undefined, 1_000_000)
    await act(async () => {
      await api!.request('j')
    })
    act(() => setNow?.(1_000_000 + CANCEL_UNCONFIRMED_MS + 1))
    expect(api!.isPending('j'), '超时后不再显示"取消中"').toBe(false)
    expect(api!.isUnconfirmed('j'), '要能区分"还在处理"和"石沉大海"').toBe(true)
  })

  it('🔴 服务端报了终态 ⇒ 立刻退出"取消中"（终态只有一个来源：服务端）', async () => {
    vi.stubGlobal('fetch', vi.fn(async () => new Response('{"ok":true}', { status: 200 })))
    render([job({ id: 'j', status: 'running' })], undefined, 1_000_000)
    await act(async () => {
      await api!.request('j')
    })
    expect(api!.isPending('j')).toBe(true)
    act(() => {
      setJobs?.([job({ id: 'j', status: 'canceled' })])
    })
    expect(api!.isPending('j')).toBe(false)
    expect(api!.isUnconfirmed('j'), '有终态了就不该再提示"未确认"').toBe(false)
  })

  it('防重：同一 job 连点两次只发一次 POST', async () => {
    const f = vi.fn(async () => {
      // 让第一次请求悬着，第二次点击落在 await 期间
      await new Promise((r) => setTimeout(r, 20))
      return new Response('{"ok":true}', { status: 200 })
    })
    vi.stubGlobal('fetch', f)
    render([job({ id: 'j', status: 'running' })])
    await act(async () => {
      const a = api!.request('j')
      const b = api!.request('j')
      await Promise.all([a, b])
    })
    expect(f).toHaveBeenCalledTimes(1)
  })

  it('🔴 失败文案带上 exitCode：命令跑到了、是它自己拒的（不是"没送到"）', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn(async () => new Response(JSON.stringify({ ok: false, error: '这个构建已经是终态了', exitCode: 1 }), { status: 409 })),
    )
    render([job({ id: 'j', status: 'running' })])
    await act(async () => {
      await api!.request('j')
    })
    const [text] = toasts[toasts.length - 1] ?? []
    expect(text, '要说明是命令自己拒的').toContain('命令跑到了')
    expect(text).toContain('退出码 1')
    expect(text).toContain('已经是终态')
  })

  it('对照：没 exitCode 的失败 ⇒ 文案不出现"命令跑到了"', async () => {
    vi.stubGlobal('fetch', vi.fn(async () => new Response('缺少写端点要求的同源凭据', { status: 403 })))
    render([job({ id: 'j', status: 'running' })])
    await act(async () => {
      await api!.request('j')
    })
    const [text] = toasts[toasts.length - 1] ?? []
    expect(text).toContain('缺少写端点要求的同源凭据')
    expect(text).not.toContain('命令跑到了')
  })

  /**
   * m14（visual-qa 复验）：30 秒无终态时**按钮恢复可点**这件事，用户看不到
   * ——他盯的不是那颗按钮。设计要求的是一条 toast。
   *
   * 🔴 下面三条各拦一种"更笨的实现"：
   * - 第一条的**正对照**（阈值之前一条都不该有）拦「请求一发出就 toast」；
   * - 第二条拦「不记账、每秒重发一条」——那种实现**最终屏幕上也是"有一条 toast"**；
   * - 第三条拦「不看终态」——上面那个收尾 effect 是异步的，中间有一帧 `requested` 还留着
   *   已经取消的 job，不排除就会在"其实已经取消了"的时候弹"未确认"。
   */
  const unconfirmedToasts = () => toasts.filter(([t]) => t.includes('未确认'))

  it('🔴 m14：跨越 30 秒 ⇒ 发一条「manager 未确认，可重试」（阈值之前一条都不发）', async () => {
    vi.stubGlobal('fetch', vi.fn(async () => new Response('{"ok":true}', { status: 200 })))
    render([job({ id: 'j', status: 'running' })], undefined, 1_000_000)
    await act(async () => {
      await api!.request('j')
    })
    act(() => setNow?.(1_000_000 + CANCEL_UNCONFIRMED_MS))
    expect(unconfirmedToasts(), '还没到阈值就说"未确认"是在编造事实').toHaveLength(0)

    act(() => setNow?.(1_000_000 + CANCEL_UNCONFIRMED_MS + 1))
    expect(unconfirmedToasts(), '按钮恢复可点了，但用户看不见——必须有 toast').toHaveLength(1)
    expect(unconfirmedToasts()[0][0]).toBe('manager 未确认，可重试')
  })

  it('🔴 m14：之后每秒重算**不再重发**（不记账的实现会每秒闪一条）', async () => {
    vi.stubGlobal('fetch', vi.fn(async () => new Response('{"ok":true}', { status: 200 })))
    render([job({ id: 'j', status: 'running' })], undefined, 1_000_000)
    await act(async () => {
      await api!.request('j')
    })
    const t0 = 1_000_000 + CANCEL_UNCONFIRMED_MS + 1
    act(() => setNow?.(t0))
    // 外壳的 useNow 每秒推一次：跨过阈值之后还会继续推很多次
    for (const d of [1, 2, 3, 4]) act(() => setNow?.(t0 + d * 1000))
    expect(unconfirmedToasts(), '只该在那一次跨越时发').toHaveLength(1)
  })

  it('🔴 m14：同期拿到终态 ⇒ 一条都不发（不许在"其实已经取消了"时弹未确认）', async () => {
    vi.stubGlobal('fetch', vi.fn(async () => new Response('{"ok":true}', { status: 200 })))
    render([job({ id: 'j', status: 'running' })], undefined, 1_000_000)
    await act(async () => {
      await api!.request('j')
    })
    // 同一次 act 里同时推时钟和终态：这一帧 `requested` 里还留着 j（收尾 effect 尚未提交）
    act(() => {
      setJobs?.([job({ id: 'j', status: 'canceled' })])
      setNow?.(1_000_000 + CANCEL_UNCONFIRMED_MS + 1)
    })
    expect(unconfirmedToasts()).toHaveLength(0)
    expect(api!.isUnconfirmed('j')).toBe(false)
  })
})
