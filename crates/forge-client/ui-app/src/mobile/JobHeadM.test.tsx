import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, describe, expect, it } from 'vitest'
import { JobHeadM } from './JobHeadM'
import type { JobHeadMProps } from './contracts'
import { STAGE_LABEL, STAGE_ORDER, type StageStep } from '@/lib/stages'
import { statusVisual } from '@/lib/status'
import type { Job } from '@/lib/types'

/**
 * M4 进度页头部的组件测试（验收基线：14 号 §5.4）。
 *
 * ## 假数据按「M11 会产出的形态」造
 * `visual` 一律用真的 `statusVisual()`（不是手写 `{label, badgeClass}`）：手写的话
 * 配色表改了这份 fixture 不会跟着变，而它**看起来仍然是"验过了"**。
 * 五段用 `STAGE_ORDER` / `STAGE_LABEL` 真表，中文不手抄。
 *
 * ## 🔴 jsdom 的天花板
 * 字号 / 行高 / `-webkit-line-clamp` 的**实际行数** / RTL 省略的**视觉效果**，jsdom 都量不出来
 * （不加载样式表）。这里钉的是「那几个 class 与属性还在、没被顶掉」+ **纯行为**：
 * 展开态切换、有/无某块的条件、"已用"前缀的判据。真像素属 visual-qa 的页面级验收。
 *
 * ## 判别力矩阵（2026-09-13 **实测**：把 `JobHeadM.tsx` 改坏，看红几条、红的**是哪几条**）
 *
 * | 把实现改坏 | 红 |
 * |---|---|
 * | 终态也说「已用」 | 2 条（"已用"判据 + 缺 `finishedAt` 那条也走同一句） |
 * | `exitCode` 用真值判断（`exit 0` 当没有） | **1 条**（唯一承重） |
 * | 空命令也渲染整块 | **1 条**（唯一承重） |
 * | 发起时间去掉「今天 」前缀 / 昨天说成今天 / 去掉同年那一档 | 各 **1 条**（同一条测试承重四档日期） |
 * | 不把 `errCode` 透传给时间线 | **1 条**（唯一承重） |
 *
 * ⇒ 后三条**各自只有一条测试在防**；发起时间那四档**全压在同一条测试上**——
 * 改它之前先想清楚，删掉它等于把四档一起放开（跨年那句会退化成读成今年）。
 * ⚠️ `errCode` 的接线**两头都有测试**：本文件钉"透传下去了"，`StepsVertical.test` 钉
 * "收到之后显示成什么"。任一头断了，另一头照样绿 —— 所以两边都要在。
 *
 * ⚠️ 本文件第一版有 11 条红——起因是 `render()` 不拆旧容器，而同一个测试里会连渲染多次，
 * `document.querySelector` 永远先命中**最先那一棵** ⇒ 第二次之后的断言读到的还是上一帧。
 * **"实现没渲染这一格"与"读了旧 DOM"完全同形**，11 条看起来每一条都像实现错了。
 */

const NOW = 1_700_000_000_000

/** 某个时刻的 `HH:MM`。只复述这一小步（它与「今天/昨天」的判定无关），
 *  所以期望值不是同义反复——被判的恰恰是前缀那部分。 */
const hhmm = (ms: number): string => {
  const d = new Date(ms)
  return `${String(d.getHours()).padStart(2, '0')}:${String(d.getMinutes()).padStart(2, '0')}`
}

/** 相对 `NOW` 的第 N 天、指定 `h:m` 的时刻（按本地时区，避开跨日边界抖动）。 */
const atDaysAgo = (days: number, h: number, m: number): number => {
  const d = new Date(NOW)
  d.setDate(d.getDate() - days)
  d.setHours(h, m, 0, 0)
  return d.getTime()
}
const TODAY_9_05 = atDaysAgo(0, 9, 5)
const YESTERDAY_18_40 = atDaysAgo(1, 18, 40)

let container: HTMLDivElement | null = null
let root: Root | null = null

;(globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT: boolean }).IS_REACT_ACT_ENVIRONMENT = true

function unmount(): void {
  act(() => root?.unmount())
  container?.remove()
  root = null
  container = null
}

afterEach(unmount)

/** 五段：全 pending（本文件不验时间线内部，那在 `StepsVertical.test.tsx`）。 */
const STEPS: StageStep[] = STAGE_ORDER.map((key) => ({ key, label: STAGE_LABEL[key], state: 'pending', durationMs: null }))

function render(over: Partial<JobHeadMProps> = {}): void {
  // 🔴 **每次渲染前先拆掉上一棵**：本文件里大量用"渲染 A ⇒ 断言 ⇒ 渲染 B ⇒ 断言"做对照，
  // 而旧容器不拆的话 `document.querySelector` 永远先命中最先那一棵 ⇒ 第二次之后的断言
  // 读到的其实**还是上一帧**。那会让"实现没渲染这一格"和"读了旧 DOM"完全同形
  //（第一版就这样：11 条红，每一条看起来都像实现错了）。
  unmount()
  // ⚠️ `sel` 必须**最后**展开：`over` 里的 `sel` 是**部分字段**，直接 `...over` 会把前面
  // 合并好的整份覆盖成那半个对象，于是 fixture 悄悄少掉 cwd/startedAt——
  // 而"少了字段"与"实现没渲染那一格"在断言里长得一模一样。
  const { sel: selOver, ...rest } = over
  const sel: Job = {
    id: 'job_x',
    status: 'running',
    startedAt: NOW - 3_000,
    cwd: '/Users/dev/work/acme-app/A1_1',
    ...selOver,
  }
  const props: JobHeadMProps = {
    visual: statusVisual(sel.status ?? ''),
    command: ['./gradlew', ':app:assembleDebug'],
    cmdOpen: false,
    now: NOW,
    steps: STEPS,
    timings: [],
    onToggleCmd: () => {},
    ...rest,
    sel,
  }
  container = document.createElement('div')
  document.body.appendChild(container)
  root = createRoot(container)
  act(() => {
    root?.render(<JobHeadM {...props} />)
  })
}

/** 一律**只在当前那棵树里**查（不查 `document`）：见 `render()` 上面那段。 */
const q = (sel: string) => (container?.querySelector(sel) ?? null) as HTMLElement | null
const textOf = (sel: string) => q(sel)?.textContent ?? ''
/** 子串出现次数（"前缀加了两遍"这类**重复**缺陷，`toContain` 完全无感）。 */
const occurrences = (haystack: string, needle: string) => haystack.split(needle).length - 1

describe('M4 头部 · 徽标与 exit chip', () => {
  it('徽标文案/配色来自 `visual`，`data-state` 是归一化后的语义状态（锚点常驻）', () => {
    const visual = statusVisual('failed')
    render({ sel: { id: 'j', status: 'failed' }, visual })
    const badge = q('#m-detail-state')
    expect(badge).toBeTruthy()
    expect(badge!.textContent).toBe(visual.label)
    // 锚点必须是**语义值**（约定 ③）：靠颜色断言的判据在改配色时会静默失去判别力。
    expect(badge!.getAttribute('data-state')).toBe(visual.status)
    expect(badge!.className, '配色与 PC 版同源（来自 statusVisual，不是手写一套）').toContain(visual.badgeClass)
  })

  it('🔴 exit chip：**终态且 `exitCode` 有值**才出现，`exit 0` 也算（0 是最常见的退出码）', () => {    render({ sel: { id: 'j', status: 'succeeded', exitCode: 0 } })
    expect(textOf('#m-detail-exit')).toBe('exit 0')

    // 非终态：即使带着 exitCode 也不出现（终态才谈得上"退在几"）
    render({ sel: { id: 'j', status: 'running', exitCode: 0 } })
    expect(q('#m-detail-exit')).toBeNull()

    // 终态但没有 exitCode（老记录）：不编一个 `exit —`
    render({ sel: { id: 'j', status: 'succeeded', exitCode: null } })
    expect(q('#m-detail-exit')).toBeNull()
  })
  it('🔴 徽标与 exit chip 是 `h-[24px]`，而「展开/收起」**保持 `h-[22px]`**（两个数不一样，别一起改）', () => {
    render({ sel: { id: 'j', status: 'succeeded', exitCode: 0 } })
    // 设计稿源码三处都写 `height:22px`，但它那页**没有设 box-sizing**（content-box）
    // ⇒ 其中带 `border:1px` 的两个渲染出来是 **24px**；我们这侧是 border-box（Tailwind preflight）
    // ⇒ 照抄 22px 会**矮 2px**（visual-qa 的 m2 就是这么发现的）。
    expect(q('#m-detail-state')!.className, '徽标带 1px 边框 ⇒ 24').toContain('h-[24px]')
    expect(q('#m-detail-exit')!.className, 'exit chip 带 1px 边框 ⇒ 24').toContain('h-[24px]')
    // ⚠️ 这一格**必须留在 22**：设计稿那颗是 `border:0`（design-src:121）⇒ 渲染就是 22px。
    // 「顺手统一成 24」会凭空多出 2px —— 与 m2 是同一个机制的反面。
    expect(q('#m-cmd-toggle')!.className, '它带 border:0，22 才是对的').toContain('h-[22px]')
  })

})

describe('M4 头部 · 总时长', () => {
  it('进行中 = 「已用 X」；终态 = 纯 X（不再说"已用"，那是替它下结论）', () => {
    render({ sel: { id: 'j', status: 'running', startedAt: NOW - 3_000 } })
    expect(textOf('#m-detail-dur')).toBe('已用 3.0s')

    render({ sel: { id: 'j', status: 'succeeded', startedAt: NOW - 62_000, finishedAt: NOW } })
    expect(textOf('#m-detail-dur')).toBe('1 分 2 秒')
    expect(textOf('#m-detail-dur')).not.toContain('已用')
  })

  it('终态但缺 `finishedAt`（老记录）⇒ 用 `now` 兜底，而不是把时长算成 NaN/怪值', () => {
    render({ sel: { id: 'j', status: 'failed', startedAt: NOW - 5_000, finishedAt: null } })
    expect(textOf('#m-detail-dur')).toBe('5.0s')
  })

  it('没有 `startedAt` ⇒ 整块不渲染（不编一个「0.0s」）', () => {
    render({ sel: { id: 'j', status: 'queued', startedAt: null } })
    expect(q('#m-detail-dur')).toBeNull()
  })
})

describe('M4 头部 · 命令折叠', () => {
  it('收起 = 2 行截断，展开 = 99 行；按钮文案跟着切', () => {
    render({ cmdOpen: false })
    expect(q('#m-detail-cmd')!.className).toContain('line-clamp-2')
    expect(textOf('#m-cmd-toggle')).toBe('展开')

    render({ cmdOpen: true })
    expect(q('#m-detail-cmd')!.className).toContain('line-clamp-[99]')
    expect(textOf('#m-cmd-toggle')).toBe('收起')
  })

  it('🔴 `$ ` 前缀由组件加，而 `forge run ` **只出现一次**（老记录里它已经在 argv 里了）', () => {
    render({ command: ['./gradlew', ':app:assembleDebug'] })
    expect(textOf('#m-detail-cmd')).toBe('$ forge run ./gradlew :app:assembleDebug')
    expect(occurrences(textOf('#m-detail-cmd'), 'forge run')).toBe(1)

    // 阶段 0 起 `forgeArgv` 里**已经含** run（`fmtForgeCommand` 的兼容分支）
    render({ command: ['forge', 'run', './gradlew', 'a'] })
    expect(textOf('#m-detail-cmd')).toBe('$ forge run ./gradlew a')
    expect(occurrences(textOf('#m-detail-cmd'), 'forge run'), '拼成 forge run forge run 就是这里漏了').toBe(1)
  })

  it('没有命令（null / 空数组）⇒ **整块不渲染**，不显示一个空的 `$ forge run`', () => {
    render({ command: null })
    expect(q('#m-detail-cmd')).toBeNull()
    expect(q('#m-cmd-toggle')).toBeNull()

    render({ command: [] })
    expect(q('#m-detail-cmd')).toBeNull()
  })
})

describe('M4 头部 · 元信息行', () => {
  it('cwd 走 RTL 省略（`dir=rtl` + `<bdi>`），保证**尾部目录名**可见', () => {
    render({ sel: { id: 'j', status: 'running', cwd: '/Users/dev/work/acme-app/A1_1' } })
    const cwd = q('#m-detail-cwd')
    expect(cwd).toBeTruthy()
    expect(cwd!.getAttribute('dir'), '不设 rtl，省略号会吃尾部目录名——而那正是唯一有信息量的部分').toBe('rtl')
    expect(cwd!.querySelector('bdi')?.textContent).toBe('/Users/dev/work/acme-app/A1_1')
  })

  it('cwd 缺失 ⇒ 不渲染那一格（不写「—」占位）', () => {
    render({ sel: { id: 'j', status: 'running', cwd: null } })
    expect(q('#m-detail-cwd')).toBeNull()
    // 但 runner 那格**必须还在**：没有 cwd 不等于整行都不该出现
    expect(q('#m-detail-runner')).toBeTruthy()
  })

  it('🔴 runner 未分配时写「未分配 runner」——这一格是**总要出现**的（"没分配"本身就是信息）', () => {
    render({ sel: { id: 'j', status: 'queued', runnerName: undefined } })
    expect(textOf('#m-detail-runner')).toBe('未分配 runner')

    render({ sel: { id: 'j', status: 'running', runnerName: 'runner-mac-2' } })
    expect(textOf('#m-detail-runner')).toBe('runner runner-mac-2')
  })

  it('🔴 发起时间：今天/昨天**带前缀且带时刻**（设计稿逐字「今天 14:02」），更早补日期', () => {
    render({ sel: { id: 'j', status: 'running', startedAt: TODAY_9_05 } })
    expect(textOf('#m-detail-started')).toBe(`今天 ${hhmm(TODAY_9_05)}`)

    render({ sel: { id: 'j', status: 'running', startedAt: YESTERDAY_18_40 } })
    expect(textOf('#m-detail-started')).toBe(`昨天 ${hhmm(YESTERDAY_18_40)}`)

    // 更早（同年）⇒ `M/D HH:MM`（不带「今天/昨天」，因为那两个词已经不适用了）
    const older = new Date(NOW)
    older.setDate(older.getDate() - 6)
    older.setHours(11, 20, 0, 0)
    render({ sel: { id: 'j', status: 'running', startedAt: older.getTime() } })
    expect(textOf('#m-detail-started')).toBe(`${older.getMonth() + 1}/${older.getDate()} ${hhmm(older.getTime())}`)

    // 跨年 ⇒ **必须带年份**（不带会被读成今年）
    const lastYear = new Date(NOW)
    lastYear.setFullYear(lastYear.getFullYear() - 1)
    lastYear.setHours(8, 15, 0, 0)
    render({ sel: { id: 'j', status: 'running', startedAt: lastYear.getTime() } })
    expect(textOf('#m-detail-started')).toBe(
      `${lastYear.getFullYear()}/${lastYear.getMonth() + 1}/${lastYear.getDate()} ${hhmm(lastYear.getTime())}`,
    )

    render({ sel: { id: 'j', status: 'queued', startedAt: null } })
    expect(q('#m-detail-started'), '没有时刻就不渲染那一格，不编一个').toBeNull()
  })
})

describe('M4 头部 · 与时间线的接缝', () => {
  it('五段透传下去（`#m-steps` 在，且是 5 行）', () => {
    render()
    expect(container!.querySelectorAll('#m-steps [data-m-step-row]')).toHaveLength(5)
  })

  it('🔴 `errCode` **原样透传**给时间线（失败段副行要显示它；不在这里用它、也不从 `sel` 兜）', () => {
    render({
      errCode: 'BAD_TOKEN',
      steps: STAGE_ORDER.map((key) => ({ key, label: STAGE_LABEL[key], state: key === 'submit' ? 'failed' : 'pending', durationMs: null })),
      timings: [],
    })
    expect(container!.querySelector('[data-stage="submit"] [data-m-step-sub]')?.textContent).toBe('BAD_TOKEN')
  })
})
