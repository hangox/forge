import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { TrashDialog } from './TrashDialog'

/**
 * 回收站对话框。
 *
 * 🔴 这条是真机视觉验证时发现的真实缺陷，不是凭空想的：还原一条记录之后，脚注的
 * 「N 条 · 共 X」只摘了 `items` 没扣 `totalBytes`——回收站变空了，脚注却还写着上一条
 * 记录的体积（"0 条 · 共 364B"，数字和它旁边那句话对不上）。这份测试把它钉住。
 */

;(globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT: boolean }).IS_REACT_ACT_ENVIRONMENT = true

let container: HTMLDivElement | null = null
let root: Root | null = null

afterEach(() => {
  act(() => root?.unmount())
  if (container) container.remove()
  root = null
  container = null
  // ModalShell 走 radix Portal，节点挂在 body 上（不在 container 里）。
  document.querySelectorAll('[data-slot="dialog-content"]').forEach((n) => n.remove())
  vi.unstubAllGlobals()
})

function render(over: Partial<Parameters<typeof TrashDialog>[0]> = {}) {
  const onClose = vi.fn()
  const toast = vi.fn()
  const refreshJobs = vi.fn()
  container = document.createElement('div')
  document.body.appendChild(container)
  root = createRoot(container)
  act(() => {
    root?.render(<TrashDialog open onClose={onClose} toast={toast} refreshJobs={refreshJobs} {...over} />)
  })
  return { onClose, toast, refreshJobs }
}

const $ = (sel: string): HTMLElement | null => document.querySelector(sel)
const click = (sel: string): void => {
  const el = $(sel)
  if (!el) throw new Error(`找不到 ${sel}`)
  act(() => {
    el.dispatchEvent(new MouseEvent('click', { bubbles: true }))
  })
}

/** 等一次微任务队列清空——`useEffect` 里的 `fetchTrash().then(...)` 需要它。 */
async function flush(): Promise<void> {
  await act(async () => {
    await Promise.resolve()
    await Promise.resolve()
  })
}

const TWO_ITEMS = {
  items: [
    { id: 'job_a', deletedAt: '2026-09-14T12:00:00Z', bytes: 200, command: ['echo', 'a'], cwd: '/ws/a', project: 'p' },
    { id: 'job_b', deletedAt: '2026-09-14T12:05:00Z', bytes: 164, command: ['echo', 'b'], cwd: '/ws/b', project: 'p' },
  ],
  bytes: 364,
}

describe('TrashDialog', () => {
  it('打开时拉一次 /api/trash，渲染出条数与总占用', async () => {
    vi.stubGlobal('fetch', vi.fn(async () => new Response(JSON.stringify(TWO_ITEMS), { status: 200 })))
    render()
    await flush()
    const items = document.querySelectorAll('[data-trash-item]')
    expect(items.length).toBe(2)
    expect(document.body.textContent).toContain('2 条')
    expect(document.body.textContent).toContain('364')
  })

  it('🔴 还原后脚注的条数与总占用都要正确扣除——不能只扣条数、留着旧的字节数', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn(async (url: string, init?: RequestInit) => {
        if (init?.method === 'POST' && String(url).endsWith('/restore')) {
          return new Response('{"ok":true}', { status: 200 })
        }
        return new Response(JSON.stringify(TWO_ITEMS), { status: 200 })
      }),
    )
    render()
    await flush()
    expect(document.querySelectorAll('[data-trash-item]').length).toBe(2)

    // 还原 job_a（体积 200），剩下 job_b（体积 164）——脚注必须变成「1 条 · 共 164 B」，
    // 不能停在「1 条 · 共 364 B」（这正是真机走查抓到的缺陷）。
    const restoreBtn = document.querySelector('[data-trash-item="job_a"] button') as HTMLButtonElement
    await act(async () => {
      restoreBtn.dispatchEvent(new MouseEvent('click', { bubbles: true }))
      await Promise.resolve()
      await Promise.resolve()
    })

    expect(document.querySelectorAll('[data-trash-item]').length).toBe(1)
    const footer = document.body.textContent ?? ''
    expect(footer).toContain('1 条')
    expect(footer, '脚注不该还留着已还原那条的体积').not.toContain('364')
  })

  it('全部还原后显示「回收站是空的」，脚注归零', async () => {
    const ONE_ITEM = { items: [TWO_ITEMS.items[0]], bytes: 200 }
    vi.stubGlobal(
      'fetch',
      vi.fn(async (url: string, init?: RequestInit) => {
        if (init?.method === 'POST' && String(url).endsWith('/restore')) {
          return new Response('{"ok":true}', { status: 200 })
        }
        return new Response(JSON.stringify(ONE_ITEM), { status: 200 })
      }),
    )
    render()
    await flush()
    click('[data-trash-item="job_a"] button')
    await flush()
    expect($('#trash-empty')).toBeTruthy()
    expect(document.body.textContent).toContain('0 条')
  })

  it('拉取失败时显示错误信息，不是空白/崩溃', async () => {
    vi.stubGlobal('fetch', vi.fn(async () => new Response('磁盘读取失败', { status: 500 })))
    render()
    await flush()
    expect($('#trash-error')).toBeTruthy()
  })
})
