import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { Dashboard } from './Dashboard'
import { statusVisual } from '@/lib/status'
import type { HistoryUsage, Job } from '@/lib/types'

/**
 * 总览页。
 *
 * 判据分两层：
 * - **数字**：KPI 的取值与口径（边界见 `lib/status.test.ts`，这里只验接线真的接上了，
 *   不重复测算法）。
 * - **同一屏幕上不能自相矛盾**：KPI 的「进行中 N」和「正在进行」列表的行数必须一致。
 *   两边各自看都正常，只有数一遍才知道对不上——所以这条要真的数。
 */

;(globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT: boolean }).IS_REACT_ACT_ENVIRONMENT = true

const now = new Date(2026, 8, 11, 15, 0, 0).getTime()
const todayAt = (h: number) => new Date(2026, 8, 11, h, 0, 0).getTime()

let container: HTMLDivElement | null = null
let root: Root | null = null

afterEach(() => {
  act(() => root?.unmount())
  container?.remove()
  root = null
  container = null
})

function render(
  jobs: Job[],
  onSelect = vi.fn(),
  phase: 'loading' | 'unreachable' | 'ready' = 'ready',
  usage: HistoryUsage | null = null,
): void {
  container = document.createElement('div')
  document.body.appendChild(container)
  root = createRoot(container)
  act(() => {
    root?.render(<Dashboard jobs={jobs} phase={phase} now={now} onSelect={onSelect} usage={usage} />)
  })
}

/** 一份真实形状的 usage（字段与 `GET /api/history/usage` 一一对应）。 */
const USAGE: HistoryUsage = {
  totalBytes: 1_048_576,
  logBytes: 4096,
  jobCount: 3,
  pendingCount: 0,
  limitBytes: 1_073_741_824,
  limitJobs: 50,
  limitDays: 7,
}

/** 取 KPI 卡片的值（靠 `data-kpi` 钩子，不猜 DOM 层级——猜层级会在改布局时静默失灵）。 */
function kpi(label: string): string {
  const el = document.querySelector(`[data-kpi="${label}"] [data-kpi-value]`)
  if (!el) throw new Error(`找不到 KPI 卡片：${label}`)
  return el.textContent ?? ''
}

function kpiSub(label: string): string {
  return document.querySelector(`[data-kpi="${label}"] [data-kpi-sub]`)?.textContent ?? ''
}

const JOB = (over: Partial<Job> & { id: string }): Job => ({ lastEventAt: now - 1000, ...over })

describe('KPI 卡片', () => {
  it('五格都在，值是接线后的结果', () => {
    render(
      [
        JOB({ id: '1', startedAt: todayAt(9), finishedAt: todayAt(9) + 60_000, status: 'succeeded', cwd: '/ws/a' }),
        JOB({ id: '2', startedAt: todayAt(10), status: 'running', cwd: '/ws/b' }),
      ],
      vi.fn(),
      'ready',
      USAGE,
    )
    expect(kpi('进行中')).toBe('1')
    expect(kpi('今日构建')).toBe('2')
    expect(kpi('今日成功率')).toBe('100%')
    expect(kpi('平均耗时')).toBe('1 分 0 秒')
    expect(kpi('历史占用')).toBe('1.0MB')
  })

  it('🔴 历史占用：数字与上限**都来自服务端 usage**，不在前端算、也不写常量', () => {
    render([JOB({ id: '1', startedAt: todayAt(9), status: 'running' })], vi.fn(), 'ready', USAGE)
    expect(kpi('历史占用')).toBe('1.0MB')
    // 副行给"离被回收还有多远"——上限只在服务端（前端写常量会与回收器分叉）。
    expect(kpiSub('历史占用')).toBe('上限 1.0GB')
  })

  it('🔴 拿不到 usage ⇒ 历史占用是「—」，**不是 0**（0 会被读成"磁盘空的、不用清理"）', () => {
    render([JOB({ id: '1', startedAt: todayAt(9), status: 'running' })], vi.fn(), 'ready', null)
    expect(kpi('历史占用')).toBe('—')
    expect(kpiSub('历史占用')).toBe('')
  })

  it('🔴 今天还没有终态构建 ⇒ 成功率显示「—」而不是「0%」', () => {
    render([JOB({ id: '1', startedAt: todayAt(9), status: 'running' })])
    expect(kpi('今日成功率')).toBe('—')
  })

  it('没有成功样本 ⇒ 平均耗时「—」，不是「0.0s」；副行说清样本数', () => {
    render([JOB({ id: '1', startedAt: todayAt(9), finishedAt: todayAt(9) + 1000, status: 'failed' })])
    expect(kpi('平均耗时')).toBe('—')
    // 副行必须说清"几次"，否则「5 分 08 秒」是 1 次的还是 100 次的完全看不出来。
    expect(kpiSub('平均耗时')).toBe('0 次成功构建')
  })

  it('成功率的副行是 `成功数 / 终态数`，与数值同源', () => {
    render([
      JOB({ id: '1', startedAt: todayAt(9), finishedAt: todayAt(9) + 1, status: 'succeeded' }),
      JOB({ id: '2', startedAt: todayAt(10), finishedAt: todayAt(10) + 1, status: 'failed' }),
    ])
    expect(kpi('今日成功率')).toBe('50%')
    expect(kpiSub('今日成功率')).toBe('1 / 2')
  })
})

describe('空态（从未跑过构建）', () => {
  it('🔴 B4：主区是**居中的三步引导**，不是一张贴角的小虚线框', () => {
    render([], vi.fn(), 'ready', null)
    const box = document.querySelector('#dash-empty') as HTMLElement
    expect(box, '空态必须有一个可定位的容器（visual-qa 靠 id/结构判定）').toBeTruthy()
    // 「居中」是设计稿明确的要求，而这条正是 visual-qa 报的偏差（"4 张 KPI 卡 + 一个小虚线框"）
    // ⇒ 它必须可断言，否则下一轮又会漂回去。
    expect(box.className, '设计稿要的是居中（grid + place-items-center）').toContain('place-items-center')
    expect(box.querySelectorAll('[data-step]').length, '三步引导 = 三步').toBe(3)
    // 设计稿的三步是「进目录 → 确认 .forge/config.toml → 发起第一次构建」——
    // 第②步**不是**「发起构建」（顺序反了会把用户送进一个注定失败的第一次构建）。
    expect(box.textContent).toContain('进入工程目录')
    expect(box.textContent).toContain('.forge/config.toml')
    expect(box.textContent).toContain('发起第一次构建')
    expect(box.textContent).toContain('本页会自动出现新记录，不用刷新。')
    expect(box.textContent).toContain('还没有任何构建记录')
    // 第 1 步必须是**命令行**：这个空态的定义就是"一个工作目录都没有"，而「发起构建」
    // 对话框要求先选一个已知目录（`#nb-no-cwd`）⇒ 写成"点右上角按钮"会把用户送进死路。
    expect(box.textContent).toContain('forge run')
  })

  it('🔴 空态与「还没拉到」是**两件事**：phase 不是 ready 时不许说"还没有构建记录"', () => {
    render([], vi.fn(), 'loading', null)
    expect(document.querySelector('#dash-empty'), '还不知道有没有记录时不许出空态').toBeNull()
    expect(document.querySelector('#dash-list-pending')).toBeTruthy()
    expect(document.body.textContent).not.toContain('还没有任何构建记录')
  })
})

describe('正在进行', () => {
  it('🔴 KPI 的「进行中 N」与列表行数必须一致（同一屏幕上不能自相矛盾）', () => {
    const jobs = [
      JOB({ id: 'r1', status: 'running' }),
      JOB({ id: 'r2', status: 'syncing' }),
      JOB({ id: 'q1', status: 'queued' }),
      JOB({ id: 'done', status: 'succeeded' }),
      JOB({ id: 'stale', status: 'running', lastEventAt: now - 600001 }),
    ]
    render(jobs)
    const rows = document.querySelectorAll('[data-dash-active]')
    expect(kpi('进行中')).toBe(String(rows.length))
    expect(rows.length, '疑似中断的那条不该在列表里').toBe(3)
  })

  it('没有进行中的构建 ⇒ 整个区块不渲染（不是渲染一张空卡）', () => {
    render([JOB({ id: '1', status: 'succeeded' })])
    expect(document.querySelector('[data-dash-active]')).toBeNull()
    expect(document.body.textContent).not.toContain('正在进行')
  })

  it('🔴 正在进行区块标题旁的脉冲点必须来自 statusVisual("running")（手拼会红）', () => {
    render([JOB({ id: 'r1', status: 'running' })])
    const title = document.querySelector('h2.border-b')
    expect(title?.textContent).toContain('正在进行')
    const dot = title?.querySelector('.status') as HTMLElement | null
    expect(dot).toBeTruthy()
    expect(dot?.className).toBe(`${statusVisual('running').dotClass} size-1.5!`)
    expect(dot?.className).not.toContain('bg-primary')
    expect(dot?.className).toContain('bg-ok')
    expect(dot?.className).toContain('animate-pulse')
  })

  it('点一行调用 onSelect 并把 id 传出去', () => {
    const onSelect = vi.fn()
    render([JOB({ id: 'run_1', status: 'running' })], onSelect)
    act(() => {
      ;(document.querySelector('[data-dash-active="run_1"]') as HTMLElement).dispatchEvent(new MouseEvent('click', { bubbles: true }))
    })
    expect(onSelect).toHaveBeenCalledWith('run_1')
  })
})

describe('最近构建表', () => {
  it('表头列与行数正确，头部带总条数', () => {
    render([JOB({ id: 'a', status: 'succeeded', startedAt: todayAt(9), finishedAt: todayAt(9) + 1000 }), JOB({ id: 'b', status: 'failed', startedAt: todayAt(10) })])
    const head = document.body.textContent ?? ''
    for (const col of ['状态', '时间', '命令 · 目录', 'runner', '时长']) expect(head, col).toContain(col)
    expect(head).toContain('2 条')
    expect(document.querySelectorAll('[data-dash-job]').length).toBe(2)
  })

  it('🔴 疑似中断的构建**留在表里**（卡片说没有在跑的，但用户得看得见它卡住了）', () => {
    render([JOB({ id: 'stale', status: 'running', lastEventAt: now - 600001, startedAt: todayAt(9) })])
    expect(document.querySelectorAll('[data-dash-active]').length).toBe(0)
    const rows = document.querySelectorAll('[data-dash-job]')
    expect(rows.length).toBe(1)
    expect(rows[0].textContent).toContain('疑似中断')
  })

  it('状态徽标用的是 statusVisual 的配色（不是写死的一种）', () => {
    render([
      JOB({ id: 'ok', status: 'succeeded', startedAt: todayAt(9), finishedAt: todayAt(9) + 1000 }),
      JOB({ id: 'bad', status: 'failed', startedAt: todayAt(10), finishedAt: todayAt(10) + 1000 }),
    ])
    const badges = Array.from(document.querySelectorAll('[data-dash-job] [data-slot="badge"]'))
    expect(badges.length).toBe(2)
    expect(badges[0].className).toContain('bg-ok/14')
    expect(badges[1].className).toContain('bg-destructive/10')
  })

  it('进行中的行不显示"已用时长"（那个数字每秒都在变，放进列表里像整页在抖）', () => {
    render([JOB({ id: 'r', status: 'running', startedAt: todayAt(9) })])
    const row = document.querySelector('[data-dash-job="r"]') as HTMLElement
    expect(row.textContent).toContain('—')
    expect(row.textContent, '不该出现"已用"').not.toContain('已用')
  })

  it('命令取 `forge` 之后的参数；没有命令时退回 id（不显示空白）', () => {
    render([JOB({ id: 'job_nocmd', status: 'failed', startedAt: todayAt(9), finishedAt: todayAt(9) + 1 })])
    expect(document.querySelector('[data-dash-job="job_nocmd"]')?.textContent).toContain('job_nocmd')
  })
})

describe('空态：从未跑过构建', () => {
  /**
   * 🔴 「还没拉到 / 拉不到」与「确实没有」是两件事——首帧 `jobs` 就是 `[]`。
   * 合成一个就会在 daemon 拉不到时告诉用户"你还没有构建记录"（还附一条错的指路）。
   */
  it('🔴 还没拉到 ⇒ 说「正在读取」，**不许**说「还没有构建记录」', () => {
    render([], vi.fn(), 'loading')
    expect(document.body.textContent).toContain('正在读取构建记录')
    expect(document.body.textContent, '还没加载完时说"还没有构建记录"是假话').not.toContain('还没有构建记录')
  })

  /**
   * 🔴 未就绪时 KPI 一律 `—`：**0 是真实统计，未知不是**（team-lead 裁定）。
   * 与"今日成功率 `null` 画 `—`"同一条口径——显示 0 会被读成"确实一个都没有"。
   */
  it('🔴 未就绪 ⇒ KPI 全部显示 `—`（不是 0）', () => {
    render([], vi.fn(), 'loading')
    for (const label of ['进行中', '今日构建', '今日成功率', '平均耗时']) {
      expect(kpi(label), `${label} 不该显示 0`).toBe('—')
    }
    // 正对照：就绪且确实为 0 时，**0 要照常显示**（那是真值，不是未知）。
    act(() => {
      act(() => root?.unmount())
      document.body.removeChild(container as HTMLDivElement)
      container = null
    })
    // 正对照：**有记录**且确实为 0 时，0 要照常显示（那是真值，不是未知）。
    // ⚠️ 不能用"就绪 + 空列表"当正对照：那一屏按设计稿根本不显示 KPI（B4）。
    render([JOB({ id: 'x', status: 'succeeded', startedAt: todayAt(9), finishedAt: todayAt(9) + 1 })], vi.fn(), 'ready')
    expect(kpi('进行中'), '就绪时 0 是真值，要显示').toBe('0')
  })

  it('🔴 拉不到 ⇒ 说「读不到构建记录」并给对指路（不是"去跑一次 forge run"）', () => {
    render([], vi.fn(), 'unreachable')
    expect(document.body.textContent).toContain('读不到构建记录')
    expect(document.body.textContent).toContain('daemon 没就绪')
    expect(document.body.textContent).not.toContain('还没有任何构建记录')
    expect(document.body.textContent, '这时指路"去跑 forge run"是错的：真相是读不到').not.toContain('这里就会出现该目录的记录')
  })

  it('jobs 为空 ⇒ 有空态说明，且没有表格', () => {
    render([])
    expect(document.body.textContent).toContain('还没有任何构建记录')
    expect(document.body.textContent).toContain('forge run')
    expect(document.querySelector('[data-dash-job]')).toBeNull()
  })

  it('🔴 空态下**不显示总览**：没有 KPI、没有表格（设计稿原文；B4 报的就是"4 张全 0 的卡片"）', () => {
    // ⚠️ 这条 2026-09-12 按设计稿**反向改写**：原断言是"KPI 仍然是 0 / —"。
    // 设计稿明确要求这一屏只有引导块——4 张全 0 的卡片会被读成"系统有数据，只是都是 0"。
    render([])
    expect(document.querySelectorAll('[data-kpi]').length, '空态不该有 KPI 卡').toBe(0)
    expect(document.getElementById('dashboard'), '空态连总览容器都不渲染').toBeNull()
    expect(document.getElementById('dash-empty'), '要有引导块').toBeTruthy()
  })
})
