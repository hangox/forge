import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { Sidebar, SidebarResizer, SIDEBAR_DEFAULT_WIDTH, SIDEBAR_RECENT, useSidebarWidth } from './Sidebar'
import { SIDEBAR_WIDTH_KEY } from '@/lib/viewport'
import type { Job } from '@/lib/types'

/**
 * 侧栏（阶段 2F）。
 *
 * 判据分三层，**刻意分开**：
 * - 搜索/筛选/空态：用户能直接看见的行为（这一层）
 * - 趋势条/成功率/平均耗时的**算法**：在 `lib/status.test.ts`（纯函数，那边逐条验口径）
 * - 页面级接线（选中 ↔ 展开、URL）：在 `App.test.tsx`
 *
 * ⚠️ 断言一律用**与配色/文案无关的钩子**（`data-filter` / `data-cwd-toggle` /
 * `data-trend` / `data-status` / `data-stale-badge`），不嗅 class 也不整句 `textContent`
 * ——不然"改个配色/改个措辞"和"功能坏了"在失败信息里长得一样。
 */

;(globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT: boolean }).IS_REACT_ACT_ENVIRONMENT = true

const NOW = new Date(2026, 8, 11, 15, 0, 0).getTime()

const job = (over: Partial<Job> & { id: string }): Job => ({ lastEventAt: NOW - 1000, ...over })

/** 两个项目、三个工作目录的一条可控数据集。 */
const JOBS: Job[] = [
  job({ id: 'j_run', project: 'alpha', cwd: '/ws/a', status: 'running', command: ['./gradlew', 'assembleA'], startedAt: NOW - 1000 }),
  job({ id: 'j_ok', project: 'alpha', cwd: '/ws/a', status: 'succeeded', command: ['./gradlew', 'assembleA'], startedAt: NOW - 100_000, finishedAt: NOW - 40_000 }),
  job({ id: 'j_bad', project: 'alpha', cwd: '/ws/b', status: 'failed', command: ['./gradlew', 'testB'], startedAt: NOW - 200_000, finishedAt: NOW - 190_000 }),
  job({ id: 'j_ok2', project: 'beta', cwd: '/ws/c', status: 'succeeded', command: ['xcodebuild', 'build'], startedAt: NOW - 300_000, finishedAt: NOW - 240_000 }),
]

let container: HTMLDivElement | null = null
let root: Root | null = null

afterEach(() => {
  act(() => root?.unmount())
  container?.remove()
  root = null
  container = null
  // 🔴 排序模式**记忆在 localStorage**（`forge.ui.sideSort`）⇒ 不清会让一条用例选的模式
  // 泄漏到下一条，而"下一条按分组渲染"看起来完全正常（它只是碰巧用了上一条的模式）。
  window.localStorage.clear()
  vi.restoreAllMocks()
})

/** 挂载前先写死排序模式（默认是 `recent` 平铺；要验分组就得先选择 `project`）。 */
function setSort(mode: 'recent' | 'project'): void {
  window.localStorage.setItem('forge.ui.sideSort', mode)
}

/** 「管理构建历史」相关 prop 的默认值——大多数既有用例不关心它们，只有专门测这块的
 * describe 块会用 `over` 覆盖。空 `Set`/空 prefs：默认没有任何隐藏/删除标记。 */
function emptyPrefsApi(): Parameters<typeof Sidebar>[0]['prefsApi'] {
  return {
    prefs: { hiddenProjects: [], hiddenCwds: [] },
    loaded: true,
    hideProject: vi.fn(),
    unhideProject: vi.fn(),
    hideCwd: vi.fn(),
    unhideCwd: vi.fn(),
  }
}

function render(jobs: Job[] = JOBS, over: Partial<Parameters<typeof Sidebar>[0]> = {}): void {
  container = document.createElement('div')
  document.body.appendChild(container)
  root = createRoot(container)
  act(() => {
    root?.render(
      <Sidebar
        jobs={jobs}
        phase="ready"
        routeProject={null}
        selected={null}
        width={340}
        now={NOW}
        onSelect={vi.fn()}
        onProject={vi.fn()}
        ask={vi.fn(async () => true)}
        toast={vi.fn()}
        refreshJobs={vi.fn()}
        prefsApi={emptyPrefsApi()}
        deletedIds={new Set()}
        onDeleteJob={vi.fn()}
        onOpenHidden={vi.fn()}
        onOpenTrash={vi.fn()}
        {...over}
      />,
    )
  })
}

const $ = (sel: string): HTMLElement | null => document.querySelector(sel)
const $$ = (sel: string): HTMLElement[] => Array.from(document.querySelectorAll(sel))
const text = (sel: string): string => $(sel)?.textContent ?? ''

const click = (sel: string): void => {
  const el = $(sel)
  if (!el) throw new Error(`找不到 ${sel}`)
  act(() => {
    el.dispatchEvent(new MouseEvent('click', { bubbles: true }))
  })
}

function type(sel: string, value: string): void {
  const el = $(sel) as HTMLInputElement
  if (!el) throw new Error(`找不到 ${sel}`)
  act(() => {
    // React 受控 input：改 value 要一起派发 input 事件，否则 state 不会更新
    const setter = Object.getOwnPropertyDescriptor(window.HTMLInputElement.prototype, 'value')?.set
    setter?.call(el, value)
    el.dispatchEvent(new Event('input', { bubbles: true }))
  })
}

/** 侧栏里当前渲染出的 job id（新→旧无所谓，只要集合对）。 */
const jobIds = (): string[] => $$('.job').map((e) => e.getAttribute('title') ?? '')

describe('搜索与筛选', () => {
  it('「按项目」模式：两个项目分组都在，卡片默认是收起的（设计稿：概览在卡上、明细展开才有）', () => {
    // ⚠️ 这条原来假定**默认就是分组**。设计稿把默认改成了 `recent`（平铺）⇒
    // 验分组语义必须先显式选择「按项目」（`setSort`），否则测的是另一套版式。
    setSort('project')
    render()
    // ⚠️ 这里原来写的是 `expect($$('.group-project').map(…)).toBeTruthy()` ——
    // **恒真**（非空数组永远是 truthy），等于什么都没断言。改成真的比内容。
    expect($$('[data-project]').map((e) => e.getAttribute('data-project'))).toEqual(['alpha', 'beta'])
    expect($$('[data-cwd-toggle]').length, '三个工作目录 → 三张卡').toBe(3)
    expect($$('.job').length, '默认收起时一条 job 行都不渲染').toBe(0)
  })

  it('点卡片展开 ⇒ 该目录的 job 行出现；再点 ⇒ 收起', () => {
    render()
    click('[data-cwd-toggle="/ws/a"]')
    expect(jobIds().sort()).toEqual(['j_ok', 'j_run'])
    click('[data-cwd-toggle="/ws/a"]')
    expect($$('.job').length).toBe(0)
  })

  it('搜索命令词 ⇒ 只剩命中的目录卡', () => {
    render()
    type('#sidebar-search', 'xcodebuild')
    expect($$('[data-cwd-toggle]').map((e) => e.getAttribute('data-cwd-toggle'))).toEqual(['/ws/c'])
  })

  it('搜索项目名/目录名同样命中，且大小写不敏感', () => {
    render()
    type('#sidebar-search', 'ALPHA')
    expect($$('[data-cwd-toggle]').length).toBe(2)
    type('#sidebar-search', '/ws/b')
    expect($$('[data-cwd-toggle]').map((e) => e.getAttribute('data-cwd-toggle'))).toEqual(['/ws/b'])
  })

  it('🔴 搜不到 ⇒ 「没有匹配的构建」（不是空白页，也不该说"还没有构建"）', () => {
    render()
    type('#sidebar-search', '不存在的词')
    expect($('#sidebar-no-results')?.textContent).toBe('没有匹配的构建')
    expect($$('[data-cwd-toggle]').length).toBe(0)
  })

  it('筛选 chip：点「失败」只剩失败的那张卡', () => {
    render()
    click('[data-filter="failed"]')
    expect($$('[data-cwd-toggle]').map((e) => e.getAttribute('data-cwd-toggle'))).toEqual(['/ws/b'])
  })

  it('筛选 chip 的高亮用 aria-pressed（不嗅背景色）', () => {
    render()
    expect($('[data-filter="all"]')?.getAttribute('aria-pressed')).toBe('true')
    click('[data-filter="succeeded"]')
    expect($('[data-filter="all"]')?.getAttribute('aria-pressed')).toBe('false')
    expect($('[data-filter="succeeded"]')?.getAttribute('aria-pressed')).toBe('true')
  })

  it('🔴 chip 的计数算在**已按搜索过滤**的列表上（否则搜完还显示全量条数，点进去对不上）', () => {
    render()
    expect(text('[data-filter="all"]')).toContain('4')
    type('#sidebar-search', 'xcodebuild') // 只剩 1 条
    expect(text('[data-filter="all"]'), '搜索后「全部」应变成 1').toContain('1')
    expect(text('[data-filter="succeeded"]')).toContain('1')
    expect(text('[data-filter="failed"]')).toContain('0')
  })

  it('路由过滤（`/<project>`）先于搜索：只看 beta 时 alpha 的卡不出现', () => {
    render(JOBS, { routeProject: 'beta' })
    expect($$('[data-cwd-toggle]').map((e) => e.getAttribute('data-cwd-toggle'))).toEqual(['/ws/c'])
    // 🔴 这条断言 2026-09-12 **反向改写过**（原断言要求这里有「← 全部项目」那一行）。
    // 依据：visual-qa Q2 —— 设计稿的侧栏没有这一行；退出项目过滤的出口是页头的「总览」。
    // 保留一条**反向**断言，是为了让"有人又把它加回来"当场变红，而不是静默多出一行。
    expect($('.all-link'), '侧栏里不该再有「← 全部项目」（出口在页头「总览」）').toBeNull()
  })

  it('点项目组头调用 onProject（既有行为：点项目名 = 只看这个项目）', () => {
    const onProject = vi.fn()
    setSort('project')
    render(JOBS, { onProject })
    click('.group-project[data-project="alpha"]')
    expect(onProject).toHaveBeenCalledWith('alpha')
  })
})

describe('排序切换（设计稿 v2 `:90-96` / `:582-587`）', () => {
  const cwdTitles = (): (string | null)[] => $$('[data-cwd]').map((e) => e.getAttribute('data-cwd'))
  const segOf = (m: string): HTMLElement | null => $(`[data-sidesort="${m}"]`)

  it('🔴 默认 `recent`：**平铺**（没有项目组头），且每张卡显示所属项目名小字', () => {
    render()
    expect($$('[data-project]'), '平铺模式不该有项目组头').toEqual([])
    // 平铺时行内才显示项目名（设计稿 `:111`）；这是它与组模式唯一的可见差别之一
    expect($$('[data-cwd-project]').map((e) => e.textContent)).toEqual(['alpha', 'alpha', 'beta'])
  })

  /**
   * 裁定 (b) 在 PC 侧的对称落地：容器的稳定锚点是 `data-group`（**两个模式都在**），
   * 值取模式标识；`data-project` 保持"只有真项目才有"。
   *
   * 🔴 它防的是"查不到 = 没渲染"这一族：照 `data-project` 判"侧栏有没有分组"，
   * 在**默认（平铺）模式**下恒为 0——而默认模式恰恰是绝大多数截图/冒烟场景。
   */
  it('🔴 (b) `data-group` 两态都在，值不是合成键 `__recent`', () => {
    render()
    const flat = $$('[data-group]')
    expect(flat.length, '平铺模式：合成组的容器也要查得到').toBe(1)
    expect(flat[0].getAttribute('data-group')).toBe('recent')
    expect(flat[0].getAttribute('data-group'), '合成键不许进 DOM').not.toBe('__recent')
    // 同一份 DOM 里：容器锚点在、项目名不在（后者缺席是语义正确的）
    expect($$('[data-project]').length).toBe(0)

    click('[data-sidesort="project"]')
    const grouped = $$('[data-group]')
    expect(grouped.map((e) => e.getAttribute('data-group')), '值随模式变').toEqual(['project', 'project'])
    expect($$('[data-project]').length, '分组模式下才有真项目名').toBe(2)
  })

  it('🔴 平铺按「该目录最近一条构建的位置」排（不是按项目或目录名字典序）', () => {
    render()
    // fixture：/ws/a 最近（NOW-1s）、/ws/b 居中、/ws/c 最旧
    expect(cwdTitles()).toEqual(['/ws/a', '/ws/b', '/ws/c'])
  })

  it('点「按项目」⇒ 出现组头、项目名小字消失，并**写进 localStorage**', () => {
    render()
    click('[data-sidesort="project"]')
    expect($$('[data-project]').map((e) => e.getAttribute('data-project'))).toEqual(['alpha', 'beta'])
    expect($$('[data-cwd-project]'), '组模式下项目名在组头，行内不再重复').toEqual([])
    expect(window.localStorage.getItem('forge.ui.sideSort')).toBe('project')
  })

  it('🔴 记忆生效：先选「按项目」再重新挂载，仍是分组（不会被默认值盖回去）', () => {
    render()
    click('[data-sidesort="project"]')
    act(() => root?.unmount())
    container?.remove()
    render()
    expect($$('[data-project]').map((e) => e.getAttribute('data-project'))).toEqual(['alpha', 'beta'])
  })

  it('两态的 `aria-pressed` 与选中态互相排斥', () => {
    render()
    expect(segOf('recent')?.getAttribute('aria-pressed')).toBe('true')
    expect(segOf('project')?.getAttribute('aria-pressed')).toBe('false')
    click('[data-sidesort="project"]')
    expect(segOf('recent')?.getAttribute('aria-pressed')).toBe('false')
    expect(segOf('project')?.getAttribute('aria-pressed')).toBe('true')
    // 再点回「最近活动」⇒ 平铺 + 写回 recent（两态都能来回）
    click('[data-sidesort="recent"]')
    expect($$('[data-project]')).toEqual([])
    expect(window.localStorage.getItem('forge.ui.sideSort')).toBe('recent')
  })

  it('🔴 裁定 C4：平铺模式只列**当前筛选下有可见 job**的目录', () => {
    render()
    expect(cwdTitles().length, '前置：三个目录都有可见记录').toBe(3)
    // 用筛选把 /ws/a、/ws/c 的记录全滤掉（只剩 /ws/b 的 failed）
    click('[data-filter="failed"]')
    expect(cwdTitles(), '没可见记录的目录不该被塞进平铺列表').toEqual(['/ws/b'])
    // 组模式下同一件事也要成立（两种模式共用同一个"可见"口径）
    click('[data-sidesort="project"]')
    expect(cwdTitles()).toEqual(['/ws/b'])
  })

  it('搜索同理：搜不到任何记录 ⇒ 平铺列表空 + 出「没有匹配的构建」', () => {
    render()
    type('#sidebar-search', '不存在的词')
    expect(cwdTitles()).toEqual([])
    expect($('#sidebar-no-results')).toBeTruthy()
  })
})

describe('工作目录卡上的三个数字', () => {
  it('趋势条一格一条已结论的构建，用 data-trend 表达语义', () => {
    render()
    // /ws/a：1 条 running（无结论，不画）+ 1 条 succeeded ⇒ 只有一格
    const a = $('[data-cwd="/ws/a"]')
    expect(Array.from(a?.querySelectorAll('[data-trend]') ?? []).map((e) => e.getAttribute('data-trend'))).toEqual(['ok'])
    const b = $('[data-cwd="/ws/b"]')
    expect(Array.from(b?.querySelectorAll('[data-trend]') ?? []).map((e) => e.getAttribute('data-trend'))).toEqual(['failed'])
    const c = $('[data-cwd="/ws/c"]')
    expect(Array.from(c?.querySelectorAll('[data-trend]') ?? []).map((e) => e.getAttribute('data-trend'))).toEqual(['ok'])
  })

  it('🔴 进行中的构建**不进**趋势条（没有结论的东西不该画进去）', () => {
    render()
    // /ws/a 有 1 条 running + 1 条 succeeded ⇒ 趋势条只有 1 格
    expect($('[data-cwd="/ws/a"]')?.querySelectorAll('[data-trend]').length).toBe(1)
  })

  it('成功率按同一批算；一条结论都没有的目录显示「—」', () => {
    render([job({ id: 'only_run', project: 'p', cwd: '/ws/z', status: 'running', startedAt: NOW - 1000 })])
    const card = $('[data-cwd="/ws/z"]')
    expect(card?.textContent).toContain('—')
  })

  it('平均耗时只算成功构建（失败那次不拉偏均值）', () => {
    render()
    // /ws/a：只有 j_ok 是成功的，耗时 60s ⇒ 「1 分 0 秒」
    expect($('[data-cwd="/ws/a"]')?.textContent).toContain('1 分 0 秒')
  })

  it('卡片上那行摘要是「状态 · 命令 · 时间」（全来自 meta，不看事件流）', () => {
    render()
    const t = $('[data-cwd="/ws/a"]')?.textContent ?? ''
    expect(t).toContain('构建中')
    expect(t).toContain('assembleA')
  })
})

describe('空态与底栏', () => {
  /**
   * 🔴 `jobs.length === 0` 分不开「还没拉到」和「确实没有」——首帧就是 `[]`。
   * 而 daemon 拉不到时那句话会**一直挂着**，还附一条错的指路。
   */
  it('🔴 还没拉到 ⇒ 说「正在读取」，**不许**说「还没有工作目录」', () => {
    render([], { phase: 'loading' })
    expect(document.body.textContent).toContain('正在读取构建记录')
    expect(document.body.textContent, '还没加载完时说"还没有工作目录"是假话').not.toContain('还没有工作目录')
  })

  it('🔴 拉不到 ⇒ 说「读不到构建记录」并给对指路', () => {
    render([], { phase: 'unreachable' })
    expect(document.body.textContent).toContain('读不到构建记录')
    expect(document.body.textContent).toContain('daemon 没就绪')
    expect(document.body.textContent).not.toContain('还没有工作目录')
    expect(document.body.textContent, '这时不该让用户"去跑一次 forge"').not.toContain('这里就会出现该目录的卡片')
  })

  it('从未有记录 ⇒ 「还没有工作目录」，且底栏是 0 条', () => {
    render([])
    expect(document.body.textContent).toContain('还没有工作目录')
    expect(text('#sidebar-usage')).toContain('0')
    expect($$('[data-cwd-toggle]').length).toBe(0)
  })

  it('底栏条数是真实记录数（不是筛选后的数）', () => {
    render()
    expect(text('#sidebar-usage')).toContain('4')
    click('[data-filter="failed"]')
    expect(text('#sidebar-usage'), '筛选只影响列表，不该改底栏的总数').toContain('4')
  })

  it('底栏「清理」本阶段是禁用的，且说得出原因', () => {
    render()
    const btn = $('#cleanup-btn') as HTMLButtonElement
    expect(btn.disabled).toBe(true)
    expect(btn.title).toBe('尚未开放')
  })

  it('🔴 底栏说明里写清了自动回收上限（那是真实常量，不是编的）', () => {
    render()
    expect($('#sidebar-usage')?.getAttribute('title')).toBe('自动回收上限：1GB / 50 条 / 7 天')
  })
})

describe('展开区的两个按钮', () => {
  it('有可重跑命令的目录 ⇒ 「↻ 上次命令」可用（data-gb 钩子保持）', () => {
    render()
    click('[data-cwd-toggle="/ws/a"]')
    expect($('button[data-gb]')).toBeTruthy()
  })

  it('🔴 目录里没有带命令的记录 ⇒ 按钮**禁用并说明原因**，不是凭空消失', () => {
    render([job({ id: 'nocmd', project: 'p', cwd: '/ws/z', startedAt: NOW - 1000 })])
    click('[data-cwd-toggle="/ws/z"]')
    expect($('button[data-gb]'), '没有命令就不该出现可点的重跑按钮').toBeNull()
    const disabled = $$('button').find((b) => b.textContent?.includes('上次命令'))
    expect(disabled, '要有一个禁用态的按钮占位（凭空消失会让人以为界面坏了）').toBeTruthy()
    expect((disabled as HTMLButtonElement).disabled).toBe(true)
  })

  it('「▶ 新构建」本阶段禁用 + title「尚未开放」（阶段 3 才接）', () => {
    render()
    click('[data-cwd-toggle="/ws/a"]')
    const btn = $('#new-build-sidebar') as HTMLButtonElement
    expect(btn.disabled).toBe(true)
    expect(btn.title).toBe('尚未开放')
  })
})

describe('「还有 N 条」折叠', () => {
  it(`一个目录超过 ${SIDEBAR_RECENT} 条时先显示 ${SIDEBAR_RECENT} 条，其余折叠`, () => {
    const many: Job[] = Array.from({ length: SIDEBAR_RECENT + 3 }, (_, i) =>
      job({ id: `m${i}`, project: 'p', cwd: '/ws/many', status: 'succeeded', startedAt: NOW - i * 1000, finishedAt: NOW - i * 1000 + 500 }),
    )
    render(many)
    click('[data-cwd-toggle="/ws/many"]')
    expect($$('.job').length).toBe(SIDEBAR_RECENT)
    const more = $$('button').find((b) => b.textContent?.includes('还有'))
    expect(more?.textContent).toContain(`还有 ${3} 条`)
    act(() => {
      more?.dispatchEvent(new MouseEvent('click', { bubbles: true }))
    })
    expect($$('.job').length, '展开后全部可见（记录不该有不可达的）').toBe(SIDEBAR_RECENT + 3)
  })

  it(`不超过 ${SIDEBAR_RECENT} 条时没有「还有 N 条」`, () => {
    render()
    click('[data-cwd-toggle="/ws/a"]')
    expect($$('button').some((b) => b.textContent?.includes('还有'))).toBe(false)
  })
})

describe('拖拽调宽（既有实现，本轮不重做，只确认没被删掉）', () => {
  // ⚠️ `SidebarResizer` 是**独立导出的组件**（由外壳渲染在 Sidebar 旁边），不在 Sidebar 内部
  // ——第一次写这条时只渲染了 `<Sidebar>`，`#sidebar-resizer` 恒为 null，看起来像"拖拽条被删了"。
  function renderWithResizer(): void {
    container = document.createElement('div')
    document.body.appendChild(container)
    root = createRoot(container)
    act(() => {
      root?.render(
        <>
          <Sidebar
            jobs={JOBS}
            phase="ready"
            routeProject={null}
            selected={null}
            width={340}
            now={NOW}
            onSelect={vi.fn()}
            onProject={vi.fn()}
            ask={vi.fn(async () => true)}
            toast={vi.fn()}
            refreshJobs={vi.fn()}
            prefsApi={emptyPrefsApi()}
            deletedIds={new Set()}
            onDeleteJob={vi.fn()}
            onOpenHidden={vi.fn()}
            onOpenTrash={vi.fn()}
          />
          <SidebarResizer width={340} setWidth={vi.fn()} />
        </>,
      )
    })
  }

  it('拖拽条还在（与 Sidebar 并列渲染），且是可访问的 separator', () => {
    renderWithResizer()
    const r = $('#sidebar-resizer')
    expect(r, '拖拽条必须还在（本轮明确保留，不重做）').toBeTruthy()
    expect(r?.getAttribute('role')).toBe('separator')
    expect(r?.getAttribute('aria-orientation')).toBe('vertical')
  })

  it('宽度由 props 决定（拖拽状态由外壳持有）', () => {
    renderWithResizer()
    expect($('#sidebar')?.getAttribute('style')).toContain('340px')
  })
})

/**
 * 默认宽度（visual-qa M10）。
 *
 * 🔴 单独立一条、并**直接钉设计稿那个数**：默认值原来写在 `useState` 的初始化闭包里，
 * 只有"localStorage 里没存过宽度"的那一次会命中它 ⇒ 测试与审阅都看不见 340 这个数，
 * 于是一个「设计稿说 280、代码是 340」的偏差可以一直躺着（本轮它就是这么被报出来的）。
 */
describe('默认宽度', () => {
  /** 钩子的探针：默认值只在 `useSidebarWidth` 内部，没有组件就取不到它。 */
  function WidthProbe() {
    const { width } = useSidebarWidth()
    return <span id="probe-w">{width}</span>
  }

  function renderProbe(): void {
    container = document.createElement('div')
    document.body.appendChild(container)
    root = createRoot(container)
    act(() => {
      root?.render(<WidthProbe />)
    })
  }

  it(`🔴 没存过宽度时用设计稿的 ${SIDEBAR_DEFAULT_WIDTH}px`, () => {
    localStorage.removeItem(SIDEBAR_WIDTH_KEY)
    renderProbe()
    expect(text('#probe-w')).toBe(String(SIDEBAR_DEFAULT_WIDTH))
    expect(SIDEBAR_DEFAULT_WIDTH, '设计稿给的是 280，不是 340').toBe(280)
  })

  it('存过就用存的（默认值不覆盖用户拖出来的宽度）', () => {
    localStorage.setItem(SIDEBAR_WIDTH_KEY, '312')
    renderProbe()
    expect(text('#probe-w')).toBe('312')
  })
})

/**
 * 「管理构建历史」MVP v1：三处 `⋯` 菜单 + 隐藏 + 删除入口的接线。
 *
 * ⚠️ radix `DropdownMenu` 在 jsdom 下的开合先做一条**探针**验证（"点了触发器菜单项真的
 * 出现在 DOM 里"），再在此基础上写行为断言——不要凭"用了 radix 应该没问题"的假设直接堆用例
 * （§74 那一族：实验条件必须真的满足生产条件）。
 */
describe('管理构建历史：⋯ 菜单', () => {
  /** 记录行「⋯」触发器：`[data-id]` 容器内、`title="更多"` 的按钮（`HistoryMenuTrigger` 的 `label`）。 */
  const rowTrigger = (id: string): HTMLElement | null => $(`[data-id="${id}"] button[title="更多"]`)
  const cwdTrigger = (cwd: string): HTMLElement | null => $(`[data-cwd="${cwd}"] button[title="管理此目录"]`)
  const projectTrigger = (project: string): HTMLElement | null =>
    $(`button[data-project="${project}"]`)?.parentElement?.querySelector('button[title="管理此项目"]') ?? null

  /**
   * 🔴 radix `DropdownMenuTrigger` 的打开逻辑绑在 `onPointerDown`（鼠标）与
   * `onKeyDown`（Enter/Space/ArrowDown，键盘）——**不是 `onClick`**
   * （`@radix-ui/react-dropdown-menu/dist/index.mjs` 的 `DropdownMenuTrigger` 实现，
   * `context.onOpenToggle()` 挂在这两个事件上）。jsdom 下派发裸 `MouseEvent('click')`
   * 不会触发它——第一版直接这么写，四条断言全部因为"菜单没真的打开"而失败
   * （§74：实验条件必须真的满足生产条件，不能假设"用了 radix 应该没问题"）。
   * 键盘路径不依赖 `PointerEvent`/`event.button` 这类 jsdom 支持不完整的东西，最稳。
   */
  function openMenu(sel: string): void {
    const el = $(sel)
    if (!el) throw new Error(`找不到 ${sel}`)
    act(() => {
      el.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true }))
    })
  }

  /** 打开菜单后选一项——菜单项走 radix 自己的 `onSelect`（`role="menuitem"` 上的点击/键盘都会
   * 触发），裸 `click()` 在这条链路上是有效的（不像触发器本身依赖 pointerdown）。 */
  function chooseItem(text: string): void {
    const item = $$('[data-slot="dropdown-menu-item"]').find((e) => e.textContent?.includes(text))
    if (!item) throw new Error(`菜单里找不到「${text}」`)
    act(() => item.dispatchEvent(new MouseEvent('click', { bubbles: true })))
  }

  it('🔴 探针：打开记录行「⋯」菜单，菜单项真的出现在 DOM 里（先验证 radix 在这个测试环境里能开合）', () => {
    render()
    click('[data-cwd-toggle="/ws/a"]') // 展开卡片才有记录行
    expect(rowTrigger('j_ok'), '记录行的「⋯」触发器必须存在').toBeTruthy()
    expect($$('[data-slot="dropdown-menu-item"]').length, '还没点开，菜单项不该已经在 DOM 里').toBe(0)
    openMenu(`[data-id="j_ok"] button[title="更多"]`)
    const items = $$('[data-slot="dropdown-menu-item"]').map((e) => e.textContent)
    expect(items.some((t) => t?.includes('删除这条记录'))).toBe(true)
    expect(items.some((t) => t?.includes('复制 jobId'))).toBe(true)
  })

  it('点「⋯」不会连带触发行选中（stopPropagation 生效，鼠标点击路径）', () => {
    const onSelect = vi.fn()
    render(JOBS, { onSelect })
    click('[data-cwd-toggle="/ws/a"]')
    click(`[data-id="j_ok"] button[title="更多"]`) // 鼠标点击不会打开菜单，但必须验证它也不会误触发外层选中
    expect(onSelect, '点「⋯」不该顺带选中这条记录').not.toHaveBeenCalled()
  })

  it('点「⋯」不会连带触发目录卡展开/收起（stopPropagation 生效，鼠标点击路径）', () => {
    render()
    expect($$('[data-cwd-toggle]').length).toBe(3) // 默认收起
    expect(cwdTrigger('/ws/a'), '目录卡的「⋯」触发器必须存在').toBeTruthy()
    click('[data-cwd="/ws/a"] button[title="管理此目录"]')
    expect($$('.job').length, '点「⋯」不该把卡片展开').toBe(0)
  })

  it('工作目录卡「隐藏此目录」：调用 prefsApi.hideCwd(cwd)', () => {
    const hideCwd = vi.fn()
    render(JOBS, { prefsApi: { ...emptyPrefsApi(), hideCwd } })
    openMenu('[data-cwd="/ws/a"] button[title="管理此目录"]')
    expect($$('[data-slot="dropdown-menu-item"]').find((e) => e.textContent?.includes('隐藏此目录'))).toBeTruthy()
    chooseItem('隐藏此目录')
    expect(hideCwd).toHaveBeenCalledWith('/ws/a')
  })

  it('项目组头「隐藏此项目」：调用 prefsApi.hideProject(project)（分组模式下才有组头）', () => {
    setSort('project')
    const hideProject = vi.fn()
    render(JOBS, { prefsApi: { ...emptyPrefsApi(), hideProject } })
    const trig = projectTrigger('alpha')
    expect(trig, '分组模式下项目组头必须有「⋯」').toBeTruthy()
    act(() => trig?.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true })))
    chooseItem('隐藏此项目')
    expect(hideProject).toHaveBeenCalledWith('alpha')
  })

  describe('🔴 keydown 的冒泡路径（2026-09-15 复核打回：鼠标那条 stopPropagation 挡不住它）', () => {
    /**
     * 缺陷形态：`<div role="button">` 的键盘等价物是外层**自己实现的**一个普通 React 事件
     * 处理器，而 keydown 默认 `bubbles: true` ⇒ 焦点停在内层「⋯」上按 Enter/Space 时，
     * 事件会冒泡到外层，外层**无差别**执行 `preventDefault() + 外层动作`。
     *
     * ⚠️ 「⋯」的 radix trigger 在 keydown 上只 `preventDefault()`、**不** `stopPropagation()`
     * （`@radix-ui/react-menu` 里 grep `stopPropagation` 零命中）⇒ 这条路是真的通的。
     * 上面那条鼠标用例（`stopPropagation 生效，鼠标点击路径`）**证明不了这一条**：
     * keydown 在 click 之前，是两条独立的事件流。
     *
     * ⇒ 三条用例的判据都含一个**正对照**（"菜单真的开了"）：少了它，"外层动作没被调用"
     * 在"事件根本没派发到触发器上"时同样成立（§㊸）。
     */

    it('在目录卡的「⋯」上按 Enter 不会连带展开/收起卡片', () => {
      render()
      expect($$('[data-cwd-toggle]').length, '前置：三张卡').toBe(3)
      expect($$('.job').length, '前置：都还是收起的').toBe(0)

      // `cancelable: true` 是后面那条断言的**前提**：不写它时 `preventDefault()` 是空操作、
      // `defaultPrevented` 恒为 false ⇒ 带缺陷的实现也能通过（§㊸）。
      const ev = new KeyboardEvent('keydown', { key: 'Enter', bubbles: true, cancelable: true })
      act(() => {
        cwdTrigger('/ws/a')?.dispatchEvent(ev)
      })

      expect($$('.job').length, '在「⋯」上按 Enter 不该展开卡片').toBe(0)
      // 正对照：菜单真的开了 ⇒ 这一下确实打到了触发器上，不是"事件没发出去"。
      expect($$('[data-slot="dropdown-menu-item"]').length, '正对照：菜单要开').toBeGreaterThan(0)
      // 🔴 **PC 侧没有"默认动作被掐掉"那一半**，这里当场量到：radix 的 trigger 自己就
      // `preventDefault()`（它靠 keydown 自己打开菜单，**不依赖**浏览器的 Enter→click）。
      // ⇒ 外层那句 `preventDefault()` 在这里是空操作，PC 侧的后果**只有"外层动作被连带触发"**。
      // ⚠️ 移动端不是这样：那边的「⋯」是**裸 `<button>`**，它**依赖**浏览器的默认动作，
      // 所以「菜单打不开」那一半只在移动端成立（见 `HomeLists.test.tsx` 的 ③）。
      // 别把两端当同一个形状照搬。
      expect(ev.defaultPrevented, 'radix 自己 preventDefault —— 这正是 PC 侧没那一半的原因').toBe(true)
    })

    it('在记录行的「⋯」上按 Enter 不会连带选中这条记录', () => {
      const onSelect = vi.fn()
      render(JOBS, { onSelect })
      click('[data-cwd-toggle="/ws/a"]')
      expect(rowTrigger('j_ok'), '前置：记录行的「⋯」要在').toBeTruthy()

      const ev = new KeyboardEvent('keydown', { key: 'Enter', bubbles: true, cancelable: true })
      act(() => {
        rowTrigger('j_ok')?.dispatchEvent(ev)
      })

      expect(onSelect, '在「⋯」上按 Enter 不该选中这条记录').not.toHaveBeenCalled()
      expect($$('[data-slot="dropdown-menu-item"]').length, '正对照：菜单要开').toBeGreaterThan(0)
      // radix 自己 preventDefault（见上一条用例的注释）——PC 侧的后果只有"外层动作被触发"。
      expect(ev.defaultPrevented, 'radix 自己 preventDefault').toBe(true)

      // 正对照（第二层）：同一个探针打在**行本身**上必须读出 `true` 且真的选中——
      // 否则上面那两条在"守卫写反了、外层键盘整体失效"的实现下同样成立。
      const onRow = new KeyboardEvent('keydown', { key: 'Enter', bubbles: true, cancelable: true })
      act(() => {
        $('[data-id="j_ok"]')?.dispatchEvent(onRow)
      })
      expect(onRow.defaultPrevented, '正对照：行本身按 Enter 必须 preventDefault').toBe(true)
      expect(onSelect, '正对照：行本身按 Enter 仍要选中').toHaveBeenCalledWith('j_ok')
    })
  })

  it('记录行「删除这条记录…」：进行中的记录（j_run，status=running）菜单项被禁用', () => {
    render()
    click('[data-cwd-toggle="/ws/a"]')
    openMenu(`[data-id="j_run"] button[title="更多"]`)
    const item = $$('[data-slot="dropdown-menu-item"]').find((e) => e.textContent?.includes('删除这条记录'))
    expect(item, '菜单项必须真的渲染出来（不是 undefined——undefined 也会通过 not.toBeNull）').toBeTruthy()
    expect(item?.getAttribute('data-disabled')).not.toBeNull()
  })

  it('记录行「删除这条记录…」：已终态的记录（j_ok，status=succeeded）可点，调用 onDeleteJob(job)', () => {
    const onDeleteJob = vi.fn()
    render(JOBS, { onDeleteJob })
    click('[data-cwd-toggle="/ws/a"]')
    openMenu(`[data-id="j_ok"] button[title="更多"]`)
    const item = $$('[data-slot="dropdown-menu-item"]').find((e) => e.textContent?.includes('删除这条记录'))
    expect(item).toBeTruthy()
    expect(item?.getAttribute('data-disabled')).toBeNull()
    chooseItem('删除这条记录')
    expect(onDeleteJob).toHaveBeenCalledTimes(1)
    expect(onDeleteJob.mock.calls[0][0].id).toBe('j_ok')
  })

  it('乐观插入的行（optimistic）不显示「⋯」——还没有对应的服务端记录，删除对它没意义', () => {
    const optimisticJob: Job = { id: 'local_1', optimistic: true, cwd: '/ws/a', project: 'alpha', startedAt: NOW, lastEventAt: NOW, pending: true }
    render([optimisticJob, ...JOBS])
    click('[data-cwd-toggle="/ws/a"]')
    expect(rowTrigger('local_1')).toBeNull()
  })

  it('全部隐藏（allHidden）：有记录但每个目录都被隐藏时，显示专门的空态而不是「没有匹配的构建」', () => {
    render(JOBS, { prefsApi: { ...emptyPrefsApi(), prefs: { hiddenProjects: [], hiddenCwds: ['/ws/a', '/ws/b', '/ws/c'] } } })
    expect($('#sidebar-all-hidden')).toBeTruthy()
    expect($('#sidebar-no-results')).toBeNull()
    expect(document.body.textContent).toContain('所有目录都被隐藏了')
  })

  it('部分隐藏：被隐藏的目录不出现在列表里，其余照常', () => {
    render(JOBS, { prefsApi: { ...emptyPrefsApi(), prefs: { hiddenProjects: [], hiddenCwds: ['/ws/a'] } } })
    expect($$('[data-cwd-toggle]').map((e) => e.getAttribute('data-cwd-toggle'))).toEqual(['/ws/b', '/ws/c'])
  })

  it('底栏「已隐藏 N」入口：只在真有隐藏项时出现，点击调用 onOpenHidden', () => {
    const onOpenHidden = vi.fn()
    render(JOBS, { onOpenHidden, prefsApi: { ...emptyPrefsApi(), prefs: { hiddenProjects: [], hiddenCwds: ['/ws/a'] } } })
    expect(text('#sidebar-hidden-count')).toContain('1')
    click('#sidebar-hidden-count')
    expect(onOpenHidden).toHaveBeenCalledTimes(1)
  })

  it('底栏「已隐藏 N」入口：没有隐藏项时不渲染', () => {
    render()
    expect($('#sidebar-hidden-count')).toBeNull()
  })

  it('底栏「回收站」按钮：点击调用 onOpenTrash', () => {
    const onOpenTrash = vi.fn()
    render(JOBS, { onOpenTrash })
    click('#trash-btn')
    expect(onOpenTrash).toHaveBeenCalledTimes(1)
  })

  it('乐观删除：deletedIds 命中的记录不出现在侧栏（渲染前过滤，不等轮询）', () => {
    render(JOBS, { deletedIds: new Set(['j_ok']) })
    click('[data-cwd-toggle="/ws/a"]')
    expect(jobIds()).not.toContain('j_ok')
    expect(jobIds()).toContain('j_run')
  })
})
