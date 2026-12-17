/**
 * M2 · `ActiveCard` 的组件测试。
 *
 * ## 这份测试在钉什么
 *
 * 只钉**这个组件自己的决定**，不重复测 `lib/status.ts` / `lib/stages.ts` / `lib/format.ts`
 * 的算法（那些各有自己的用例）。所以下面每条都对应一个"如果我换个写法，界面看起来照样正常"的点：
 *
 * | 断言 | 它排除的错误写法 |
 * |---|---|
 * | 徽标文案 = 传进来的 `visual.label` | ①组件自己 `jobVisual(job)` 重算（乐观插入窗口会显示「无状态」，v2 的 m18）②把「提交中」四个字硬编码进去 |
 * | `[data-m-progress]` 逐字等于 `progressLine` | 组件按 `job.status` 自己拼一份进度文案（两份口径必然漂移） |
 * | 已完成段按 **段** 配色（三档互不相同） | 三种形态里任意两档同色 ⇒ "走到哪一段"就断言不到了 |
 * | 格数跟随 `miniSteps.length` | 写死 5 格（少给一段时静默画满） |
 * | 命令不出现 `forge run forge run` | 无条件拼前缀（老/新两种 record 形态之一必错） |
 * | 「已用」= `now - startedAt` | 用 `finishedAt`（进行中它是 null）、或漏减起点 |
 *
 * 判据一律落在**稳定属性**（`data-m-row` / `data-m-badge` / `data-m-step` / `data-m-progress`）
 * 与逐字文案上，不断言 class 的具体拼法（改配色不该让判据失效）——唯一读 class 的是那一组
 * 「三档互不相同」，因为配色本身就是那条判据要验的东西。
 *
 * ⚠️ 组件树是 `<button>` 套 `<span>`：`querySelector` 一律用 `container` 而不是 `document`，
 * 免得别的用例挂过的节点被查进来。
 */

import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { ActiveCard } from './ActiveCard'
import type { ActiveCardProps } from './contracts'
import { jobVisual, statusOf, statusVisual } from '@/lib/status'
import type { StageStep } from '@/lib/stages'
import type { Job } from '@/lib/types'

;(globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT: boolean }).IS_REACT_ACT_ENVIRONMENT = true

/** 固定时刻：`now` 是显式 prop，所以每条断言都能算准（不许组件内部取 `Date.now()`）。 */
const NOW = new Date(2026, 8, 13, 15, 0, 0).getTime()

const JOB: Job = {
  id: 'job_M2_a',
  project: 'acme-app',
  cwd: '/Volumes/x/acme-appProjects/acme_android/',
  command: ['./gradlew', ':app:assembleCommonDebug'],
  status: 'running',
  startedAt: NOW - 65_000,
  lastEventAtMs: NOW - 500,
}

/** 五段，三种形态各一段（外加一段 done 用来验"按段配色"）。 */
const STEPS: StageStep[] = [
  { key: 'submit', label: '提交', state: 'done', durationMs: 1200 },
  { key: 'sync', label: '同步', state: 'done', durationMs: 8000 },
  { key: 'queue', label: '排队', state: 'current', durationMs: null },
  { key: 'build', label: '构建', state: 'pending', durationMs: null },
  { key: 'artifact', label: '产物', state: 'pending', durationMs: null },
]

let container: HTMLDivElement | null = null
let root: Root | null = null

afterEach(() => {
  act(() => root?.unmount())
  container?.remove()
  root = null
  container = null
})

const $ = (sel: string): HTMLElement | null => container!.querySelector(sel) as HTMLElement | null
const $$ = (sel: string): HTMLElement[] =>
  Array.from(container!.querySelectorAll(sel)) as HTMLElement[]

function render(over: Partial<ActiveCardProps> = {}): HTMLElement {
  // 同一个用例里会连挂两次（换一组 props 看界面跟不跟着变）⇒ 先把上一次卸干净：
  // 不卸的话旧的根还挂在 `document.body` 上，`afterEach` 也只清得掉最后一个。
  act(() => root?.unmount())
  container?.remove()
  const job = over.job ?? JOB
  const props: ActiveCardProps = {
    job,
    visual: jobVisual(job, NOW),
    miniSteps: STEPS,
    progressLine: '构建中 · 128 行日志',
    now: NOW,
    onSelect: vi.fn(),
    ...over,
  }
  container = document.createElement('div')
  document.body.appendChild(container)
  root = createRoot(container)
  act(() => {
    root?.render(<ActiveCard {...props} />)
  })
  return container
}

function steps(): HTMLElement[] {
  return $$('[data-m-step]')
}

/* ════════════════════════════════════════════════════════════════════════════ */

describe('卡片骨架与稳定属性', () => {
  it('根是 [data-m-row="active"]、带 data-job-id，点击回调收到 job.id', () => {
    const onSelect = vi.fn()
    render({ onSelect })
    const card = $('[data-m-row="active"]')
    expect(card).not.toBeNull()
    expect(card!.dataset.jobId).toBe('job_M2_a')
    act(() => {
      card!.dispatchEvent(new MouseEvent('click', { bubbles: true }))
    })
    expect(onSelect).toHaveBeenCalledWith('job_M2_a')
  })

  it('「folder · project」取 cwd 的 basename（带尾斜杠也要对）', () => {
    render()
    // cwd 尾部有一个 `/`：不做 `.replace(/\/+$/, '')` 的话最后一段是空串 ⇒ 这里会只剩 `· acme-app`。
    expect(container!.textContent).toContain('acme_android · acme-app')
  })
})

describe('徽标：文案与状态都来自 props.visual，组件不自己算', () => {
  it('乐观插入窗口显示「提交中」而不是「无状态」（v2 的 m18）', () => {
    // 这条记录的**真实形状**：前端本地插入，没有 status、没有 pending。
    const optimistic: Job = { id: 'local_1', project: 'acme-app', cwd: '/w/a', optimistic: true }
    // 先证明这个 fixture 确实会踩坑：直接重算的话，它落到 `unknown` 分支。
    expect(jobVisual(optimistic, NOW).label).toBe('无状态')
    // 产出方按契约给的是「提交中」（文案由 `statusVisual` 给，不是这里手写）。
    const visual = statusVisual(statusOf(optimistic), { pending: true, stale: false })
    expect(visual.label).toBe('提交中')

    render({ job: optimistic, visual })
    expect($('[data-m-badge]')!.textContent).toBe('提交中')
    // `data-state` 是**语义值**：乐观窗口里它就是 `unknown`（服务端还没给它状态）。
    expect($('[data-m-badge]')!.dataset.state).toBe('unknown')
  })

  it('换一个 visual，徽标跟着变——说明它不是把某个文案硬编码进了组件', () => {
    const queued: Job = { ...JOB, status: 'queued' }
    render({ job: queued, visual: jobVisual(queued, NOW) })
    expect($('[data-m-badge]')!.textContent).toBe('排队中')
    expect($('[data-m-badge]')!.dataset.state).toBe('queued')

    const stale: Job = { ...JOB, status: 'running', lastEventAtMs: NOW - 11 * 60_000 }
    render({ job: stale, visual: jobVisual(stale, NOW) })
    expect($('[data-m-badge]')!.textContent).toBe('疑似中断')
    expect($('[data-m-badge]')!.dataset.state).toBe('running')
  })

  it('圆点只在 tone=active 时脉冲（running/syncing/提交中 同档），排队/终态不脉冲', () => {
    render()
    const dot = $('[data-m-badge] span')!
    expect(dot.className).toContain('animate-pulse')

    const queued: Job = { ...JOB, status: 'queued' }
    render({ job: queued, visual: jobVisual(queued, NOW) })
    expect($('[data-m-badge] span')!.className).not.toContain('animate-pulse')
  })
})

describe('命令：$ forge run 前缀，且不重复前缀', () => {
  it('真实形状（argv 不含 forge）补上 `$ forge run `', () => {
    render()
    const text = container!.textContent ?? ''
    expect(text).toContain('$ ')
    expect(text).toContain('forge run ./gradlew :app:assembleCommonDebug')
  })

  it('argv 里已经含 `forge` 的原样显示，不拼成 `forge run forge run`', () => {
    // 阶段 0 起 `forgeArgv` 里已含 `run`——无条件补前缀就会拼出这个串（`lib/format.ts` 记着这条）。
    render({ job: { ...JOB, command: ['forge', 'run', ':app:assembleDebug'] } })
    expect(container!.textContent).not.toContain('forge run forge')
    expect(container!.textContent).toContain('forge run :app:assembleDebug')
  })

  it('没有命令时整块不渲染——不留一个孤零零的 `$ `', () => {
    render({ job: { ...JOB, command: null } })
    expect(container!.textContent).not.toContain('$')
    expect(container!.textContent).toContain('acme_android')
  })
})

describe('5 格 mini 进度条', () => {
  it('格数跟随 miniSteps，每格的 data-stage / data-state 逐字来自输入', () => {
    render()
    expect(steps().length).toBe(5)
    expect(steps().map((s) => s.dataset.stage)).toEqual([
      'submit',
      'sync',
      'queue',
      'build',
      'artifact',
    ])
    expect(steps().map((s) => s.dataset.state)).toEqual([
      'done',
      'done',
      'current',
      'pending',
      'pending',
    ])
  })

  it('少给一段就只画那段，不写死 5 格', () => {
    render({ miniSteps: STEPS.slice(0, 3) })
    expect(steps().length).toBe(3)
  })

  it('三种形态互不相同：已完成按段配色 / 当前段 primary / 未到段 --border', () => {
    render()
    const [submit, sync, queue, build] = steps()
    // 已完成段**按段配色**（与 PC 耗时条同源）：提交是中性色、同步是 `--ok`。
    // 这条排除了"所有已完成段同一个颜色"——设计稿的 segColor 表是按段给的。
    expect(submit.className).toContain('bg-muted-foreground')
    expect(sync.className).toContain('bg-ok')
    // 当前段：primary + 脉冲；未到段：最轻的 border 色（**不是** muted-foreground）。
    expect(queue.className).toContain('bg-primary')
    expect(queue.className).toContain('animate-pulse')
    expect(build.className).toContain('bg-border')
    // 三档两两不同（把这条单独列出来：同色时上面三条各自的断言仍可能都过）。
    expect(new Set([submit.className, queue.className, build.className]).size).toBe(3)
  })

  it('只有当前段的脉冲是 1.2s（徽标圆点那侧保持 2s）', () => {
    render()
    expect(steps()[2].style.animationDuration).toBe('1.2s')
    expect(steps()[0].style.animationDuration).toBe('')
    expect($('[data-m-badge] span')!.style.animationDuration).toBe('')
  })
})

describe('底行与「已用」', () => {
  it('progressLine 逐字渲染，组件不改写也不重算', () => {
    render({ progressLine: '排队第 3 位 · 约 40 秒后开始' })
    expect($('[data-m-progress]')!.textContent).toBe('排队第 3 位 · 约 40 秒后开始')
    render({ progressLine: '同步 62% · ETA 12 秒' })
    expect($('[data-m-progress]')!.textContent).toBe('同步 62% · ETA 12 秒')
  })

  it('「已用 X」= now − startedAt', () => {
    render()
    expect(container!.textContent).toContain('已用 1 分 5 秒')
  })

  it('拿不到 startedAt 时按 0 算（乐观插入第一帧），不留空', () => {
    render({ job: { ...JOB, startedAt: null } })
    expect(container!.textContent).toContain('已用 0.0s')
  })

  it('「查看进度 →」与进度文案同处底行', () => {
    render()
    expect(container!.textContent).toContain('查看进度 →')
  })
})
