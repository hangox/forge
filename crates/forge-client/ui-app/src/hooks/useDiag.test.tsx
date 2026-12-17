import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { useDiag, type Diag } from './useDiag'

/**
 * `useDiag` 的两条**空间维度**判据——这两条原来是 Rust 侧的
 * `page_diag_lazy_parsing_memory_guard`（断言"渲染一屏后已解析项数必须 < 200"），
 * 迁移时守的是同一个性质：**惰性解析 + 有界窗口**。
 *
 * 🔴 为什么非要在这里测：78k 行的事件流一次性 `JSON.parse` 会把内存和主线程一起打爆
 * （用户实测弹过「页面无响应」）。而"能渲染完"和"不卡"在只断言渲染结果的测试里长得一样
 * ——必须直接量**解析了多少项**。
 */

;(globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT: boolean }).IS_REACT_ACT_ENVIRONMENT = true

/** jsdom 没有 EventSource；这里只要它不炸（尾随流的增量不在本文件的判据里）。 */
class FakeEventSource {
  static last: FakeEventSource | null = null
  url: string
  closed = false
  constructor(url: string) {
    this.url = url
    FakeEventSource.last = this
  }
  addEventListener(): void {}
  close(): void {
    this.closed = true
  }
}

let container: HTMLDivElement | null = null
let root: Root | null = null
let lastApi: Diag | null = null

function Harness({ jobId, active }: { jobId: string | null; active: boolean }) {
  const diag = useDiag(jobId, active)
  lastApi = diag
  return null
}

afterEach(() => {
  act(() => root?.unmount())
  container?.remove()
  root = null
  container = null
  lastApi = null
  FakeEventSource.last = null
  vi.unstubAllGlobals()
})

/** 造 N 行事件：前 3 条是**同一个**业务事件（重复），其余是 seq 各异的 log 行。 */
function fakeEventsNdjson(n: number): string {
  const lines: string[] = []
  for (let i = 0; i < 3; i++) {
    lines.push(JSON.stringify({ localSeq: i, recvAtMs: 1, invocationId: 'sess_a', event: { event: 'sync_completed', jobId: 'job_a', seq: 7, files: 2 } }))
  }
  for (let i = 3; i < n; i++) {
    lines.push(JSON.stringify({ localSeq: i, recvAtMs: 1, invocationId: 'sess_a', event: { event: 'log', jobId: 'job_a', seq: i, line: `LINE ${i}` } }))
  }
  return lines.join('\n') + '\n'
}

async function mountDiag(n: number): Promise<Diag> {
  vi.stubGlobal('EventSource', FakeEventSource)
  vi.stubGlobal(
    'fetch',
    vi.fn(async () => new Response(fakeEventsNdjson(n), { status: 200 })),
  )
  container = document.createElement('div')
  document.body.appendChild(container)
  root = createRoot(container)
  act(() => root?.render(<Harness jobId="job_a" active={true} />))
  await act(async () => {
    await new Promise((r) => setTimeout(r, 40))
  })
  return lastApi as Diag
}

describe('useDiag', () => {
  it('🔴 全量拉回来后**一行都不解析**（惰性），解析只发生在 parseRow 被调用时', async () => {
    const N = 5000
    const diag = await mountDiag(N)
    expect(diag.state).toBe('ready')
    expect(diag.raw.length).toBe(N)
    // 关键判据：此刻已解析项数必须是 0，而不是 N。
    const parsedCount = () => diag.parsed.filter((x) => x !== undefined).length
    expect(parsedCount()).toBe(0)
    // 只看两行（模拟可视窗口只碰到两行）⇒ 只解析两行。
    expect(diag.parseRow(0)?.event.event).toBe('sync_completed')
    expect(diag.parseRow(1)?.event.event).toBe('sync_completed')
    expect(parsedCount()).toBe(2)
    // 重复访问命中缓存，不再增加解析项数。
    diag.parseRow(0)
    expect(parsedCount()).toBe(2)
    // 解析缓存与原始行**逐项对齐**（虚拟滚动靠下标索引它）。
    expect(diag.parsed.length).toBe(N)
  })

  it('无法解析的行返回 null（不抛、不静默当成空对象）', async () => {
    vi.stubGlobal('EventSource', FakeEventSource)
    vi.stubGlobal('fetch', vi.fn(async () => new Response('not json\n{"localSeq":1,"recvAtMs":1,"invocationId":"s","event":{"event":"log"}}\n', { status: 200 })))
    container = document.createElement('div')
    document.body.appendChild(container)
    root = createRoot(container)
    act(() => root?.render(<Harness jobId="job_a" active={true} />))
    await act(async () => {
      await new Promise((r) => setTimeout(r, 40))
    })
    const diag = lastApi as Diag
    expect(diag.parseRow(0)).toBeNull()
    expect(diag.parseRow(1)?.event.event).toBe('log')
  })

  it('重复标记：key = invocationId|类型|jobId|seq —— log 行 seq 各异永不计为重复', async () => {
    const diag = await mountDiag(30)
    // 后台分块扫描是 setTimeout(0) 起的，等它跑完。
    await act(async () => {
      await new Promise((r) => setTimeout(r, 50))
    })
    // 前 3 条是同一业务事件 ⇒ 后两条被标重复；29 条 log 行 seq 各异 ⇒ 一条都不标。
    expect(diag.dupCount).toBe(2)
    expect(diag.dup[0]).toBeUndefined()
    expect(diag.dup[1]).toBe(1)
    expect(diag.dup[2]).toBe(1)
    expect(diag.dup[3]).toBeUndefined()
    expect(diag.scanning).toBe(false)
  })

  /**
   * 🔴 **deselect 之后 `diagState` 必须回到 `idle`**（原 `page_job_query_compat_and_deselect_invariant`
   * B 组第 3 条：`diagState === 'idle'`）。`useDiag` 的 reset effect 里有实现，但这条**零覆盖**了
   * 一阵子——注意它与「`active=false` 从没加载过」是**两条不同的路径**：那条测的是"没加载过所以
   * 是 idle"，这条测的是"**加载完成过**、然后被换 job 清回 idle"。后者的失效形态是
   * 「回到列表后诊断页还挂着上一个 job 的事件流」，看起来像数据错乱。
   */
  it('🔴 加载完成后换 job（含变成 null = deselect）⇒ state 回到 idle 且数据清空', async () => {
    const diag = await mountDiag(20)
    expect(diag.state).toBe('ready')
    expect(diag.raw.length).toBe(20)

    // jobId 变 null：模拟"回到列表 / 取消选中"
    act(() => root?.render(<Harness jobId={null} active={true} />))
    await act(async () => {
      await new Promise((r) => setTimeout(r, 30))
    })
    const after = lastApi as Diag
    expect(after.state).toBe('idle')
    expect(after.raw.length).toBe(0)
    expect(after.dupCount).toBe(0)
    expect(after.scanning).toBe(false)
  })

  it('未激活时**不加载**（懒加载：打开诊断页才拉全量）', async () => {
    const fetchMock = vi.fn(async () => new Response('{}\n', { status: 200 }))
    vi.stubGlobal('EventSource', FakeEventSource)
    vi.stubGlobal('fetch', fetchMock)
    container = document.createElement('div')
    document.body.appendChild(container)
    root = createRoot(container)
    act(() => root?.render(<Harness jobId="job_a" active={false} />))
    await act(async () => {
      await new Promise((r) => setTimeout(r, 40))
    })
    expect((lastApi as Diag).state).toBe('idle')
    expect(fetchMock).not.toHaveBeenCalled()
  })

  /**
   * 🔴 **世代守卫**：换 job 之后，旧 job **晚到**的 fetch 必须被丢弃。
   *
   * 这条是原 Rust 测试 `page_job_query_compat_and_deselect_invariant` 后半段
   * （deselect 不变量：换 job 要作废跨 job 的 in-flight 请求）的等价物。
   * 语义现在由 `useDiag` 的 `genRef` 承担，但"它真的丢了晚到响应"这件事**必须被测**——
   * 否则守卫退化成"注释里说了有"（这正是原判据要防的：请求晚到时把新 job 的视图覆盖掉，
   * 而现象是"诊断页显示的是上一个 job 的事件流"，看起来像数据错乱而不是竞态）。
   */
  it('🔴 换 job 后，旧 job 晚到的 fetch 被丢弃（不覆盖新 job 的数据）', async () => {
    const ndjson = (job: string, n: number) =>
      Array.from({ length: n }, (_, i) => JSON.stringify({ localSeq: i, recvAtMs: 1, invocationId: 's', event: { event: 'log', jobId: job, seq: i } })).join('\n') + '\n'

    let resolveA: ((r: Response) => void) | null = null
    vi.stubGlobal('EventSource', FakeEventSource)
    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: RequestInfo | URL) => {
        const url = String(input)
        if (url.includes('job_a')) {
          return new Promise<Response>((r) => {
            resolveA = r
          })
        }
        return new Response(ndjson('job_b', 5), { status: 200 })
      }),
    )
    container = document.createElement('div')
    document.body.appendChild(container)
    root = createRoot(container)

    // ① 先进 job_a（它的响应挂着不回来）
    act(() => root?.render(<Harness jobId="job_a" active={true} />))
    await act(async () => {
      await new Promise((r) => setTimeout(r, 30))
    })
    expect((lastApi as Diag).state).toBe('loading')

    // ② 切到 job_b：重置 + 重新加载
    act(() => root?.render(<Harness jobId="job_b" active={true} />))
    await act(async () => {
      await new Promise((r) => setTimeout(r, 30))
    })
    const diagB = lastApi as Diag
    expect(diagB.state).toBe('ready')
    expect(diagB.raw.length).toBe(5)

    // ③ job_a 的响应现在才回来 —— 必须被丢弃
    act(() => {
      resolveA?.(new Response(ndjson('job_a', 999), { status: 200 }))
    })
    await act(async () => {
      await new Promise((r) => setTimeout(r, 30))
    })
    expect((lastApi as Diag).raw.length, '晚到的 job_a 数据不得覆盖 job_b').toBe(5)
  })

  /**
   * 🔴 **`seen` 表必须跨全量行保留**（只有换 job 才释放）：分块扫描的每一 tick 之间
   * 不能重置它，否则"分处两个扫描块里的同一条重复"就会被漏掉——而漏掉的形态是
   * "重复数少了一点"，看不出是缺陷。
   * 这里把两条重复刻意放在**跨越 4000 行分块边界**的位置上。
   */
  it('🔴 跨扫描分块的重复仍被标记（seen 表不按分块重置）', async () => {
    const dupKey = { event: 'sync_completed', jobId: 'job_a', seq: 42, files: 2 }
    const lines: string[] = []
    lines.push(JSON.stringify({ localSeq: 0, recvAtMs: 1, invocationId: 'sess_a', event: dupKey }))
    for (let i = 1; i <= 4100; i++) {
      lines.push(JSON.stringify({ localSeq: i, recvAtMs: 1, invocationId: 'sess_a', event: { event: 'log', jobId: 'job_a', seq: i } }))
    }
    // 第 4101 行落在**第二个 4000 行的分块**里，key 与第 0 行完全相同
    lines.push(JSON.stringify({ localSeq: 4101, recvAtMs: 1, invocationId: 'sess_a', event: dupKey }))

    vi.stubGlobal('EventSource', FakeEventSource)
    vi.stubGlobal('fetch', vi.fn(async () => new Response(lines.join('\n') + '\n', { status: 200 })))
    container = document.createElement('div')
    document.body.appendChild(container)
    root = createRoot(container)
    act(() => root?.render(<Harness jobId="job_a" active={true} />))
    await act(async () => {
      await new Promise((r) => setTimeout(r, 40))
    })
    // 分块扫描是 setTimeout(0) 一次 4000 行，4102 行要跑两 tick。
    await act(async () => {
      await new Promise((r) => setTimeout(r, 120))
    })
    const diag = lastApi as Diag
    expect(diag.raw.length).toBe(4102)
    expect(diag.scanning, '分块扫描应当已经跑完').toBe(false)
    expect(diag.dup[0], '第一处不该被标为重复（它是第一次出现）').toBeUndefined()
    expect(diag.dup[4101], '第二处（跨分块）必须被标为重复').toBe(1)
    expect(diag.dupCount).toBe(1)
  })
})
