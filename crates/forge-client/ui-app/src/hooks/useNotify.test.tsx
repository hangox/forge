import { useState, act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { useNotify } from './useNotify'
import type { Job } from '@/lib/types'

/**
 * 完成通知。
 *
 * 这一层的失效形态都不会报错，只会"什么都不发生"或"发生得太多次"：
 * ① 打开页面把**历史终态构建**一次性全推一遍；
 * ② 用户正看着页面时也推（那比他眼前的列表更慢更吵）；
 * ③ 权限被拒却把开关留在"开"上（看起来开着，永远不会响）。
 */

;(globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT: boolean }).IS_REACT_ACT_ENVIRONMENT = true

class FakeNotification {
  static permission: NotificationPermission = 'granted'
  static instances: FakeNotification[] = []
  static requestPermission = vi.fn(async () => 'granted' as NotificationPermission)
  onclick: (() => void) | null = null
  title: string
  body: string
  closed = false
  constructor(title: string, opts?: { body?: string }) {
    this.title = title
    this.body = opts?.body ?? ''
    FakeNotification.instances.push(this)
  }
  close(): void {
    this.closed = true
  }
}

let container: HTMLDivElement | null = null
let root: Root | null = null
let setJobs: ((jobs: Job[]) => void) | null = null
let setLoaded: ((v: boolean) => void) | null = null
let toggle: (() => void) | null = null
const opened: string[] = []

function Harness({ initial, initialLoaded = true }: { initial: Job[]; initialLoaded?: boolean }) {
  const [jobs, set] = useState(initial)
  const [loaded, setL] = useState(initialLoaded)
  setJobs = set
  setLoaded = setL
  const n = useNotify({ jobs, loaded, onOpenJob: (id) => opened.push(id), toast: () => {} })
  toggle = () => void n.toggle()
  return (
    <button type="button" id="toggle" onClick={() => void n.toggle()}>
      {n.enabled ? 'on' : 'off'}
    </button>
  )
}

const job = (over: Partial<Job> & { id: string }): Job => ({ startedAt: 1000, lastEventAt: 1000, ...over })
const DONE: Job = job({ id: 'old', status: 'succeeded', cwd: '/ws/a', command: ['./gradlew', 'a'], finishedAt: 5000 })

function render(initial: Job[], initialLoaded = true): void {
  container = document.createElement('div')
  document.body.appendChild(container)
  root = createRoot(container)
  act(() => {
    root?.render(<Harness initial={initial} initialLoaded={initialLoaded} />)
  })
}

function enable(): void {
  act(() => {
    ;(document.querySelector('#toggle') as HTMLElement).dispatchEvent(new MouseEvent('click', { bubbles: true }))
  })
}

function publish(jobs: Job[]): void {
  act(() => {
    setJobs?.(jobs)
  })
}

function setHidden(hidden: boolean): void {
  Object.defineProperty(document, 'hidden', { value: hidden, configurable: true })
}

afterEach(() => {
  act(() => root?.unmount())
  container?.remove()
  root = null
  container = null
  setJobs = null
  setLoaded = null
  toggle = null
  opened.length = 0
  FakeNotification.instances = []
  FakeNotification.permission = 'granted'
  setHidden(false)
  window.localStorage.clear()
  vi.unstubAllGlobals()
})

describe('useNotify', () => {
  it('开关关着不发', () => {
    vi.stubGlobal('Notification', FakeNotification)
    setHidden(true)
    render([job({ id: 'r', status: 'running', cwd: '/ws/a' })])
    publish([job({ id: 'r', status: 'succeeded', cwd: '/ws/a', finishedAt: 9 })])
    expect(FakeNotification.instances.length).toBe(0)
  })

  it('🔴 打开页面时**不把历史终态构建炸一遍**（开关打开后也不补发）', () => {
    vi.stubGlobal('Notification', FakeNotification)
    setHidden(true)
    render([DONE, job({ id: 'old2', status: 'failed', cwd: '/ws/b', lastEventAt: 1 })])
    enable()
    // 打开开关不会把"挂载时就已经是终态的"补发
    expect(FakeNotification.instances.length).toBe(0)
    // 但**新**变终态的那条要发——正对照，证明不是"压根不发"
    publish([DONE, job({ id: 'old2', status: 'failed', cwd: '/ws/b', lastEventAt: 1 }), job({ id: 'new', status: 'failed', cwd: '/ws/c', finishedAt: 9 })])
    expect(FakeNotification.instances.length, '新完成的那条要发').toBe(1)
  })

  /**
   * 🔴 qa 2026-09-12 界面级验收实测的那条缺陷：**首帧空数组打穿守卫**。
   *
   * `useJobs` 在首次查询返回前返回 `[]`（而 `loaded` 还是 false）。旧实现拿这个 `[]` 把
   * `seenRef` 初始化成**空集** ⇒ 真实数据到达时，列表里那 29 条历史终态全被当成"这次会话里
   * 新变成终态" ⇒ 一开页面炸 29 条通知。触发路径很真实（后台标签页打开、在别的标签页刷新），
   * 而且**看起来跟"通知功能正常工作"一模一样**。
   *
   * ⚠️ **这一条是唯一承重的**（mutation 实测）：把 `loaded` 闸门去掉（= 旧实现）⇒ 本文件
   * 10 条里**只有它变红**，报出 `expected 29 to be 0`——正好是 qa 数到的那个 29。
   * 其余 9 条（含"打开页面不炸历史终态"那条）在旧实现下**全绿**：因为它们**挂载时就带着数据**，
   * 走的正是"首帧就非空"的路，结构性碰不到这条路径。
   */
  it('🔴 首帧空数组不许把历史终态记成「已见」：先 [] 后真列表 ⇒ 一条都不发', () => {
    vi.stubGlobal('Notification', FakeNotification)
    setHidden(true)
    render([], false) // ← 查询还没返回：jobs=[] 而 loaded=false
    enable()

    // 首次查询成功：29 条历史终态一次到达（`loaded` 与 `data` 是同一帧更新，与 react-query 一致）
    const history = Array.from({ length: 29 }, (_, i) =>
      job({ id: `h${i}`, status: i % 2 ? 'succeeded' : 'failed', cwd: `/ws/${i}`, finishedAt: 9000 }),
    )
    act(() => {
      setLoaded?.(true)
      setJobs?.(history)
    })
    expect(FakeNotification.instances.length, '历史终态一条都不该发').toBe(0)

    // 正对照：此后**新**变终态的那条仍要发（证明不是把功能关掉了）
    publish([...history, job({ id: 'new', status: 'failed', cwd: '/ws/new', finishedAt: 9999 })])
    expect(FakeNotification.instances.length, '新终态要照发').toBe(1)
  })

  it('🔴 页面不可见 ∧ 新出现终态 ⇒ 发一条，标题带结果与目录、正文带命令', () => {
    vi.stubGlobal('Notification', FakeNotification)
    setHidden(true)
    render([job({ id: 'r', status: 'running', cwd: '/ws/a' })])
    enable()
    publish([job({ id: 'r', status: 'succeeded', cwd: '/ws/a', command: ['./gradlew', 'a'], finishedAt: 9000 })])
    expect(FakeNotification.instances.length).toBe(1)
    expect(FakeNotification.instances[0].title).toContain('构建成功')
    expect(FakeNotification.instances[0].title).toContain('/ws/a'.split('/').pop() as string)
    expect(FakeNotification.instances[0].body).toContain('./gradlew a')
  })

  it('失败时标题说「构建失败」（不是笼统的"完成"）', () => {
    vi.stubGlobal('Notification', FakeNotification)
    setHidden(true)
    render([job({ id: 'r', status: 'running', cwd: '/ws/a' })])
    enable()
    publish([job({ id: 'r', status: 'failed', cwd: '/ws/a', finishedAt: 9 })])
    expect(FakeNotification.instances[0].title).toContain('构建失败')
  })

  it('页面可见时不发（用户眼前的列表比通知更快更准）', () => {
    vi.stubGlobal('Notification', FakeNotification)
    setHidden(false)
    render([job({ id: 'r', status: 'running', cwd: '/ws/a' })])
    enable()
    publish([job({ id: 'r', status: 'succeeded', cwd: '/ws/a', finishedAt: 9 })])
    expect(FakeNotification.instances.length).toBe(0)
  })

  it('🔴 可见期间完成的，切到后台后**不补发**（否则会收到一批刚亲眼看完的）', () => {
    vi.stubGlobal('Notification', FakeNotification)
    setHidden(false)
    render([job({ id: 'r', status: 'running', cwd: '/ws/a' })])
    enable()
    publish([job({ id: 'r', status: 'succeeded', cwd: '/ws/a', finishedAt: 9 })])
    setHidden(true)
    // 再进一次列表更新（比如轮询到了别的东西）
    publish([job({ id: 'r', status: 'succeeded', cwd: '/ws/a', finishedAt: 9 }), job({ id: 'x', status: 'running' })])
    expect(FakeNotification.instances.length).toBe(0)
  })

  it('点击通知 ⇒ focus 回该 job（调用 onOpenJob）', () => {
    vi.stubGlobal('Notification', FakeNotification)
    setHidden(true)
    render([job({ id: 'r', status: 'running', cwd: '/ws/a' })])
    enable()
    publish([job({ id: 'r', status: 'failed', cwd: '/ws/a', finishedAt: 9 })])
    act(() => {
      FakeNotification.instances[0].onclick?.()
    })
    expect(opened).toEqual(['r'])
  })

  it('🔴 权限被拒 ⇒ 开关保持关闭并 toast（不留在"开"上）', async () => {
    FakeNotification.permission = 'default'
    FakeNotification.requestPermission = vi.fn(async () => 'denied' as NotificationPermission)
    vi.stubGlobal('Notification', FakeNotification)
    render([])
    await act(async () => {
      toggle?.()
      await new Promise((r) => setTimeout(r, 10))
    })
    expect(document.querySelector('#toggle')?.textContent).toBe('off')
  })

  it('已授予权限 ⇒ 直接打开，不再请求', async () => {
    FakeNotification.permission = 'granted'
    FakeNotification.requestPermission = vi.fn(async () => 'granted' as NotificationPermission)
    vi.stubGlobal('Notification', FakeNotification)
    render([])
    await act(async () => {
      toggle?.()
      await new Promise((r) => setTimeout(r, 10))
    })
    expect(document.querySelector('#toggle')?.textContent).toBe('on')
    expect(FakeNotification.requestPermission).not.toHaveBeenCalled()
  })
})
