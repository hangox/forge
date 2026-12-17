import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, describe, expect, it, vi } from 'vitest'
import {
  BACKOFF_MAX_MS,
  BACKOFF_START_MS,
  CONNECTED_POLL_MS,
  backoffDelayMs,
  useConnection,
} from './useConnection'

/**
 * `useConnection`（设计稿 §5.2 的「与本机 forge 断开」判据）。
 *
 * 判据分两层：
 * - **曲线**（纯函数，逐格钉死）：1s → 2s → 4s → 8s → 15s 封顶。这条曲线是本轮
 *   唯一"可以被写错而不被发现"的东西（多一个 8s、少一个 15s，界面完全看不出来）。
 * - **接线**（挂在真组件上、假计时器推进）：探活失败 ⇒ `connected=false`；
 *   恢复 ⇒ 回到 `true`；卸载 ⇒ **不再探活**。
 */

;(globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT: boolean }).IS_REACT_ACT_ENVIRONMENT = true

let container: HTMLDivElement | null = null
let root: Root | null = null

afterEach(() => {
  act(() => root?.unmount())
  container?.remove()
  root = null
  container = null
  vi.unstubAllGlobals()
  vi.useRealTimers()
})

/** 把 hook 的状态渲染进 DOM（同 `Sidebar.test.tsx` 的探针手法）。 */
function Probe(): React.ReactElement {
  const c = useConnection()
  return (
    <span id="probe">
      {`${String(c.connected)}|${c.failures}|${c.nextProbeMs}`}
    </span>
  )
}

function renderProbe(): void {
  container = document.createElement('div')
  document.body.appendChild(container)
  root = createRoot(container)
  act(() => {
    root?.render(<Probe />)
  })
}

const probeText = (): string => document.getElementById('probe')?.textContent ?? ''

/** 探测一次并让 Promise 微任务跑完（假计时器下 `advanceTimersByTimeAsync` 会一起处理）。 */
async function tick(ms: number): Promise<void> {
  await act(async () => {
    await vi.advanceTimersByTimeAsync(ms)
  })
}

describe('退避曲线（纯函数）', () => {
  it('未失败 ⇒ 平频探测；连续失败 ⇒ 1s/2s/4s/8s/15s 且 15s 封顶', () => {
    expect(backoffDelayMs(0)).toBe(CONNECTED_POLL_MS)
    expect(BACKOFF_START_MS, '设计稿写的是 1s 起').toBe(1000)
    expect([1, 2, 3, 4, 5].map(backoffDelayMs)).toEqual([1000, 2000, 4000, 8000, 15000])
    // 封顶之后一直是 15s（不是继续翻倍到 32s/64s——那会让"它回来了"要等一分钟才被发现）。
    expect([6, 7, 20].map(backoffDelayMs)).toEqual([BACKOFF_MAX_MS, BACKOFF_MAX_MS, BACKOFF_MAX_MS])
  })
})

describe('接线', () => {
  it('第一次探测还没回来之前是 `null`（"还不知道" ≠ "断了"）', () => {
    vi.useFakeTimers()
    vi.stubGlobal('fetch', vi.fn(() => new Promise(() => {})))
    renderProbe()
    expect(probeText().split('|')[0]).toBe('null')
  })

  it('🔴 探活失败 ⇒ connected=false，且下一次探测按退避拉开', async () => {
    vi.useFakeTimers()
    vi.stubGlobal('fetch', vi.fn(async () => new Response('', { status: 503 })))
    renderProbe()
    await tick(0)
    expect(probeText(), '格式：connected|failures|nextProbeMs').toBe('false|1|1000')
    await tick(1000)
    expect(probeText()).toBe('false|2|2000')
    await tick(2000)
    expect(probeText()).toBe('false|3|4000')
  })

  it('🔴 恢复之后 connected 回到 true，并回到平频探测', async () => {
    vi.useFakeTimers()
    let down = true
    vi.stubGlobal(
      'fetch',
      vi.fn(async () => (down ? new Response('', { status: 503 }) : new Response('{"ok":true}', { status: 200 }))),
    )
    renderProbe()
    await tick(0)
    expect(probeText()).toBe('false|1|1000')
    down = false
    await tick(1000) // 退避到点，这一次成功
    expect(probeText(), '连上之后 failures 归零、间隔回到 5s').toBe(`true|0|${CONNECTED_POLL_MS}`)
  })

  it('🔴 卸载之后不再探活（`setTimeout` 链不会自己停）', async () => {
    vi.useFakeTimers()
    const f = vi.fn(async () => new Response('', { status: 503 }))
    vi.stubGlobal('fetch', f)
    renderProbe()
    await tick(0)
    const before = f.mock.calls.length
    act(() => root?.unmount())
    root = null
    await tick(60_000)
    expect(f.mock.calls.length, '卸载后还在探活 ⇒ 关掉标签页也留着一条定时链').toBe(before)
  })
})
