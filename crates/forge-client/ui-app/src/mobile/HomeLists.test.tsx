import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { HomeLists } from './HomeLists'
import type { HomeListsMProps, ProjectGroup, RecentRow, WsRow } from './contracts'
import { jobVisual, workspaceStats } from '@/lib/status'
import type { Job } from '@/lib/types'

/**
 * M3 首页列表（14 号 §5.3 + §七 Q4）。
 *
 * 判据用**与配色/文案无关的钩子**（`[data-m-*]` / `[data-state]` / `[data-trend]`），
 * 不嗅 class（例外只有两处 `min-h-14`，见那里的注释），也不整句比 `textContent`。
 *
 * ⚠️ 这个文件里唯一的**算法**判据（成功率/平均耗时/趋势条取值）其实归 `lib/status.test.ts`
 * ——那边已经在逐条验 `workspaceStats` 的口径。这里验的是**接线**：
 * 「6 格是不是从同一批里取的最近 6 格」「分母有没有漏到界面上」。
 */

;(globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT: boolean }).IS_REACT_ACT_ENVIRONMENT = true

const NOW = new Date(2026, 8, 13, 15, 0, 0).getTime()

const job = (over: Partial<Job> & { id: string }): Job => ({ lastEventAt: NOW - 1000, ...over })

/**
 * 一个**刻意做成 10 条结论**的工作目录：`/ws/a`。
 *
 * 取 10 不是随手挑的——它是 `TREND_SIZE`，也就是 Q4 里那个「分母」。
 * 每个 i 的状态排好序：新的 6 条是 `[成功, 失败, 成功, 成功, 成功, 成功]`，
 * 而整批 10 条是 `[成功, 失败, 成功, 成功, 成功, 成功, 成功, 成功, 失败, 失败]`
 * ⇒ **趋势条断言只有"取了最近 6 条"这一种实现能过**（取整批会得到 10 格、取最旧 6 格会得到
 * 另外一串值）。这是那条断言的判别力来源，改 fixture 时别把它拆掉。
 */
const A_JOBS: Job[] = (() => {
  const okIdx = new Set([0, 2, 3, 4, 5, 6, 7]) // 7 成功 / 3 失败 ⇒ 成功率 70%
  const out: Job[] = []
  for (let i = 0; i < 10; i++) {
    const ok = okIdx.has(i)
    const startedAt = NOW - (i + 1) * 60_000
    out.push(
      job({
        id: `j_a_${i}`,
        project: 'alpha',
        cwd: '/ws/A1_1',
        command: ['./gradlew', `:app:task${i}`],
        status: ok ? 'succeeded' : 'failed',
        startedAt,
        // 成功的都恰好 60s ⇒ 平均耗时 60_000ms ⇒ 渲染「1 分 0 秒」
        finishedAt: startedAt + (ok ? 60_000 : 30_000),
      }),
    )
  }
  // 一条进行中：**不进趋势条、也不算成功率的分母**（`workspaceStats` 只收已有结论的），
  // 但它是最新的一条 ⇒ 目录行行首那颗点、「状态 · 时间」都看它。
  out.push(
    job({
      id: 'j_a_live',
      project: 'alpha',
      cwd: '/ws/A1_1',
      command: ['./gradlew', ':app:assembleDebug'],
      status: 'running',
      startedAt: NOW - 5_000,
      finishedAt: null,
    }),
  )
  return out
})()

/** 第二个目录：只有 2 条已结论 ⇒ 用来验「不足 6 格**不补齐**」。 */
const B_JOBS: Job[] = [
  job({
    id: 'j_b_0',
    project: 'beta',
    cwd: '/work/pay_sdk/sdk-main',
    command: ['xcodebuild', 'build'],
    status: 'succeeded',
    startedAt: NOW - 3_600_000,
    finishedAt: NOW - 3_500_000,
  }),
  job({
    id: 'j_b_1',
    project: 'beta',
    cwd: '/work/pay_sdk/sdk-main',
    command: ['xcodebuild', 'clean', 'build'],
    status: 'succeeded',
    startedAt: NOW - 7_200_000,
    finishedAt: NOW - 7_100_000,
  }),
]

const liveA = A_JOBS.find((j) => j.id === 'j_a_live') as Job
const lastB = B_JOBS[0]

const wsRow = (folder: string, cwd: string, jobs: Job[], latest: Job): WsRow => ({
  folder,
  cwd,
  // 契约要求 `stats` 就是整份 `workspaceStats` 结论——趋势条与成功率因此同源（Q4）。
  stats: workspaceStats(jobs),
  visual: jobVisual(latest, NOW),
  lastAt: latest.startedAt ?? null,
  // 契约新增（排序切换）：分组模式下不显示行内项目名；`borderless` 只管平铺首行。
  project: null,
  borderless: false,
})

const WS_A = wsRow('A1_1', '/ws/A1_1', A_JOBS, liveA)
const WS_B = wsRow('sdk-main', '/work/pay_sdk/sdk-main', B_JOBS, lastB)

/** 🔴 `count` 刻意**不是 10**：它是"项目下的构建条数"（§5.3 要求显示），
 *  与趋势条那个分母无关。若这里是 10，下面「界面上不得出现 10 条」那条断言就会
 *  因为一个**合法**的文案而失败——那会让一条有效的断言看起来像坏的。 */
const GROUPS: ProjectGroup[] = [
  // `showHead: true` = 分组模式（默认模式是平铺 `recent`，那时组头不渲染）
  { project: 'alpha', showHead: true, count: 11, rows: [WS_A] },
  { project: 'beta', showHead: true, count: 2, rows: [WS_B] },
]

const RECENT: RecentRow[] = [A_JOBS[0], A_JOBS[1], A_JOBS[2], A_JOBS[6]].map((j) => ({
  job: j,
  visual: jobVisual(j, NOW),
}))

let container: HTMLDivElement | null = null
let root: Root | null = null

afterEach(() => {
  act(() => root?.unmount())
  container?.remove()
  root = null
  container = null
  vi.restoreAllMocks()
})

/** 每次 render 现造一套回调，断言直接读返回值——不用模块级 mock，免得测试之间互相污染。 */
function render(
  over: Partial<HomeListsMProps> = {},
): {
  onPickWs: ReturnType<typeof vi.fn>
  onSelect: ReturnType<typeof vi.fn>
  onOpenWsMenu: ReturnType<typeof vi.fn>
  onOpenHidden: ReturnType<typeof vi.fn>
  onOpenTrash: ReturnType<typeof vi.fn>
} {
  const cb = {
    onPickWs: vi.fn(),
    onSelect: vi.fn(),
    onOpenWsMenu: vi.fn(),
    onOpenHidden: vi.fn(),
    onOpenTrash: vi.fn(),
  }
  container = document.createElement('div')
  document.body.appendChild(container)
  root = createRoot(container)
  act(() => {
    root?.render(
      <HomeLists
        projects={GROUPS}
        recent={RECENT}
        sortMode="project"
        onSort={vi.fn()}
        now={NOW}
        hiddenCount={0}
        {...cb}
        {...over}
      />,
    )
  })
  return cb
}

const $ = (sel: string): HTMLElement | null => document.querySelector(sel)
const $$ = (sel: string): HTMLElement[] => Array.from(document.querySelectorAll(sel))
const need = (sel: string): HTMLElement => {
  const el = $(sel)
  if (!el) throw new Error(`找不到 ${sel}`)
  return el
}
const click = (sel: string): void => {
  const el = need(sel)
  act(() => {
    el.dispatchEvent(new MouseEvent('click', { bubbles: true }))
  })
}
const trendCells = (rowSel: string): HTMLElement[] =>
  Array.from(need(`${rowSel} [data-m-trend]`).children) as HTMLElement[]

describe('项目卡与工作目录行', () => {
  it('按 projects 顺序渲染项目卡，卡头是「项目名 + N 条」', () => {
    render()
    expect($$('[data-m-project]').map((e) => e.getAttribute('data-m-project'))).toEqual([
      'alpha',
      'beta',
    ])
    // 卡头 = 卡片的第一个子元素（下面是目录行，不比整卡 textContent，免得把行里的数字算进来）
    const head = need('[data-m-project="alpha"]').firstElementChild as HTMLElement
    expect(head.textContent).toContain('alpha')
    expect(head.textContent).toContain('11 条')
  })

  it('目录行：行首状态点带 data-state，目录名与行高按 §5.3', () => {
    render()
    const row = need('[data-m-row="ws"][data-m-folder="A1_1"]')
    // ⚠️ 唯一的 class 断言：`min-h-14`（56px）是 §5.3 写死的**布局契约**，
    // jsdom 不做布局 ⇒ 量不出真实高度，只能查这个类。改类名要连这里一起改。
    expect(row.className, '§5.3：每个工作目录行 ≥56px').toContain('min-h-14')
    // 最新一条是 running ⇒ 点是 running（不是"有一条成功过"）
    expect(need('[data-m-row="ws"][data-m-folder="A1_1"] [data-state]').getAttribute('data-state')).toBe(
      'running',
    )
    expect(row.textContent).toContain('A1_1')
    // 右侧「状态 · 时间」：最新那条的 label + 当天时刻（NOW-5s ⇒ 14:59）
    expect(row.textContent).toContain('构建中 · 14:59')
    // 完整 cwd 进 title（行里只有 basename）
    expect(row.getAttribute('title')).toBe('/ws/A1_1')
  })

  it('目录行的「成功率 · 平均耗时」在 [data-m-ws-stat] 里', () => {
    render()
    const stat = need('[data-m-row="ws"][data-m-folder="A1_1"] [data-m-ws-stat]')
    expect(stat.textContent).toContain('70%')
    expect(stat.textContent).toContain('1 分 0 秒')
  })

  it('没有记录过的目录：右侧是「无记录」，不编一个状态出来', () => {
    render({
      projects: [
        {
          project: 'alpha',
          showHead: true,
          count: 0,
          rows: [
            { folder: 'empty', cwd: '/ws/empty', stats: workspaceStats([]), visual: jobVisual(job({ id: 'x' }), NOW), lastAt: null, project: null, borderless: false },
          ],
        },
      ],
    })
    expect(need('[data-m-row="ws"][data-m-folder="empty"]').textContent).toContain('无记录')
    expect(need('[data-m-row="ws"][data-m-folder="empty"] [data-m-ws-stat]').textContent).toContain('—')
  })
})

describe('🔴 Q4：趋势条 6 格 + 卡上不得出现分母', () => {
  it('趋势条容器是 [data-m-trend]，恰好 6 格，且取的是同一批里的**最近** 6 条', () => {
    render()
    const cells = trendCells('[data-m-row="ws"][data-m-folder="A1_1"]')
    // Q4 的"6"，也是「不许画 10 格」那条验收的机器判据
    expect(cells.length).toBe(6)
    // ⚠️ 只断言"6 个"是不够的（"取最旧 6 格"、"取了但顺序反了"同样给出 6 个）——
    // 这一串值同时钉住了**取自哪一批**和**排序方向**：整批 10 条是
    // [ok, failed, ok, ok, ok, ok, ok, ok, failed, failed]。
    expect(cells.map((c) => c.getAttribute('data-trend'))).toEqual([
      'ok',
      'failed',
      'ok',
      'ok',
      'ok',
      'ok',
    ])
    // 每格的结构按 §5.3：12×5、圆角 2（同样只能查类）
    expect(cells[0].className).toContain('w-3')
    expect(cells[0].className).toContain('h-[5px]')
    expect(cells[0].className).toContain('rounded-[2px]')
  })

  it('🔴 界面上不得出现「10 条」这个分母（分母是 10、格子是 6）', () => {
    render()
    // ① 先证明**这个 fixture 真的有 10 条结论**——不然下面那条"没有 10 条"恒成立，
    //    等于什么都没测（"分母不存在"和"我根本没造出分母"在断言上完全同形）。
    expect(WS_A.stats.concluded, 'fixture 的分母必须是 10，否则这条断言没有判别力').toBe(10)
    expect(WS_A.stats.trend.length, '同一批 10 条，趋势条只画 6 格').toBe(10)

    // ② 正对照：卡上确实有那两个数字（6 格 + 百分比），说明我查的是对的那张卡
    expect(trendCells('[data-m-row="ws"][data-m-folder="A1_1"]').length).toBe(6)
    expect(need('[data-m-row="ws"][data-m-folder="A1_1"] [data-m-ws-stat]').textContent).toContain('70%')

    // ③ 分母不得出现在统计格里，也不得出现在整棵树上
    const stat = need('[data-m-row="ws"][data-m-folder="A1_1"] [data-m-ws-stat]')
    expect(stat.textContent).not.toMatch(/10\s*条/)
    expect(container?.textContent ?? '').not.toMatch(/10\s*条/)
  })

  it('不足 6 条时不补齐（与 PC 侧 Sidebar 同一条口径：补灰格会被读成"那几次是灰的"）', () => {
    render()
    const cells = trendCells('[data-m-row="ws"][data-m-folder="sdk-main"]')
    expect(cells.length).toBe(2)
    expect(cells.map((c) => c.getAttribute('data-trend'))).toEqual(['ok', 'ok'])
  })
})

describe('排序切换（设计稿 v2 `:83-88` / `:358-361`）', () => {
  /** 平铺模式的夹具：一个组（`showHead:false`）、两行各自带项目名，首行 `borderless`。 */
  const FLAT: ProjectGroup = {
    project: '__recent',
    showHead: false,
    count: 2,
    rows: [
      { ...WS_A, project: 'alpha', borderless: true },
      { ...WS_B, project: 'beta', borderless: false },
    ],
  }

  it('分组模式：有卡头、行内不显示项目名', () => {
    render({ sortMode: 'project' })
    expect($('[data-m-project]')).toBeTruthy()
    expect($$('[data-m-ws-project]')).toEqual([])
  })

  it('🔴 平铺模式：不渲染卡头、行内显示所属项目名、**首行不画上边框**', () => {
    render({ sortMode: 'recent', projects: [FLAT] })
    // 卡头由 `showHead` 决定；平铺时整个组只有一个容器，没有"项目名 + N 条"那一行
    expect($('[data-m-project]'), '平铺模式的合成组键不该冒充项目名').toBeNull()
    expect($$('[data-m-ws-project]').map((e) => e.textContent)).toEqual(['alpha', 'beta'])
    const rows = $$('[data-m-row="ws"]')
    expect(rows.length).toBe(2)
    // 首行无上边框（设计稿的 `topBd`），第二行有
    expect(rows[0].className, '平铺首行不画上边框').toContain('border-transparent')
    expect(rows[1].className, '其余行保留上边框').toContain('border-border')
  })

  /**
   * 裁定 (b)：容器的稳定锚点是 `data-m-group`（**两个模式都在**），值取模式标识。
   *
   * 🔴 这组断言正对着它要防的两件事：
   * - **值不许是合成键** `__recent`——那只是把"一条不存在的项目"从 `data-m-project`
   *   搬到另一个属性上（截图看不见，断言看得见，而断言恰恰是它的用途）；
   * - **它必须在两种模式下都存在**——否则"首页有没有目录卡"这类断言在默认（平铺）模式下
   *   恒为 0，而那个 0 看起来完全像 M3 没渲染（§㊟：在错误的地方找不到 = 真的不存在）。
   */
  describe('(b) `data-m-group`：恒在的容器锚点', () => {
    it('平铺模式：在，且值不是合成键 `__recent`', () => {
      render({ sortMode: 'recent', projects: [FLAT] })
      const card = $('[data-m-group]')
      expect(card, '平铺模式也必须能查到卡片容器').toBeTruthy()
      expect(card!.getAttribute('data-m-group')).toBe('recent')
      expect(card!.getAttribute('data-m-group'), '合成键不许出现在 DOM 里').not.toBe('__recent')
    })

    it('分组模式：同一个锚点在，值随模式变', () => {
      render({ sortMode: 'project' })
      const card = $('[data-m-group]')
      expect(card).toBeTruthy()
      expect(card!.getAttribute('data-m-group')).toBe('project')
      // 分组模式下它同时还有项目名（两个属性各管一件事）
      expect(card!.getAttribute('data-m-project')).toBeTruthy()
    })

    it('🔴 `data-m-project` 的缺席是语义正确的：平铺模式没有"项目"这回事', () => {
      // 正对照：同一份 DOM 里 `data-m-group` 在、`data-m-project` 不在 —— 前者恒在、后者按需
      render({ sortMode: 'recent', projects: [FLAT] })
      expect($$('[data-m-group]').length).toBe(1)
      expect($$('[data-m-project]').length).toBe(0)
    })
  })

  it('两个按钮的文案与选中态（`aria-pressed` 互斥），点击上报模式', () => {
    const onSort = vi.fn()
    render({ sortMode: 'recent', onSort })
    const recent = $('[data-m-sort="recent"]') as HTMLElement
    const project = $('[data-m-sort="project"]') as HTMLElement
    expect(recent.textContent).toBe('最近活动')
    expect(project.textContent).toBe('按项目')
    expect(recent.getAttribute('aria-pressed')).toBe('true')
    expect(project.getAttribute('aria-pressed')).toBe('false')
    // 点它 = 上报模式（受控：组件自己不持有状态）
    click('[data-m-sort="project"]')
    expect(onSort).toHaveBeenCalledWith('project')
    expect(recent.getAttribute('aria-pressed'), '受控组件：外壳没改 mode 时选中态不该自己变').toBe('true')
  })
})

describe('目录行点击 ⇒ 进工作目录页（第二轮：不再是「过滤」）', () => {
  it('点目录 ⇒ onPickWs(该 folder)', () => {
    const cb = render()
    click('[data-m-row="ws"][data-m-folder="A1_1"]')
    expect(cb.onPickWs).toHaveBeenCalledWith('A1_1')
  })

  it('🔴 不再有 toggle：连点两次 ⇒ onPickWs 被调两次', () => {
    // 第二轮把「点目录 = 过滤该目录的最近列表」改成「点目录 = 进它的工作目录页」
    //（设计稿 `:362` 的 `pick`）。旧契约里「再点一次已过滤的目录 ⇒ onClearWs」整条删除。
    // 这条钉住"旧 toggle 没被顺手留下来"：实现里若还留着 `active` 判断，进页这条路会
    // 变成「点第二次什么都不发生」，而它看起来只是「点了没反应」。
    const cb = render()
    click('[data-m-row="ws"][data-m-folder="A1_1"]')
    click('[data-m-row="ws"][data-m-folder="A1_1"]')
    expect(cb.onPickWs).toHaveBeenCalledTimes(2)
  })

  it('过滤条整条**已删**：`[data-m-wsfilter]` / `[data-m-clear-ws]` 查不到', () => {
    // 这不是"该不该渲染"的行为断言（那样写永远为真），是**删除标记**：让下一个把这两个
    // 属性加回来的人至少撞到一条红的。第二轮把它们连同 `onClearWs` 一起从契约里删掉了。
    render()
    expect($('[data-m-wsfilter]')).toBeNull()
    expect($('[data-m-clear-ws]')).toBeNull()
  })

  it('「最近」为空时整段不渲染（旧契约里它靠"过滤条还在"而必须渲染，那个死角已消失）', () => {
    render({ recent: [] })
    expect($('#m-recent-title')).toBeNull()
  })
})

describe('最近列表', () => {
  it('一行：命令去掉 `./gradlew ` 前缀 +「folder · 状态 · 时间」+ 时长', () => {
    render()
    const row = need('[data-m-row="recent"][data-m-job="j_a_0"]')
    expect(row.className, '§5.3：最近行 ≥56px').toContain('min-h-14')
    expect(row.textContent).toContain(':app:task0')
    expect(row.textContent, '§5.3：前缀要去掉').not.toContain('./gradlew')
    expect(row.textContent).toContain('A1_1 · 成功 · 14:59')
    expect(row.textContent).toContain('1 分 0 秒')
    expect(need('[data-m-row="recent"][data-m-job="j_a_0"] [data-state]').getAttribute('data-state')).toBe(
      'succeeded',
    )
  })

  it('失败行按状态给文案与 data-state', () => {
    render()
    const row = need('[data-m-row="recent"][data-m-job="j_a_1"]')
    expect(row.textContent).toContain('· 失败 ·')
    expect(row.querySelector('[data-state]')?.getAttribute('data-state')).toBe('failed')
  })

  it('点一行 ⇒ onSelect(job.id)', () => {
    const cb = render()
    click('[data-m-row="recent"][data-m-job="j_a_2"]')
    expect(cb.onSelect).toHaveBeenCalledWith('j_a_2')
  })

  it('命令缺失时退化成 jobId（不留空行）', () => {
    render({
      recent: [{ job: job({ id: 'j_no_cmd', project: 'alpha', cwd: '/ws/A1_1' }), visual: jobVisual(job({ id: 'j_no_cmd' }), NOW) }],
    })
    expect(need('[data-m-row="recent"][data-m-job="j_no_cmd"]').textContent).toContain('j_no_cmd')
  })
})

describe('空数据', () => {
  it('没有项目 ⇒ 项目段整段不渲染（空标题下面空着会被读成加载失败）', () => {
    render({ projects: [] })
    expect($('[data-m-project]')).toBeNull()
    expect(container?.textContent ?? '').not.toContain('项目 · 工作目录')
  })

  it('没有最近记录且没有过滤 ⇒ 最近段整段不渲染', () => {
    render({ recent: [] })
    // ⚠️ 这里原先是 `textContent` 不包含「最近」——**靠文案断言**。新增的排序按钮叫
    // 「最近活动」，一加进来它就误报（断言的是"这两个字在不在页面上"，不是"这一段在不在"）。
    // 改成锚点：段标题的 `#m-recent-title` 与行都该查不到。
    expect($('#m-recent-title')).toBeNull()
    expect($('[data-m-row="recent"]')).toBeNull()
  })
})

describe('「管理构建历史」：目录行的 ⋯ + 底部两个入口（2026-09-15）', () => {
  it('目录行里有「⋯」，点它只调 onOpenWsMenu（**不**进目录页）', () => {
    const cb = render()
    const row = need('[data-m-row="ws"][data-m-folder="A1_1"]')
    const menu = row.querySelector('[data-m-ws-menu]') as HTMLElement
    expect(menu, '每一条目录行都要有一颗 ⋯').toBeTruthy()
    act(() => {
      menu.dispatchEvent(new MouseEvent('click', { bubbles: true }))
    })
    expect(cb.onOpenWsMenu).toHaveBeenCalledTimes(1)
    // 🔴 传的是**整行**：隐藏写的是完整 cwd（`prefs.hiddenCwds`），basename 装不下它。
    // 只传 folder 的实现会让"隐藏这个目录"隐藏掉同名的另一个目录，而它看起来只是没生效。
    const passed = cb.onOpenWsMenu.mock.calls[0]![0] as WsRow
    expect(passed.folder).toBe('A1_1')
    expect(passed.cwd).toBe('/ws/A1_1')
    // 🔴 这条才是 `stopPropagation` 的判据：不挡住冒泡的话，点「⋯」会连带把目录页推出去
    // （菜单一闪而过、页面已经跳走，而"点了没反应"和"点错了"在用户那边分不清）。
    expect(cb.onPickWs, '点 ⋯ 绝不能同时进目录页').not.toHaveBeenCalled()
  })

  it('🔴 目录行从 `<button>` 换成 `div role="button"` 之后：Enter / Space 仍然等于点击', () => {
    // 换标签是必须的（`<button>` 不能嵌套 `<button>`），但 `<button>` 原生带的键盘行为
    // 换成 `div` 之后就没了 —— 而"键盘用户点不动"不会让任何东西报错。
    const cb = render()
    const row = need('[data-m-row="ws"][data-m-folder="A1_1"]')
    expect(row.tagName, '外层必须是 div（⋯ 要是它的真实子元素）').toBe('DIV')
    expect(row.getAttribute('role')).toBe('button')
    expect(row.getAttribute('tabindex')).toBe('0')
    for (const key of ['Enter', ' ']) {
      act(() => {
        row.dispatchEvent(new KeyboardEvent('keydown', { key, bubbles: true }))
      })
    }
    expect(cb.onPickWs, 'Enter 与 Space 各自一次').toHaveBeenCalledTimes(2)
    // 反证：别的键不许触发（`role=button` 不该把整个键盘都吞下去）。
    act(() => {
      row.dispatchEvent(new KeyboardEvent('keydown', { key: 'a', bubbles: true }))
    })
    expect(cb.onPickWs).toHaveBeenCalledTimes(2)
  })

  it('🔴 在「⋯」上按 Enter ⇒ **不进**目录页（keydown 冒泡；「⋯」的 `onClick` 里那句 `stopPropagation` 挡不住这一路）', () => {
    // 为什么必须有这条（2026-09-15 复核打回）：`role="button"` 的键盘等价物是外层自己实现的
    // ——一个**普通的 React 事件处理器**，而 keydown 默认冒泡。焦点停在「⋯」上按 Enter 时，
    // 事件会先到「⋯」（它只有 `onClick`，没有 `onKeyDown`）、再冒泡到外层 ⇒ 外层无差别执行
    // `preventDefault() + onPickWs`。后果是**菜单一闪而过、目录页已经被推出去**，而且那句
    // `preventDefault()` 还会掐掉 `<button>` 由 keydown 触发的默认 click（**菜单根本打不开**）。
    // ⚠️ mouse 那条路已经有一条用例（`stopPropagation` 生效），**它证明不了这一条**——
    // 两条是完全独立的事件流（keydown 在 click 之前）。
    const cb = render()
    const row = need('[data-m-row="ws"][data-m-folder="A1_1"]')
    const menu = need('[data-m-row="ws"][data-m-folder="A1_1"] [data-m-ws-menu]')

    // ① 正对照：先证明"这个探针是活的"——同一个事件打在**行本身**上，外层确实会响应。
    // 少了这一步，下面那句 `not.toHaveBeenCalled()` 在"事件根本没派发出去/选错了元素"时
    // 同样成立（§㊸：有没有一个更笨的实现也能通过我这条验收？有）。
    act(() => {
      row.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true }))
    })
    expect(cb.onPickWs, '正对照：行本身按 Enter 必须进目录页').toHaveBeenCalledTimes(1)

    // ② 被测：从「⋯」发同一个事件（`bubbles: true`，与真实浏览器一致）。
    for (const key of ['Enter', ' ']) {
      act(() => {
        menu.dispatchEvent(new KeyboardEvent('keydown', { key, bubbles: true }))
      })
    }
    expect(cb.onPickWs, '在「⋯」上按 Enter/Space 不该进目录页').toHaveBeenCalledTimes(1)

    // ③ 真实浏览器里更重的那一半：**外层不许掐掉默认动作**。
    // `<button>` 上的 Enter 会由浏览器默认动作变成一次 click（菜单就是这样打开的）；
    // 而外层原来那句 `preventDefault()` 会把它一起掐掉 ⇒ **菜单根本打不开、页面却已经跳走**。
    // jsdom 不实现那条默认动作，但"有没有被 preventDefault 拦下"是可以量的。
    // 🔴 `cancelable: true` 是这条断言的前提：不写它时 `preventDefault()` 是空操作、
    // `defaultPrevented` 恒为 false ⇒ **带缺陷的实现也能通过这一条**（§㊸）。
    // 正对照（下面 ④）证明这个探针确实能读出 `true`。
    const fromMenu = new KeyboardEvent('keydown', { key: 'Enter', bubbles: true, cancelable: true })
    act(() => {
      menu.dispatchEvent(fromMenu)
    })
    expect(
      fromMenu.defaultPrevented,
      '在「⋯」上按 Enter 不能被外层 preventDefault 掐掉（掐了浏览器就不会把 Enter 变成 click，菜单打不开）',
    ).toBe(false)

    // ④ 正对照：同一个探针打在**行本身**上必须读出 `true`——否则 ③ 在"探针根本读不出
    // preventDefault"的实现下同样成立。
    const onRow = new KeyboardEvent('keydown', { key: 'Enter', bubbles: true, cancelable: true })
    act(() => {
      row.dispatchEvent(onRow)
    })
    expect(onRow.defaultPrevented, '正对照：行本身按 Enter 必须 preventDefault').toBe(true)
    expect(cb.onPickWs, '正对照：行本身按 Enter 仍要进目录页').toHaveBeenCalledTimes(2)
    expect(menu.tagName, '正对照：确认选中的确实是「⋯」那颗 button').toBe('BUTTON')
  })

  it('底部两个入口：点各自打开对应视图', () => {
    const cb = render()
    click('[data-m-entry="hidden"]')
    click('[data-m-entry="trash"]')
    expect(cb.onOpenHidden).toHaveBeenCalledTimes(1)
    expect(cb.onOpenTrash).toHaveBeenCalledTimes(1)
  })

  it('隐藏计数渲染在入口行里（与 PC 侧底栏同一个数，来自 `hiddenCount`）', () => {
    render({ hiddenCount: 3 })
    expect(need('[data-m-entry="hidden"] [data-m-hidden-count]').textContent).toBe('3')
  })

  it('🔴 计数为 0 时入口**仍然在**（全隐藏掉的用户必须有回到那些记录的路）', () => {
    // 只在"有隐藏项"时才渲染入口的实现在这台机器上看起来完全正常——直到用户把东西全隐藏掉，
    // 那一刻他会看到一个空首页且没有任何入口，而"入口不在"与"记录真的没了"在界面上同形。
    // PC 侧那条"只在真有隐藏项时出现"用在**侧栏底栏**（侧栏永远在），移动端没有那样的容器。
    render({ hiddenCount: 0 })
    expect($('[data-m-entry="hidden"]'), '计数 0 也要在').toBeTruthy()
    expect(need('[data-m-entry="hidden"] [data-m-hidden-count]').textContent).toBe('0')
    expect($('[data-m-entry="trash"]')).toBeTruthy()
  })

  it('🔴 项目段与最近段都为空时，两个入口**仍然**在（这条正是它无条件渲染的理由）', () => {
    render({ projects: [], recent: [] })
    expect($('[data-m-project]')).toBeNull()
    expect($('[data-m-row="recent"]')).toBeNull()
    expect($('[data-m-entry="hidden"]')).toBeTruthy()
    expect($('[data-m-entry="trash"]')).toBeTruthy()
  })
})
