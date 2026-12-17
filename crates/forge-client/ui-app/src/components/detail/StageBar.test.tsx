import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, describe, expect, it } from 'vitest'
import { SEGMENT_COLOR, STAGE_DOT_CLASS, STAGE_STEP_CLASS, StageBar } from './StageBar'
import { STAGE_LABEL, STAGE_ORDER, type StageBar as StageBarData, type StageKey, type StepState } from '@/lib/stages'

/**
 * 阶段条的配色表。
 *
 * 🔴 这一格为什么要有测试（reviewer F2 的三次 mutation 全都是 0 红）：
 * 三张映射原先收的是宽 `string` + `default` 兜底 ⇒ 新增/写错一个状态会被**静默**画成
 * "未到"，编译与测试都不响。改成 `satisfies Record<StepState, …>` 后，**类型层**已经挡住了
 * 漏键/多键；这里补的是类型层管不到的两件事：
 * ① 运行时枚举的完整性（有人把 `satisfies` 换成 `as` 就没保证了）；
 * ② **取值本身对不对**——尤其是"两个状态拿到同一个 class"这种类型完全合法的写法。
 */

const STEP_STATES: StepState[] = ['pending', 'done', 'current', 'failed', 'stale', 'canceled']

let container: HTMLDivElement | null = null
let root: Root | null = null

afterEach(() => {
  act(() => root?.unmount())
  container?.remove()
  root = null
  container = null
})

function barOf(states: Partial<Record<StageKey, StepState>>): StageBarData {
  return {
    steps: STAGE_ORDER.map((key) => ({
      key,
      label: STAGE_LABEL[key],
      state: states[key] ?? 'pending',
      durationMs: null,
    })),
    timings: [],
    unknownStatus: false,
    canceled: false,
    failedAt: null,
    current: null,
  }
}

function render(bar: StageBarData): void {
  container = document.createElement('div')
  document.body.appendChild(container)
  root = createRoot(container)
  act(() => {
    root?.render(<StageBar bar={bar} envelopes={[]} artifacts={[]} />)
  })
}

const stepEl = (key: StageKey) => document.querySelector(`[data-stage="${key}"]`) as HTMLElement

describe('配色表的完整性（类型层之外的那一半）', () => {
  it('三张表的键集与封闭联合类型逐字一致', () => {
    expect(Object.keys(STAGE_STEP_CLASS).sort()).toEqual([...STEP_STATES].sort())
    expect(Object.keys(STAGE_DOT_CLASS).sort()).toEqual([...STEP_STATES].sort())
    expect(Object.keys(SEGMENT_COLOR).sort()).toEqual([...STAGE_ORDER].sort())
  })

  it('每个值都非空（防"有这个键但值是空串"这种合法类型下的退化）', () => {
    for (const t of [STAGE_STEP_CLASS, STAGE_DOT_CLASS, SEGMENT_COLOR]) {
      for (const [k, v] of Object.entries(t)) expect(v, `${k} 的 class 不应为空`).not.toBe('')
    }
  })

  it('🔴 任何状态都不许和「未到」长得一样（这正是"新状态被静默画成未到"的形态）', () => {
    // ⚠️ 判据不是"两两不同"：设计稿**有意**让「疑似中断」和「已取消」共用 warn 系
    //（它们靠副行文案区分：「无事件 N 分钟」vs「已取消」）。所以这里钉的是那条真正的失效形态
    // ——**某个状态与 pending 不可区分**（那意味着它会被读成"还没走到"）。
    for (const st of STEP_STATES) {
      if (st === 'pending') continue
      expect(STAGE_STEP_CLASS[st], `${st} 与 pending 的样式一样 ⇒ 会被读成"还没走到"`).not.toBe(STAGE_STEP_CLASS.pending)
      expect(STAGE_DOT_CLASS[st], `${st} 的点与 pending 同色`).not.toBe(STAGE_DOT_CLASS.pending)
    }
    // 点色：除刻意共用 warn 的那一对以外，两两不同。
    const dotVals = Object.values(STAGE_DOT_CLASS)
    const dup = dotVals.filter((v, i) => dotVals.indexOf(v) !== i)
    expect(dup, '出现了"刻意的共用"以外的重复配色').toEqual([STAGE_DOT_CLASS.stale])
    expect(STAGE_DOT_CLASS.stale).toBe(STAGE_DOT_CLASS.canceled)
    // 🔴 **卡面也要做同一件事**（reviewer-web 2026-09-12 复核②）：上面那个"不许与 pending 相同"
    // 的循环只挡住"退化成未到"这一种重复，**卡面之间**的其它重复它抓不住。
    // 反证（reviewer 实测）：让 `done` 的卡面 class 与 `current` 完全相同 ⇒ 上面那些断言全绿。
    // 写法照上面点色那条"逐个排重复"，期望值就是那一对**刻意共用 warn 系**的（设计裁定）。
    const stepVals2 = Object.values(STAGE_STEP_CLASS)
    const dupStep = stepVals2.filter((v, i) => stepVals2.indexOf(v) !== i)
    expect(dupStep, '卡面出现了"刻意的共用"以外的重复').toEqual([STAGE_STEP_CLASS.stale])
  })

  it('耗时条：构建段与拉产物段是**唯二**的区分色，必须与其它段不同', () => {
    // 提交/排队共用中性色是设计稿 §5.3 指定的，不是漏了区分 ⇒ 不能断言"五段互不相同"。
    expect(SEGMENT_COLOR.build).not.toBe(SEGMENT_COLOR.submit)
    expect(SEGMENT_COLOR.artifact).not.toBe(SEGMENT_COLOR.submit)
    expect(SEGMENT_COLOR.build).not.toBe(SEGMENT_COLOR.artifact)
    expect(SEGMENT_COLOR.sync).not.toBe(SEGMENT_COLOR.submit)
  })
})

describe('🔴 配色不许用 Tailwind 内置类名（reviewer F1：v4 是 oklch，与设计稿十六进制不同色）', () => {
  it('同步段与「完成」点必须用 M1 的 ok token', () => {
    expect(SEGMENT_COLOR.sync).toContain('ok')
    expect(STAGE_DOT_CLASS.done).toContain('ok')
  })

  it('构建段与拉产物段写字面色值（它们没有对应 token），**不许**回退成内置类名', () => {
    expect(SEGMENT_COLOR.build).toContain('#0284c7')
    expect(SEGMENT_COLOR.artifact).toContain('#7c3aed')
    // 这三个内置类名会让同一屏出现两个色号的同一个颜色：
    // bg-emerald-600 = #009966 ≠ --ok #059669；bg-amber-600 = #e17100 ≠ --warn #d97706。
    const banned = ['bg-emerald-600', 'bg-sky-600', 'bg-violet-600', 'bg-amber-600', 'bg-amber-500']
    for (const [name, table] of [['SEGMENT_COLOR', SEGMENT_COLOR], ['STAGE_DOT_CLASS', STAGE_DOT_CLASS]] as const) {
      for (const [k, v] of Object.entries(table)) {
        for (const b of banned) expect(v, `${name}.${k} 不许用 ${b}`).not.toBe(b)
      }
    }
  })

  it('「疑似中断」用 warn token 那一对（底色/描边/前景成对使用）', () => {
    expect(STAGE_STEP_CLASS.stale).toContain('bg-warn-bg')
    expect(STAGE_STEP_CLASS.stale).toContain('border-warn-bd')
    expect(STAGE_STEP_CLASS.stale).toContain('text-warn')
    expect(STAGE_DOT_CLASS.stale).toBe('bg-warn')
  })
})

describe('m5：副行', () => {
  it('🔴 当前段的副行带「…」后缀（含只有耗时的段——原先漏的正是这一类）', () => {
    // 设计稿的「进行中」标记。⚠️ 原先 sync/queue/artifact 三个分支各自在 `stepSubs` 里
    // 拼过一次「…」，而 `build`/`submit` 走到"退化成耗时"那一支时**没有后缀** —— 各拼一遍
    // 就必然漏分支（visual-qa m5 的补充）。现在统一在渲染处加一处。
    render(barOf({ build: 'current', sync: 'done' }))
    const subOf = (k: StageKey) => (stepEl(k).querySelector('.stage-sub') as HTMLElement).textContent ?? ''
    expect(subOf('build'), '当前段（退化到耗时）也要有…').toContain('…')
    expect(subOf('sync'), '已完成的段不该有…').not.toContain('…')
  })

  it('当前段已经有「…」时不重复加', () => {
    render(barOf({ queue: 'current' }))
    const sub = (stepEl('queue').querySelector('.stage-sub') as HTMLElement).textContent ?? ''
    expect(sub.match(/…/g)?.length ?? 0, '只该有一个…').toBeLessThanOrEqual(1)
  })
})

describe('接线：表里的 class 真的落到了 DOM 上', () => {
  it('失败段拿到 destructive 系、中断段拿到 warn 系、当前段拿到 accent、未到段拿到中性系', () => {
    // ⚠️ 键是 **StageKey**（submit/sync/queue/build/artifact），值是 **StepState**
    // （pending/done/current/failed/stale）——两者是不同维度，别写混。
    render(barOf({ build: 'failed', sync: 'stale', queue: 'current' }))
    expect(stepEl('build').className).toContain('destructive')
    expect(stepEl('sync').className).toContain('bg-warn-bg')
    expect(stepEl('queue').className).toContain('bg-accent')
    expect(stepEl('submit').className).toContain('text-muted-foreground')
    expect(stepEl('submit').getAttribute('data-state')).toBe('pending')
    // 正对照：五格都在，不是"只渲了一格"
    expect(document.querySelectorAll('#detail-stage-bar [data-stage]').length).toBe(5)
  })

  it('状态点用的是 dot 表，且只有"当前"那格带脉冲', () => {
    render(barOf({ sync: 'done', build: 'current' }))
    const dot = (key: StageKey) => stepEl(key).querySelector('span') as HTMLElement
    expect(dot('sync').className).toContain('bg-ok')
    expect(dot('sync').className).not.toContain('animate-pulse')
    expect(dot('build').className).toContain('bg-primary')
    expect(dot('build').className).toContain('animate-pulse')
  })
})
