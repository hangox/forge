import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { TopBarM } from './TopBarM'
import type { TopBarMProps } from './contracts'

/**
 * M1 顶栏。验收基线 14 号 §五 5.1，稳定 id 见 `docs/client/移动端稳定id约定.md` 的 M1 五行。
 *
 * 这个组件是**纯展示**的（它不 import 任何 hook），所以全部用例都用假数据构造 props
 * ——不依赖 daemon、不依赖别的模块（14 号 §4.4）。它收的 `subtitle` 已经是**拼好的文案**，
 * 三态的分支在外壳/M11 那一层；这里要钉住的是**它被原样渲染出来**
 * （拼文案的那一侧改了、这一侧跟着变，两边不一致时不该有任何东西静态报错，只能靠这条断言）。
 *
 * 🔴 两条**容易被写成"永远通过"**的断言，这里特意换成了有判别力的形式：
 * ① 「开/关只改字色」不能只断言"按钮上有个字色 class"——正确实现与"整块配色都换了"都通过。
 *    改成**两态 class 集合的差集断言**，它把"只改字色"这四个字直接编码了。
 * ② 「有进行中时脉冲」不能只断言 `animate-pulse` 在不在——空闲态也带上脉冲同样通过。
 *    所以两个态各断言一次，且差值 **恰好** 是那两个 class。
 *
 * ## 判别力实测（2026-09-13，把实现改坏、看有没有红；CLAUDE.md §㊸/§107/§114）
 *
 * | 变异 | 红的断言 |
 * |---|---|
 * | 圆点恒用 live 配色与脉冲（`live` 两边都传 `DOT_LIVE`） | 空闲态那条 |
 * | 圆点 `size-1.5`→`size-2`（改回 `.status` 的 8px 档） | 有进行中那条（**只有它**） |
 * | 返回键去掉 `showBack` 守卫（恒渲染） | 首页那条 |
 * | 顶栏 `py-2.5`→`py-2` | 「每个直接子元素 36px 档」那条 |
 * | 标题列去掉固定 `h-9` | 同上 |
 * | 铃铛两态恒用 `text-foreground` | 铃铛差集那条 |
 * | 「发起」改描边底（去掉 `bg-primary`） | 「发起」那条 |
 *
 * 每条都**只红在它该红的那一条**（没有邻居替它顶上去，也没有被上游断言先截住）。
 * ⚠️ 因此有两处是**单点承重**、下一个人删测试前要知道：
 * - 「6px」只在**有进行中**那条里断言（空闲态那条比的是两态差集，尺寸两边一样 ⇒ 看不见它）；
 * - 「56px 的构成」只在最后那条里断言（jsdom 不算布局，读不到真实高度）。
 */

;(globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT: boolean }).IS_REACT_ACT_ENVIRONMENT = true

let container: HTMLDivElement | null = null
let root: Root | null = null

afterEach(() => {
  act(() => root?.unmount())
  container?.remove()
  root = null
  container = null
})

/** 三态副行的**逐字**文案（14 号 §5.1：进度页 = jobId / 有进行中 / 空闲）。 */
const SUB_JOB = 'job_a90f33'
const SUB_ACTIVE = 'SSE 已连接 · 2 个进行中'
const SUB_IDLE = '最后一条事件 3 分钟前'

function defaults(over: Partial<TopBarMProps> = {}): TopBarMProps {
  return {
    title: 'forge 构建',
    subtitle: SUB_IDLE,
    live: false,
    showBack: false,
    notifyOn: false,
    onBack: vi.fn(),
    onToggleNotify: vi.fn(),
    onOpenTerm: vi.fn(),
    onOpenDiag: vi.fn(),
    ...over,
  }
}

/**
 * 渲染并返回容器。
 * ⚠️ 每个用例里**先卸掉上一次**：同一个用例常要渲染两次做对照（两个状态各一次），
 * 不卸的话 `querySelector` 命中的是留在文档里的**前一个**实例——断言看起来"没变"，
 * 实际是根本没看新的那个。
 */
function render(props: Partial<TopBarMProps> = {}): HTMLDivElement {
  act(() => root?.unmount())
  container?.remove()
  container = document.createElement('div')
  document.body.appendChild(container)
  root = createRoot(container)
  act(() => {
    root?.render(<TopBarM {...defaults(props)} />)
  })
  return container
}

function need(el: Element | null, id: string): HTMLElement {
  if (!el) throw new Error(`找不到 #${id}`)
  return el as HTMLElement
}

/** class 集合（`className` 拆词），用于差集断言——比 `toContain` 更能表达"只有它不同"。 */
function classesOf(el: Element): Set<string> {
  return new Set((el.getAttribute('class') || '').split(/\s+/).filter(Boolean))
}

function diff(a: Set<string>, b: Set<string>): string[] {
  return [...a].filter((c) => !b.has(c)).concat([...b].filter((c) => !a.has(c))).sort()
}

describe('M1 顶栏 · 标题与返回键（§5.1）', () => {
  it('首页：标题逐字「forge 构建」，且**不渲染**返回键（是"不存在"，不是"隐藏"）', () => {
    const c = render({ title: 'forge 构建', showBack: false })
    expect(need(c.querySelector('#m-title'), 'm-title').textContent).toBe('forge 构建')
    // 14 号 §五 5.6 那条 v2 返工过的判据：`hidden`/`display:none` 时探针两种状态都查得到，
    // 于是"该不该出现"没有被任何断言表达。这里要的是查不到。
    expect(c.querySelector('#m-back'), '首页不该有返回键').toBeNull()
  })

  it('进度页：标题 = `<project> · <folder>`，返回键 36×36 且点击回调一次', () => {
    const onBack = vi.fn()
    const c = render({ title: 'acme_iOS · A1_1', showBack: true, onBack })
    expect(need(c.querySelector('#m-title'), 'm-title').textContent).toBe('acme_iOS · A1_1')
    const back = need(c.querySelector('#m-back'), 'm-back')
    expect(classesOf(back).has('size-9'), '返回键 36×36（id 约定里验收要读这一格）').toBe(true)
    act(() => back.click())
    expect(onBack).toHaveBeenCalledTimes(1)
  })
})

describe('M1 顶栏 · 副行三态与连接圆点（§5.1）', () => {
  it('三态文案逐字原样渲染（这一层不做任何加工/截断）', () => {
    const c = render({ subtitle: SUB_JOB })
    expect(need(c.querySelector('#m-sub'), 'm-sub').textContent).toBe(SUB_JOB)
    const c2 = render({ subtitle: SUB_ACTIVE })
    expect(need(c2.querySelector('#m-sub'), 'm-sub').textContent).toBe(SUB_ACTIVE)
    const c3 = render({ subtitle: SUB_IDLE })
    expect(need(c3.querySelector('#m-sub'), 'm-sub').textContent).toBe(SUB_IDLE)
  })

  it('有进行中（live）：圆点 6px、ok 绿、脉冲，data-state=live', () => {
    const c = render({ live: true })
    const dot = need(c.querySelector('#m-live-dot'), 'm-live-dot')
    expect(dot.dataset.state).toBe('live')
    const cls = classesOf(dot)
    // 尺寸写死 6px（`size-1.5`），**不是** `lib/status.ts` 的 `.status` 基类（那个是 8px）
    // ——设计稿这里是 6px，而 `.status` 还带 `self-center` 等无关样式。
    expect(cls.has('size-1.5'), '圆点必须是 6px').toBe(true)
    expect(cls.has('bg-ok')).toBe(true)
    expect(cls.has('animate-pulse')).toBe(true)
    expect(cls.has('bg-muted-foreground')).toBe(false)
  })

  it('🔴 空闲（live=false）：data-state=idle、灰点、**不脉冲**；且两态差集恰好是配色+脉冲', () => {
    const live = need(render({ live: true }).querySelector('#m-live-dot'), 'm-live-dot')
    const idle = need(render({ live: false }).querySelector('#m-live-dot'), 'm-live-dot')
    expect(idle.dataset.state).toBe('idle')
    expect(classesOf(idle).has('bg-muted-foreground')).toBe(true)
    // "空闲时那个点不该动"——脉冲会被读成"还在跑"（PC 侧 connBadge 断连态同一条理由）。
    expect(classesOf(idle).has('animate-pulse')).toBe(false)
    // 差集断言：两态之间**只有**这三样不同。多出第四样 ⇒ 说明有别的样式跟着状态变了，
    // 而"颜色只是表现"（约定 ③）要求状态只进 data-state。
    expect(diff(classesOf(live), classesOf(idle))).toEqual(
      ['animate-pulse', 'bg-muted-foreground', 'bg-ok'].sort(),
    )
  })
})

describe('M1 顶栏 · 铃铛（§5.1「开/关只改字色」）', () => {
  it('aria-pressed / data-state 随开关变，点击回调一次', () => {
    const onToggleNotify = vi.fn()
    const on = need(render({ notifyOn: true, onToggleNotify }).querySelector('#m-notify'), 'm-notify')
    expect(on.getAttribute('aria-pressed')).toBe('true')
    expect(on.dataset.state).toBe('on')
    act(() => on.click())
    expect(onToggleNotify).toHaveBeenCalledTimes(1)

    const off = need(render({ notifyOn: false }).querySelector('#m-notify'), 'm-notify')
    expect(off.getAttribute('aria-pressed')).toBe('false')
    expect(off.dataset.state).toBe('off')
  })

  it('🔴 两态 class 的差集**只有字色**（底色/边框/尺寸一律不变）', () => {
    const on = need(render({ notifyOn: true }).querySelector('#m-notify'), 'm-notify')
    const off = need(render({ notifyOn: false }).querySelector('#m-notify'), 'm-notify')
    // 设计稿：`color: var(--foreground) | var(--muted-foreground)`，两态底都是 `--background`。
    // 只断言"有字色 class"是没有判别力的（把底色也一起换掉同样通过），所以断差集。
    expect(diff(classesOf(on), classesOf(off))).toEqual(['text-foreground', 'text-muted-foreground'].sort())
    expect(classesOf(on).has('bg-background')).toBe(true)
    expect(classesOf(off).has('bg-background')).toBe(true)
  })
})

describe('M1 顶栏 · 发起按钮与整体尺寸（§5.1）', () => {
  it('「发起」：primary 实底 + 终端图标，点击回调一次', () => {
    const onOpenTerm = vi.fn()
    const c = render({ onOpenTerm })
    const btn = need(c.querySelector('#m-open-term'), 'm-open-term')
    expect(btn.textContent).toBe('发起')
    const cls = classesOf(btn)
    expect(cls.has('bg-primary'), '设计稿是 primary **实底**，不是描边').toBe(true)
    expect(cls.has('text-primary-foreground')).toBe(true)
    expect(cls.has('h-9'), '高 36px').toBe(true)
    expect(btn.querySelector('svg'), '终端图标').not.toBeNull()
    act(() => btn.click())
    expect(onOpenTerm).toHaveBeenCalledTimes(1)
  })

  it('「排障」：描边图标按钮，点击回调一次（设计稿 §11.1 的移动端入口）', () => {
    const onOpenDiag = vi.fn()
    const c = render({ onOpenDiag })
    const btn = need(c.querySelector('#m-diag'), 'm-diag')
    const cls = classesOf(btn)
    // 形态与「发起」互斥：发起是 primary **实底**，排障是描边（同一个顶栏里不能有两个实底，
    // 用户会以为都是主操作）。这两条一起才判得出来——只断言排障"有边框"是没有判别力的。
    expect(cls.has('bg-primary'), '排障不是主操作：不实底').toBe(false)
    expect(cls.has('border-border'), '描边').toBe(true)
    expect(cls.has('bg-background')).toBe(true)
    expect(btn.querySelector('svg'), '图标').not.toBeNull()
    act(() => btn.click())
    expect(onOpenDiag).toHaveBeenCalledTimes(1)
  })

  it('🔴 顶栏每一个直接子元素都是 36px 档（56px = padding 10×2 + 36 的那一半）', () => {
    const c = render({ showBack: true })
    const header = need(c.querySelector('#m-header'), 'm-header')
    expect(header.getAttribute('class') || '').toContain('py-2.5')
    expect(header.getAttribute('class') || '').toContain('px-3.5')
    const kids = [...header.children]
    // 五格：返回 / 标题列 / 铃铛 / 排障 / 发起（「排障」是设计稿 §11.1 的移动端入口，
    // 与 PC 顶栏那个同宽同高——**加这一格时行高不变**，所以下面那条 36px 遍历要跟着数它）。
    expect(kids.length, '进度页五格：返回 / 标题列 / 铃铛 / 排障 / 发起').toBe(5)
    for (const k of kids) {
      const cls = classesOf(k)
      expect(
        cls.has('size-9') || cls.has('h-9'),
        `顶栏直接子元素必须是 36px 档，否则行高不再是 56px：${(k as HTMLElement).id || k.tagName} = ${k.getAttribute('class')}`,
      ).toBe(true)
    }
    // ⚠️ 56px 本身要浏览器排版才算得出来（jsdom 不算布局），这一条钉的是它的**构成**；
    // 实际高度由 visual-qa 在真视口量（id 约定：`#m-header` 验收读"高度、padding"）。
  })
})
