import { act, useEffect } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, describe, expect, it } from 'vitest'
import { useJobLog, type JobLog } from './useJobLog'

/**
 * `useJobLog` 的 **React 装配**回归——纯逻辑（攒批/上限/裁剪）在 `lib/log-buffer.test.ts`
 * 里测，这里只测 hook 的接线。
 *
 * 🔴 本文件存在的唯一理由是第一条用例（**子先父后**）。那个缺陷现场：
 *
 *   App（父）        → useJobLog 的「jobId 变化就 reset」effect
 *   └ LogPane（子）  → `?selftest=render` 往 buffer 灌 1000 行的 effect
 *
 * React 的 effect 执行顺序是**子先父后** ⇒ 挂载那一帧的真实顺序是「子灌 1000 行、
 * 排好 flush 定时器」紧接着「父 reset 把它们连同定时器一起清掉」。实测输出是
 * `flushCount: 0 / ansiToHtmlCalls: 1`——1000 行一条都没落地，而且不报任何错
 * （§㊻ 那一族：被激活的那条路径在 diff 里一行都没有）。
 *
 * 修法是「挂载不 reset」（新建的 buffer 本来就是空的，reset 等于什么都没做）。
 */

// React 19 的 act 要求显式声明测试环境。
;(globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT: boolean }).IS_REACT_ACT_ENVIRONMENT = true

let container: HTMLDivElement | null = null
let root: Root | null = null
/** 由测试改它来模拟"换 job"（重新 render 同一棵树，hooks 得以保留）。 */
let currentJobId: string | null = 'job_a'
let lastApi: JobLog | null = null
let seedLines: string[] = []

/**
 * 子组件：在**挂载帧**往日志管线灌行（结构对齐 App → LogPane）。
 * ⚠️ 空依赖是有意的——这条 effect 跑在挂载帧、而父的 effect 在它之后，
 * "谁先谁后"正是被测对象，不要给它加依赖去规避顺序。
 */
function Child({ enqueue }: { enqueue: (l: string) => void }) {
  useEffect(() => {
    for (const l of seedLines) enqueue(l)
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [])
  return null
}

function Parent() {
  const log = useJobLog(currentJobId, null)
  lastApi = log
  return <Child enqueue={log.enqueue} />
}

afterEach(() => {
  act(() => root?.unmount())
  container?.remove()
  root = null
  container = null
  lastApi = null
  currentJobId = 'job_a'
  seedLines = []
})

function mountHarness(seed: string[]) {
  seedLines = seed
  container = document.createElement('div')
  document.body.appendChild(container)
  root = createRoot(container)
  act(() => root?.render(<Parent />))
  return () => lastApi as JobLog
}

/** 等真实的一帧攒批窗口（50ms）+ 余量。 */
async function waitFlush() {
  await act(async () => {
    await new Promise((r) => setTimeout(r, 150))
  })
}

describe('useJobLog 接线', () => {
  it('🔴 子组件在挂载帧灌的行不会被父的「job 变化」effect 清掉（子先父后）', async () => {
    const api = mountHarness(Array.from({ length: 200 }, (_, i) => `SEED ${i}`))
    await waitFlush()
    expect(api().buffer.lines.length).toBe(200)
    expect(api().buffer.flushCount).toBe(1)
    expect(api().buffer.lines[199]).toBe('SEED 199')
  })

  it('jobId 真的变化时才 reset —— 这才是那条 effect 本来该管的事', async () => {
    const api = mountHarness(['A1', 'A2'])
    await waitFlush()
    expect(api().buffer.lines.length).toBe(2)
    currentJobId = 'job_b'
    act(() => root?.render(<Parent />))
    await waitFlush()
    expect(api().buffer.lines.length).toBe(0)
    expect(api().buffer.bufferTruncated).toBe(false)
  })
})
