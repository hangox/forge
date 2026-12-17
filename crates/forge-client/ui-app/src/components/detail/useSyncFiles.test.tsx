import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { useSyncFiles, type SyncFilesResult } from './useSyncFiles'

/**
 * `useSyncFiles` 的五个状态 + 世代守卫。
 *
 * 🔴 **这个文件补的是一个真实覆盖空白**（reviewer-web 2026-09-12 发现）：这个 hook 有
 * `idle / loading / ready / absent / error` 五个状态，而全仓测试只覆盖了 `ready`
 * ——其余三个（loading/absent/error）**一条断言都没有**。它们不是装饰：
 * - `absent`（404）与"清单是空的"是**两件不同的事**（服务端语义，见 `ui/mod.rs` 的
 *   `job_sync_files`），文案也不同；
 * - `loading` 与 `error` 在设计上要能被区分（一个说"正在读取"、一个说"读取失败"）。
 * 三者在界面上都长得像"这张卡没什么可显示"，所以**只有断言能把它们分开**。
 */

;(globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT: boolean }).IS_REACT_ACT_ENVIRONMENT = true

let container: HTMLDivElement | null = null
let root: Root | null = null
/** 探针：把 hook 的返回值摊到模块级变量上，供断言读。 */
let latest: SyncFilesResult | null = null

function Probe({ jobId }: { jobId: string | null }) {
  latest = useSyncFiles(jobId)
  return null
}

function mount(jobId: string | null): void {
  container = document.createElement('div')
  document.body.appendChild(container)
  root = createRoot(container)
  act(() => {
    root?.render(<Probe jobId={jobId} />)
  })
}

function switchTo(jobId: string | null): void {
  act(() => {
    root?.render(<Probe jobId={jobId} />)
  })
}

async function flush(ms = 20): Promise<void> {
  await act(async () => {
    await new Promise((r) => setTimeout(r, ms))
  })
}

function jsonResponse(body: unknown, status = 200): Response {
  return new Response(JSON.stringify(body), { status, headers: { 'content-type': 'application/json' } })
}

afterEach(() => {
  act(() => root?.unmount())
  container?.remove()
  root = null
  container = null
  latest = null
  vi.unstubAllGlobals()
})

describe('useSyncFiles：五个状态各自可辨', () => {
  it('`jobId` 为空 ⇒ idle，且**不发请求**', async () => {
    const fetchMock = vi.fn(async (_u: RequestInfo | URL) => jsonResponse({ entries: [] }))
    vi.stubGlobal('fetch', fetchMock)
    mount(null)
    await flush(5)
    expect(latest?.state).toBe('idle')
    expect(latest?.manifest).toBeNull()
    expect(fetchMock, '没有 job 就不该发请求').not.toHaveBeenCalled()
  })

  it('请求挂着 ⇒ loading（不是"什么都不显示"）', async () => {
    // 永不 resolve：模拟慢盘 / 大清单
    vi.stubGlobal('fetch', vi.fn(() => new Promise<Response>(() => {})))
    mount('job_a')
    await flush(10)
    expect(latest?.state).toBe('loading')
    expect(latest?.manifest).toBeNull()
  })

  it('200 ⇒ ready，并把清单带出来', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn(async (_u: RequestInfo | URL) =>
        jsonResponse({ entries: [{ path: 'a.kt', op: 'M', bytes: 12 }], added: 0, modified: 1, deleted: 0 }),
      ),
    )
    mount('job_a')
    await flush()
    expect(latest?.state).toBe('ready')
    expect(latest?.manifest?.entries?.[0]?.path).toBe('a.kt')
  })

  it('🔴 404 ⇒ absent（"没有清单"），与"清单是空的"分开', async () => {
    vi.stubGlobal('fetch', vi.fn(async (_u: RequestInfo | URL) => new Response('这次构建没有同步清单', { status: 404 })))
    mount('job_a')
    await flush()
    expect(latest?.state).toBe('absent')
    expect(latest?.manifest).toBeNull()
  })

  it('🔴 404 与"空清单"不是同一态：空 entries 的 200 是 `ready`', async () => {
    vi.stubGlobal('fetch', vi.fn(async (_u: RequestInfo | URL) => jsonResponse({ entries: [], truncated: false })))
    mount('job_a')
    await flush()
    expect(latest?.state, '拿到了清单、只是没有条目').toBe('ready')
    expect(latest?.manifest?.entries).toEqual([])
  })

  it('500 ⇒ error（不是 absent，也不是 loading）', async () => {
    vi.stubGlobal('fetch', vi.fn(async (_u: RequestInfo | URL) => new Response('boom', { status: 500 })))
    mount('job_a')
    await flush()
    expect(latest?.state).toBe('error')
  })
})

describe('useSyncFiles：世代守卫（切 job 时旧响应不许覆盖新 job）', () => {
  it('🔴 A 的响应晚于 B 到达 ⇒ 只能看到 B 的清单', async () => {
    const pending = new Map<string, (r: Response) => void>()
    vi.stubGlobal(
      'fetch',
      vi.fn(
        (u: RequestInfo | URL) =>
          new Promise<Response>((resolve) => {
            pending.set(String(u).includes('job_a') ? 'a' : 'b', resolve)
          }),
      ),
    )
    mount('job_a')
    await flush(5)
    switchTo('job_b')
    await flush(5)
    // 先让 B 到，再让 A 到（顺序反着来才是"晚到"）
    act(() => pending.get('b')?.(jsonResponse({ entries: [{ path: 'B.kt', op: 'A', bytes: 1 }] })))
    await flush(5)
    act(() => pending.get('a')?.(jsonResponse({ entries: [{ path: 'A.kt', op: 'A', bytes: 1 }] })))
    await flush(5)
    expect(latest?.state).toBe('ready')
    expect(latest?.manifest?.entries?.[0]?.path, 'A 的旧响应把 B 覆盖了').toBe('B.kt')
  })
})
