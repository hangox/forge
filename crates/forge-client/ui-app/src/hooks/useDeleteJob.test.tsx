import { useState, act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { useDeleteJob } from './useDeleteJob'
import type { Job } from '@/lib/types'
import type { ConfirmOptions, ToastOptions } from '@/components/Feedback'

/**
 * `useDeleteJob`：单条删除的完整交互（确认 → DELETE → 乐观移除 → 撤销 toast → restore）。
 *
 * ⚠️ 关键行为都在这里钉住：
 * - 取消确认框 = 不发任何请求（`deleteJob` 一次都不该被调）；
 * - 失败要把 `deletedIds` 摘回来（不能让界面显示"已删"而服务端其实没删掉）；
 * - 撤销 toast 的 `onAction` 真的调 `restore`，成功后从 `deletedIds` 摘掉；
 * - **陈旧标记自纠正**：`deletedIds` 里的 id 后来又出现在 `jobs`（哪怕不是走这个 hook 的
 *   撤销）里时，必须自动摘掉——否则一条已经真实恢复的记录会被一条本地陈旧标记永远藏起来。
 */

;(globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT: boolean }).IS_REACT_ACT_ENVIRONMENT = true

let container: HTMLDivElement | null = null
let root: Root | null = null
let api: ReturnType<typeof useDeleteJob> | null = null
let setJobs: ((j: Job[]) => void) | null = null
const toasts: Array<{ text: string; kind?: string; opts?: ToastOptions }> = []
const refreshJobs = vi.fn()

function Harness({
  initial,
  ask,
  undoable,
}: {
  initial: Job[]
  ask: Parameters<typeof useDeleteJob>[0]['ask']
  undoable?: boolean
}) {
  const [jobs, sj] = useState(initial)
  setJobs = sj
  api = useDeleteJob({
    jobs,
    ask,
    toast: (text, kind, opts) => toasts.push({ text, kind, opts }),
    refreshJobs,
    undoable,
  })
  return null
}

const job = (over: Partial<Job> & { id: string }): Job => ({ startedAt: 1, lastEventAt: 1, ...over })

function render(
  initial: Job[],
  // 显式标注成 hook 要的那个类型（不能靠 `vi.fn` 推断）：推断出来的是
  // `Mock<() => Promise<boolean>>`，本文件里那些"要读 opts"的用例就传不进去了。
  ask: Parameters<typeof useDeleteJob>[0]['ask'] = vi.fn(async () => true),
  undoable?: boolean,
): void {
  container = document.createElement('div')
  document.body.appendChild(container)
  root = createRoot(container)
  act(() => {
    root?.render(<Harness initial={initial} ask={ask} undoable={undoable} />)
  })
}

afterEach(() => {
  act(() => root?.unmount())
  container?.remove()
  root = null
  container = null
  api = null
  setJobs = null
  toasts.length = 0
  refreshJobs.mockClear()
  vi.unstubAllGlobals()
})

describe('useDeleteJob', () => {
  it('取消确认框：不发任何请求，deletedIds 不变', async () => {
    const f = vi.fn(async () => new Response('{"ok":true}', { status: 200 }))
    vi.stubGlobal('fetch', f)
    render([job({ id: 'j1' })], vi.fn(async () => false))
    await act(async () => {
      await api!.confirmAndDelete(job({ id: 'j1' }))
    })
    expect(f).not.toHaveBeenCalled()
    expect(api!.deletedIds.has('j1')).toBe(false)
  })

  it('确认删除成功：DELETE 打到正确路径，乐观标记保留，toast 带撤销动作，refreshJobs 被调', async () => {
    const f = vi.fn(async (_url: string, _init?: RequestInit) => new Response('{"ok":true}', { status: 200 }))
    vi.stubGlobal('fetch', f)
    render([job({ id: 'j1' })])
    await act(async () => {
      await api!.confirmAndDelete(job({ id: 'j1', command: ['echo', 'x'] }))
    })
    expect(f).toHaveBeenCalledTimes(1)
    const [url, init] = f.mock.calls[0] as [string, RequestInit]
    expect(url).toBe('/api/jobs/j1')
    expect(init.method).toBe('DELETE')
    expect(api!.deletedIds.has('j1')).toBe(true)
    expect(refreshJobs).toHaveBeenCalledTimes(1)
    const last = toasts.at(-1)
    expect(last?.opts?.actionLabel).toBe('撤销')
    expect(typeof last?.opts?.onAction).toBe('function')
  })

  it('删除失败：deletedIds 摘回来，报错 toast，不调 refreshJobs', async () => {
    vi.stubGlobal('fetch', vi.fn(async () => new Response('{"ok":false,"error":"这条记录还在进行中"}', { status: 409 })))
    render([job({ id: 'j1' })])
    await act(async () => {
      await api!.confirmAndDelete(job({ id: 'j1' }))
    })
    expect(api!.deletedIds.has('j1')).toBe(false)
    expect(refreshJobs).not.toHaveBeenCalled()
    expect(toasts.at(-1)?.kind).toBe('error')
    expect(toasts.at(-1)?.text).toContain('这条记录还在进行中')
  })

  it('点击撤销：调用 restore，成功后从 deletedIds 摘掉并再次 refreshJobs', async () => {
    const f = vi.fn(async (url: string) => {
      if (String(url).endsWith('/restore')) return new Response('{"ok":true}', { status: 200 })
      return new Response('{"ok":true}', { status: 200 })
    })
    vi.stubGlobal('fetch', f)
    render([job({ id: 'j1' })])
    await act(async () => {
      await api!.confirmAndDelete(job({ id: 'j1' }))
    })
    expect(api!.deletedIds.has('j1')).toBe(true)
    const onAction = toasts.at(-1)?.opts?.onAction
    await act(async () => {
      onAction?.()
      await Promise.resolve()
      await Promise.resolve()
    })
    expect(f).toHaveBeenLastCalledWith('/api/jobs/j1/restore', expect.objectContaining({ method: 'POST' }))
    expect(api!.deletedIds.has('j1')).toBe(false)
    expect(refreshJobs).toHaveBeenCalledTimes(2) // 删除一次 + 撤销一次
  })

  it('陈旧标记自纠正：deletedIds 里的 id 若重新出现在 jobs 里（不经过这个 hook 的撤销），会自动摘掉', async () => {
    vi.stubGlobal('fetch', vi.fn(async () => new Response('{"ok":true}', { status: 200 })))
    render([job({ id: 'j1' })])
    await act(async () => {
      await api!.confirmAndDelete(job({ id: 'j1' }))
    })
    expect(api!.deletedIds.has('j1')).toBe(true)
    // 模拟"别的标签页 / CLI 独立还原了它"：下一次轮询 jobs 里又出现了 j1。
    act(() => {
      setJobs!([job({ id: 'j1' })])
    })
    expect(api!.deletedIds.has('j1')).toBe(false)
  })

  /**
   * 🔴 `undoable: false`（移动端）：**两处文案必须由同一个判据管住**。
   *
   * 这条钉的是 qa 2026-09-15 实测到的缺陷：当时移动端只在**自己那一层**写了个 `deleteToast`
   * 适配器把 toast 换成真话，而确认框正文是从这个 hook 里直出的 ⇒ **正文照旧承诺
   * 「10 秒内可撤销」**，而删除后 toast 上可点的「撤销」数全程为 0
   * ⇒ 用户去找一个不存在的按钮（§㉞：不是不说话，是说了但说错了）。
   *
   * 判据**两头都要钉**：既要说出**真有的**那条路（回收站），也要**不含**那句假承诺
   * ——只钉前者的话，"两句都写上去"的实现照样能过（§㊸）。
   */
  it('undoable=false：确认框不承诺 10 秒、toast 也不带撤销动作，两处都只说回收站那条路', async () => {
    vi.stubGlobal('fetch', vi.fn(async () => new Response('{"ok":true}', { status: 200 })))
    const asked: ConfirmOptions[] = []
    render(
      [job({ id: 'j1' })],
      async (opts) => {
        asked.push(opts)
        return true
      },
      false,
    )
    await act(async () => {
      await api!.confirmAndDelete(job({ id: 'j1', command: ['echo', 'x'], cwd: '/ws/a' }))
    })

    expect(asked).toHaveLength(1)
    expect(asked[0].message, '必须说清真的能走的那条路').toContain('之后仍能在回收站里手动还原')
    expect(asked[0].message, '不许承诺一个给不出的入口').not.toContain('10 秒内可撤销')

    const last = toasts.at(-1)
    expect(last?.text).toBe('已删除，可在回收站里还原')
    // 给不出的动作不许传下去——传了也没有任何东西会渲染它（那是"静默失效"的形状）。
    expect(last?.opts?.actionLabel, '不该带撤销动作').toBeUndefined()
    expect(last?.opts?.onAction).toBeUndefined()
  })

  /**
   * 反方向：默认（PC）**必须仍然**承诺那 10 秒、且带可点的撤销。
   * 缺了它，上面那条在"把两处都改成回收站文案"的错误实现下同样成立（§㊸ 的反证）。
   */
  it('默认 undoable=true：确认框仍承诺 10 秒撤销窗口（PC 那条路没被误伤）', async () => {
    vi.stubGlobal('fetch', vi.fn(async () => new Response('{"ok":true}', { status: 200 })))
    const asked: ConfirmOptions[] = []
    render([job({ id: 'j1' })], async (opts) => {
      asked.push(opts)
      return true
    })
    await act(async () => {
      await api!.confirmAndDelete(job({ id: 'j1', command: ['echo', 'x'], cwd: '/ws/a' }))
    })
    expect(asked[0].message).toContain('10 秒内可撤销')
    expect(toasts.at(-1)?.opts?.actionLabel).toBe('撤销')
  })
})
