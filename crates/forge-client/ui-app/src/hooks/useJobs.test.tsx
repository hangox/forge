import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { useJobs } from './useJobs'

/**
 * `useJobs` 的**后台轮询**（visual-qa B6，blocker）。
 *
 * 🔴 为什么这条值钱：`refetchIntervalInBackground` 默认是 `false`，而本页有一条
 * **只在后台才发生**的事情——完成通知（`useNotify` 只在 `document.hidden` 时发，
 * 它靠这个 3 秒轮询发现"构建到终态了"）。少了那个选项，通知功能在它**唯一**起作用的
 * 场景下是死的，而界面、类型、其它测试全都正常。
 *
 * ⚠️ 这条测试必须真的把页面标成不可见（`document.hidden` + `visibilitychange`）——
 * react-query 判定"在后台"看的是浏览器可见性，不是计时器停没停（jsdom 里计时器照常跑，
 * 所以**不切可见性的话，缺选项的实现也能通过**）。
 */

;(globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT: boolean }).IS_REACT_ACT_ENVIRONMENT = true

let container: HTMLDivElement | null = null
let root: Root | null = null

/** 把 `document.hidden` 钉成指定值（jsdom 里它是只读的 getter）。 */
function setHidden(hidden: boolean): void {
  Object.defineProperty(document, 'hidden', { configurable: true, get: () => hidden })
  Object.defineProperty(document, 'visibilityState', { configurable: true, get: () => (hidden ? 'hidden' : 'visible') })
  document.dispatchEvent(new Event('visibilitychange'))
}

beforeEach(() => {
  vi.useFakeTimers()
})

afterEach(() => {
  act(() => root?.unmount())
  container?.remove()
  root = null
  container = null
  vi.unstubAllGlobals()
  vi.useRealTimers()
  // 复原 jsdom 的默认可见性
  Object.defineProperty(document, 'hidden', { configurable: true, get: () => false })
  Object.defineProperty(document, 'visibilityState', { configurable: true, get: () => 'visible' })
})

function renderJobsProbe(): void {
  function Probe(): React.ReactElement {
    const { jobs } = useJobs()
    return <span id="n">{jobs.length}</span>
  }
  container = document.createElement('div')
  document.body.appendChild(container)
  root = createRoot(container)
  const qc = new QueryClient({ defaultOptions: { queries: { retry: false } } })
  act(() => {
    root?.render(
      <QueryClientProvider client={qc}>
        <Probe />
      </QueryClientProvider>,
    )
  })
}

describe('useJobs 的后台轮询（B6）', () => {
  it('🔴 页面不可见时**仍然**按 3 秒轮询（通知只在这个场景下才会发）', async () => {
    const calls: string[] = []
    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: RequestInfo | URL) => {
        calls.push(String(input))
        return new Response(JSON.stringify({ jobs: [] }), { status: 200 })
      }),
    )
    await act(async () => {
      setHidden(true) // 一上来就是后台（等价于"用户在别的标签页"）
      renderJobsProbe()
    })
    await act(async () => {
      await vi.advanceTimersByTimeAsync(0)
    })
    const afterMount = calls.filter((u) => u === '/api/jobs').length
    await act(async () => {
      await vi.advanceTimersByTimeAsync(9500) // 三个轮询周期有余
    })
    const after9s = calls.filter((u) => u === '/api/jobs').length
    expect(afterMount, '前置：挂载时至少要拉一次').toBeGreaterThanOrEqual(1)
    expect(after9s - afterMount, '不可见时 9 秒内至少还要有 2 次轮询（缺 refetchIntervalInBackground 时是 0 次）').toBeGreaterThanOrEqual(2)
  })

  it('正对照：可见时同样是 3 秒一次（证明上一条不是"探针在数别的东西"）', async () => {
    const calls: string[] = []
    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: RequestInfo | URL) => {
        calls.push(String(input))
        return new Response(JSON.stringify({ jobs: [] }), { status: 200 })
      }),
    )
    await act(async () => {
      setHidden(false)
      renderJobsProbe()
    })
    await act(async () => {
      await vi.advanceTimersByTimeAsync(0)
    })
    const afterMount = calls.filter((u) => u === '/api/jobs').length
    await act(async () => {
      await vi.advanceTimersByTimeAsync(9500)
    })
    expect(calls.filter((u) => u === '/api/jobs').length - afterMount).toBeGreaterThanOrEqual(2)
  })
})
