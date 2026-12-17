import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, describe, expect, it } from 'vitest'
import { StepsVertical } from './StepsVertical'
import type { StepsVerticalProps } from './contracts'
import { STAGE_LABEL, STAGE_ORDER, type StageStep, type StageTiming, type StepState } from '@/lib/stages'

/**
 * M4 五段纵向时间线的组件测试（验收基线：14 号 §5.4）。
 *
 * ## 假数据是按「M11 会产出的形态」造的
 * 段名与顺序直接从 `STAGE_ORDER` / `STAGE_LABEL` 取（真表），**不手抄中文**——
 * 手抄的话哪天文案改了，这份 fixture 会变成一个"测试还绿、真机对不上"的化石
 * （M9 的测试文件里记了同一条）。六种 `StepState` 则由本文件直接指定，
 * 因为要一次把六种都画出来（`stageBar()` 在单条数据上不会同时给出六种）。
 *
 * ## 🔴 jsdom 的天花板，先说清楚免得被读成"验过了"
 * 「段高 ≥38px」「圆点 8px」「竖线 1px」这三条**在 jsdom 里量不出来**（不加载样式表，
 * `getComputedStyle` 拿不到值）。这里钉的是「那几个 class 还在、没被顶掉」
 * 以及**纯行为的那部分**（副行跟着 `now` 涨、终态不再带「…」、`data-*` 锚点漂不漂）。
 * 真像素属 visual-qa 的页面级验收。
 *
 * ## 判别力矩阵（2026-09-13 **实测**：把 `StepsVertical.tsx` 改坏，看红几条、红的**是哪几条**）
 *
 * | 把实现改坏 | 红 |
 * |---|---|
 * | 终态也当"还在走"（脉冲 + 「…」） | **1 条**（唯一承重） |
 * | 当前段副行读快照、不跟 `now` 涨 | **1 条**（唯一承重） |
 * | `done` 与 `current` 画成一样 | **1 条**（唯一承重） |
 * | 忽略 `errCode`（有码却不显示） | **1 条**（本文件；`JobHeadM.test` 的透传那条也会红） |
 * | 没给 `errCode` 时编一个默认值 | **1 条**（唯一承重） |
 *
 * ⇒ 这些**各自只有一条测试在防**，删掉/放宽那一条不会有第二条补位。动它们之前先想清楚：
 * 那不是"少一条测试"，是整道防线（M9 的测试文件里记了同一条纪律）。
 * ⚠️ 失败段副行那一格是**两个方向都钉住**的（有码要显示 / 没码不许编）——
 * 只钉一向的话，这两种错**各漏一边**。
 */

let container: HTMLDivElement | null = null
let root: Root | null = null

// React 19 要求显式声明"这是 act 环境"；不打这个标记时 `act()` 会退化成普通调用，
// 于是**同步渲染会看起来正常、而副作用不会被冲刷**——那种"绿"是无判别力的绿。
;(globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT: boolean }).IS_REACT_ACT_ENVIRONMENT = true

afterEach(() => {
  act(() => root?.unmount())
  container?.remove()
  root = null
  container = null
})

function render(props: StepsVerticalProps): void {
  container = document.createElement('div')
  document.body.appendChild(container)
  root = createRoot(container)
  act(() => {
    root?.render(<StepsVertical {...props} />)
  })
}

/** 重渲染（同一个 root）——用来验"跟着 now 涨"这类**跨帧**行为。 */
function rerender(props: StepsVerticalProps): void {
  act(() => {
    root?.render(<StepsVertical {...props} />)
  })
}

/** 按 `STAGE_ORDER` 造五段，状态与耗时逐个指定。 */
function stepsOf(byKey: Partial<Record<string, StepState>>, durations?: Partial<Record<string, number | null>>): StageStep[] {
  return STAGE_ORDER.map((key) => ({
    key,
    label: STAGE_LABEL[key],
    state: byKey[key] ?? 'pending',
    durationMs: durations?.[key] ?? null,
  }))
}

/** 把给定的若干状态**按顺序**铺到前几段上（`STAGE_ORDER` 只有 5 格，6 种状态得分帧验）。 */
function statesOf(states: StepState[]): StageStep[] {
  return STAGE_ORDER.map((key, i) => ({
    key,
    label: STAGE_LABEL[key],
    state: states[i] ?? 'pending',
    durationMs: null,
  }))
}

/** 与 `steps` 同序的耗时（`startMs` 给了才能验"当前段现算"）。 */
function timingsOf(steps: StageStep[], starts?: Partial<Record<string, number | null>>): StageTiming[] {
  return steps.map((s) => ({
    key: s.key,
    startMs: starts?.[s.key] ?? null,
    endMs: null,
    durationMs: s.durationMs,
  }))
}

const rows = () => Array.from(document.querySelectorAll('#m-steps [data-m-step-row]')) as HTMLElement[]
const rowOf = (stage: string) => document.querySelector(`#m-steps [data-stage="${stage}"]`) as HTMLElement | null
/** ⚠️ 一律走稳定钩子，**不用 `span:last-child` 这类位置选择器**：rail 里的圆点恰好也是
 *  某个 `span:last-child`（它是 rail 的最后一个孩子），位置选择器会静默指到它，
 *  于是 `subOf()` 恒为空串、而空串在 `toContain` 下又是"没匹配到"的同形（v2 踩过这个形状）。 */
const subOf = (stage: string) => rowOf(stage)?.querySelector('[data-m-step-sub]')?.textContent ?? ''
const dotOf = (stage: string) => rowOf(stage)?.querySelector('[data-m-step-dot]') as HTMLElement | null

describe('M4 五段纵向时间线 · 结构与锚点', () => {
  it('五段各渲染一行，`data-stage` 是**真的 StageKey**、顺序 = STAGE_ORDER（不是数组下标）', () => {
    render({ steps: stepsOf({}), timings: [], terminal: false, now: 1_000 })
    const el = rows()
    expect(el).toHaveLength(5)
    // 锚点用 stage 而不是下标：下标做锚点时"加了一段/换了个顺序"会让**所有**断言静默错位。
    expect(el.map((n) => n.getAttribute('data-stage'))).toEqual([...STAGE_ORDER])
    // 段名来自真表（`STAGE_LABEL`）：中文写在 fixture 里的话，改文案时它会变成化石。
    expect(el.map((n) => (n.textContent ?? '').replace(subOf(n.getAttribute('data-stage')!), ''))).toEqual(
      STAGE_ORDER.map((k) => STAGE_LABEL[k]),
    )
  })

  it('🔴 六种状态各自都画得出来，`data-state` 逐一对上（颜色只是表现，断言只认属性）', () => {
    // ⚠️ 只有 5 格、却有 6 种状态 ⇒ **一次渲染装不下全部六种**：分两帧，
    // 第二帧把 `stale` 换成 `canceled`（其余四格不变，顺便验"换一个状态不会带动别人"）。
    const five: StepState[] = ['pending', 'done', 'current', 'failed', 'stale']
    render({ steps: statesOf(five), timings: [], terminal: false, now: 1_000 })
    expect(rows().map((n) => n.getAttribute('data-state'))).toEqual(five)

    const six: StepState[] = ['pending', 'done', 'current', 'failed', 'canceled']
    rerender({ steps: statesOf(six), timings: [], terminal: false, now: 1_000 })
    expect(rows().map((n) => n.getAttribute('data-state'))).toEqual(six)
  })

  it('🔴 六种状态的**行样式只允许 stale 与 canceled 共用**一套（其余两两不同）', () => {
    // 这条防的是"两个状态画成一样"，而它看起来永远正常——只有把它们并排比才看得出来。
    // ⚠️ 期望值是 **5 而不是 6**：stale/canceled 共用 warn 系是**设计裁定**，但副行文案不同。
    // v2 里我把这条写成过"两两不同"，那对这一对是假阳性（reviewer-web 打回来的）。
    const five: StepState[] = ['pending', 'done', 'current', 'failed', 'stale']
    render({ steps: statesOf(five), timings: [], terminal: false, now: 1_000 })
    const a = rows().map((n) => n.className)
    const aDots = rows().map((n) => dotOf(n.getAttribute('data-stage')!)?.className ?? '')
    expect(new Set(a).size, '这五种之间不许有重复').toBe(5)
    expect(new Set(aDots).size, '点色是另一张表，要单独查一次').toBe(5)

    const six: StepState[] = ['pending', 'done', 'current', 'failed', 'canceled']
    rerender({ steps: statesOf(six), timings: [], terminal: false, now: 1_000 })
    const b = rows().map((n) => n.className)
    const bDots = rows().map((n) => dotOf(n.getAttribute('data-stage')!)?.className ?? '')
    expect(b.slice(0, 4), '换掉第 5 格不该带动前四格').toEqual(a.slice(0, 4))
    expect(b[4], 'stale 与 canceled 有意共用一套（其余状态不许共用）').toBe(a[4])
    expect(bDots[4]).toBe(aDots[4])
    expect(new Set(b).size).toBe(5)
  })
})

describe('M4 五段纵向时间线 · 副行', () => {
  it('🔴 当前段（未终态）副行带「…」，且数字**跟着 now 涨**（这正是 now 必填的原因）', () => {
    const steps = stepsOf({ submit: 'done', sync: 'current', queue: 'pending', build: 'pending', artifact: 'pending' })
    const timings = timingsOf(steps, { sync: 1_000 })
    render({ steps, timings, terminal: false, now: 21_000 })
    expect(subOf('sync')).toBe('20.0s …')
    // 时钟前进 5 秒 ⇒ 同一个组件的同一个位置必须给出新的数字
    rerender({ steps, timings, terminal: false, now: 26_000 })
    expect(subOf('sync'), '副行不跟着 now 涨 = 界面看起来卡住了').toBe('25.0s …')
  })

  it('🔴 终态之后当前段不再说"还在动"：没有「…」、点也不脉冲', () => {
    const steps = stepsOf({ submit: 'done', sync: 'done', queue: 'done', build: 'current', artifact: 'pending' }, { build: 62_000 })
    render({ steps, timings: timingsOf(steps), terminal: true, now: 99_000 })
    expect(subOf('build')).toBe('1 分 2 秒')
    expect(subOf('build')).not.toContain('…')
    expect(dotOf('build')?.className, '终态还让点脉冲，就是在说一件已经结束的事还在进行').not.toContain('animate-pulse')
  })

  it('未开始的段副行是「—」，不是「0.0s」（没发生 ≠ 花了 0）', () => {
    render({ steps: stepsOf({}), timings: [], terminal: false, now: 1_000 })
    expect(subOf('queue')).toBe('—')
  })

  it('被取消的那一段副行是「已取消」，不写耗时（与 stale 的「无事件 N 分钟」是两回事）', () => {
    const steps = stepsOf({ submit: 'done', sync: 'done', queue: 'pending', build: 'canceled', artifact: 'pending' }, { build: 5_000 })
    render({ steps, timings: timingsOf(steps), terminal: true, now: 99_000 })
    expect(subOf('build')).toBe('已取消')
  })

  /**
   * 🔴 失败段的副行：**两个方向都要钉**（dev-web-shell 提的）。
   * 只钉一向的话，「有码却不显示」与「没码时编了一个」这两种错**各漏一边**。
   */
  it('🔴 有 `errCode` ⇒ 失败段副行就是那个错误码（来源是事件流，经 props 传进来）', () => {
    const steps = stepsOf({ submit: 'done', sync: 'done', queue: 'done', build: 'failed', artifact: 'pending' }, { build: 5_000 })
    render({ steps, timings: timingsOf(steps), terminal: true, now: 99_000, errCode: 'GRADLE_TASK_FAILED' })
    expect(subOf('build')).toBe('GRADLE_TASK_FAILED')
  })

  it('🔴 没给 `errCode` ⇒ 退化成耗时，**不编一个**（上游没给就别假装知道）', () => {
    const steps = stepsOf({ submit: 'done', sync: 'done', queue: 'done', build: 'failed', artifact: 'pending' }, { build: 5_000 })
    render({ steps, timings: timingsOf(steps), terminal: true, now: 99_000 })
    expect(subOf('build')).toBe('5.0s')
  })

  it('`errCode` 只影响**失败那一段**（别的段的副行照旧）', () => {
    const steps = stepsOf({ submit: 'done', sync: 'done', queue: 'done', build: 'failed', artifact: 'pending' }, { build: 5_000 })
    render({ steps, timings: timingsOf(steps), terminal: true, now: 99_000, errCode: 'GRADLE_TASK_FAILED' })
    expect(subOf('sync')).toBe('—')
  })

  it('当前段之外的行不脉冲（否则整条时间线都在闪，"哪一段在走"就看不出来了）', () => {
    const steps = stepsOf({ submit: 'done', sync: 'current', queue: 'pending', build: 'pending', artifact: 'pending' })
    render({ steps, timings: timingsOf(steps, { sync: 1_000 }), terminal: false, now: 5_000 })
    const pulsing = rows().filter((n) => (dotOf(n.getAttribute('data-stage')!)?.className ?? '').includes('animate-pulse'))
    expect(pulsing.map((n) => n.getAttribute('data-stage'))).toEqual(['sync'])
  })
})
