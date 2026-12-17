import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { App } from '@/App'
import type { Job } from '@/lib/types'

/**
 * **集成验收**：把整个 `App` 挂到移动视口上（390px），验 M1–M11 真的接起来了。
 *
 * 🔴 为什么必须有这一层：每个模块的单测都拿**自己造的假数据**验自己（§4.4 要的就是这个），
 * 所以"组件都对、线没接上"在那 11 个文件里**一处都看不见**——它们各自全绿。
 * 这一层是唯一能回答「点一下顶栏的「发起」，终端弹层会不会真的出来」的地方。
 *
 * ⚠️ 与 `App.test.tsx` 的分工：那边验的是外壳分流（767/768）与 PC 外壳的既有行为；
 * 这里只验**移动外壳的组件真的挂上了、且 id 与约定一致**。
 */

;(globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT: boolean }).IS_REACT_ACT_ENVIRONMENT = true

class FakeEventSource {
  static all: FakeEventSource[] = []
  url: string
  closed = false
  constructor(url: string) {
    this.url = url
    FakeEventSource.all.push(this)
  }
  addEventListener(): void {}
  close(): void {
    this.closed = true
  }
  static reset(): void {
    FakeEventSource.all = []
  }
}

function json(body: unknown, status = 200): Response {
  return new Response(JSON.stringify(body), { status, headers: { 'content-type': 'application/json' } })
}

const RUNNING: Job[] = [
  { id: 'job_1', project: 'demo', cwd: '/ws/acme-app/A1_1', command: ['./gradlew', ':app:assembleDebug'], status: 'running', startedAt: 2000, lastEventAt: Date.now() },
  { id: 'job_2', project: 'demo', cwd: '/ws/acme-app/A1_2', command: ['./gradlew', 'b'], status: 'queued', startedAt: 1000, lastEventAt: Date.now() },
]

let container: HTMLDivElement | null = null
let root: Root | null = null

function setInnerWidth(w: number): void {
  Object.defineProperty(window, 'innerWidth', { configurable: true, writable: true, value: w })
}

/** 挂在移动视口上。每个端点给**它自己的形状**（列表是信封 `{jobs}`，详情是 `{meta,…}`）。 */
async function mountMobile(url: string, jobs: Job[] = RUNNING): Promise<void> {
  setInnerWidth(390)
  window.history.replaceState(null, '', url)
  FakeEventSource.reset()
  vi.stubGlobal('EventSource', FakeEventSource)
  vi.stubGlobal(
    'fetch',
    vi.fn(async (input: RequestInfo | URL) => {
      const u = String(input)
      if (u.startsWith('/api/health')) return json({ ok: true, version: 'v-test', hostname: 'test-host' })
      if (u === '/api/jobs') return json({ jobs })
      if (u.includes('/sync-files')) return new Response('', { status: 404 })
      if (u.startsWith('/api/jobs/')) {
        const id = decodeURIComponent(u.slice('/api/jobs/'.length).split('/')[0])
        const j = jobs.find((x) => x.id === id)
        if (!j) return new Response('', { status: 404 })
        return json({ meta: j, artifacts: [], eventsCount: 0, buildLogBytes: 0, buildLogPath: '/ws/build.log', lastEventAt: j.lastEventAt ?? null })
      }
      if (u.startsWith('/api/history/usage')) return json({ totalBytes: 0, logBytes: 0, jobCount: 0, pendingCount: 0, limitBytes: 1, limitJobs: 1, limitDays: 1 })
      // 排障整页那两条（§11.1）：预检与自检。**成功体都带 `ok: true`**（`readWriteResult` 的判据）。
      if (u.startsWith('/api/report/preview')) {
        return json({
          ok: true,
          scope: { kind: 'job', jobId: 'job_1', logPath: '/h/.forge/logs/job_1.log', logName: 'job_1.log' },
          hasToken: true,
          tokenOrigin: '/w/.forge/config.toml',
          blockedReason: null,
          files: [{ name: 'client.log', note: '本机 client 日志' }],
          bytes: 2048,
          limitBytes: 200 * 1024 * 1024,
        })
      }
      if (u.startsWith('/api/selftest')) {
        return json({ ok: true, ranAt: Date.now(), rows: [{ key: 'git', label: 'git', value: 'clean', tone: 'ok' }], network: { status: 'ok', message: '两个目标都通', diagnosis: { kind: 'AllReachable' } } })
      }
      return new Response('nope', { status: 404 })
    }),
  )
  container = document.createElement('div')
  document.body.appendChild(container)
  root = createRoot(container)
  const qc = new QueryClient({ defaultOptions: { queries: { retry: false } } })
  await act(async () => {
    root?.render(
      <QueryClientProvider client={qc}>
        <App selftest={null} />
      </QueryClientProvider>,
    )
  })
  await act(async () => {
    await new Promise((r) => setTimeout(r, 60))
  })
}

const $ = (sel: string): HTMLElement | null => document.querySelector(sel)
const $$ = (sel: string): HTMLElement[] => Array.from(document.querySelectorAll(sel))

function click(selector: string): void {
  const el = document.querySelector(selector)
  if (!el) throw new Error(`找不到 ${selector}`)
  act(() => {
    el.dispatchEvent(new MouseEvent('click', { bubbles: true }))
  })
}

afterEach(() => {
  act(() => root?.unmount())
  container?.remove()
  root = null
  container = null
  setInnerWidth(1024)
  delete document.body.dataset.shell
  // 排序模式会写进 localStorage（`forge.ui.sideSort`）⇒ 不清的话这个文件里后挂载的用例
  // 会继承上一个用例选的分组模式，而现象是"某个用例莫名其妙没有行内项目名"。
  window.localStorage.clear()
  vi.unstubAllGlobals()
})

describe('集成 · 移动外壳真的挂上了（首页）', () => {
  it('顶栏 / 进行中卡 / 首页列表 都在，且用的是约定里的 id', async () => {
    await mountMobile('/')
    expect(document.body.dataset.shell, '外壳标记').toBe('mobile')
    // M1 顶栏（`#m-header` —— 文档里那条「不叫 `#m-topbar`」）
    expect($('#m-header')).toBeTruthy()
    expect($('#m-title')?.textContent).toBe('forge 构建')
    expect($('#m-open-term'), '「发起」按钮要能点').toBeTruthy()
    // M2：两条进行中 ⇒ 两张卡（同类多个 ⇒ 属性不用 id）
    expect($$('[data-m-row="active"]').length).toBe(2)
    expect($$('[data-m-progress]').length, '每张卡都有进度文案').toBe(2)
    // M3：目录行 / 最近项
    // 断言用实现的名字 `data-m-project`：主表当年写的是 `[data-m-row="project"]`，那条漂移
    // 已由 `52b8d988` 归零 —— 主表现在就是 `data-m-project`（见 `docs/client/移动端稳定id约定.md`
    // 的 M3「项目卡」那行；**不写行号**，按本仓库纪律：引用别的文件的位置会随它自己漂移）。
    // ⚠️ 这里原文还有一句「已把这条漂移连同另外 7 处一起报给 team-lead / visual-qa」，已删除：
    // 它是写下时的状态，而视觉审计事后确认那份清单早已处理完 —— 留着会让下一个人以为还有
    // 8 处未决，去找一份不存在的清单（2026-09-14 visual-qa 就是这么被误导的）。
    //
    // 🔴 `[data-m-project]` 只在**分组模式**（`按项目`）出现——`recent` 平铺模式下那个属性
    // 写的是 `undefined`，因为它的组键是合成键 `__recent`，不是项目名（伪造一个真项目名
    // 比不渲染更糟：断言/截图里会读到一条不存在的项目）。所以这里**先按默认模式断言它不在**，
    // 再切到分组模式断言它出现——两个方向都测，而不是把这条断言删掉。
    // 🔴 裁定 (b)：容器的稳定锚点是 `data-m-group`（**两个模式都在**），值取模式标识。
    // 页面级断言要判"首页有没有目录卡"必须用它——`data-m-project` 在平铺模式下**不渲染**，
    // 而"查不到"与"没渲染"同形（§㉟），照它写会在默认模式下假红。
    expect($('[data-m-group]')?.getAttribute('data-m-group'), '默认（平铺）模式').toBe('recent')
    expect($$('[data-m-ws-project]').length, '平铺模式：项目名在行内小字上').toBeGreaterThan(0)
    expect($$('[data-m-project]').length, '平铺模式不该有项目组头').toBe(0)
    expect($$('[data-m-row="ws"]').length).toBeGreaterThan(0)
    expect($$('[data-m-row="recent"]').length).toBeGreaterThan(0)
    click('#m-sort-project')
    expect($('[data-m-group]')?.getAttribute('data-m-group'), '切换后同一个锚点的值跟着变').toBe('project')
    expect($$('[data-m-project]').length, '切到「按项目」后组头出现').toBeGreaterThan(0)
    expect($$('[data-m-ws-project]').length, '分组模式下项目名收进组头，不再逐行重复').toBe(0)
    // 首页不该有底部操作栏与进度页的块
    expect($('#m-actionbar')).toBeNull()
    expect($('#m-steps')).toBeNull()
  })

  it('Q3：两条进行中的 job ⇒ 两条 SSE（各带 `exclude=log`）', async () => {
    await mountMobile('/')
    expect(FakeEventSource.all.map((s) => s.url).sort()).toEqual([
      '/api/jobs/job_1/events?exclude=log',
      '/api/jobs/job_2/events?exclude=log',
    ])
  })
})

describe('集成 · 移动外壳真的挂上了（进度页深链）', () => {
  it('M4 头部 + 五段时间线 + M5/M6/M9 + M7 底部栏 全在', async () => {
    await mountMobile('/demo/job_1')
    // M4：顶部黑条下方的头部与五段纵向时间线
    expect($('#m-detail-state'), '进度页的状态徽标').toBeTruthy()
    expect($('#m-steps')).toBeTruthy()
    expect($$('#m-steps [data-m-step-row]').length, '五段').toBe(5)
    expect($$('#m-steps [data-m-step-row]').every((r) => r.getAttribute('data-stage') != null), '每段带 data-stage').toBe(true)
    // M6 日志盒
    expect($('#m-log-box')).toBeTruthy()
    // M9 折叠段
    expect($('#m-sections')).toBeTruthy()
    // M7 底部操作栏（三个按钮都在）
    expect($('#m-actionbar')).toBeTruthy()
    expect($('#m-action-cancel')).toBeTruthy()
    expect($('#m-action-rerun')).toBeTruthy()
    expect($('#m-action-term')).toBeTruthy()
    // 顶栏此时是进度页形态：有返回键、标题是「项目 · 目录」
    expect($('#m-back'), '进度页要有返回键').toBeTruthy()
    expect($('#m-title')?.textContent).toBe('demo · A1_1')
    // 首页的块不该同时挂着
    expect($('[data-m-row="active"]')).toBeNull()
  })

  it('🔴 点「返回」回到首页（不是只改 URL 而界面不动）', async () => {
    await mountMobile('/demo/job_1')
    click('#m-back')
    expect($('#m-actionbar'), '回首页后底部栏要消失').toBeNull()
    expect($('#m-header')).toBeTruthy()
    expect($('[data-m-row="active"]'), '首页的进行中卡要回来').toBeTruthy()
  })
})

describe('集成 · 跨模块的一次真实交互（M1 → M8 → M11 → M10）', () => {
  it('🔴 点「发起」→ 终端弹层出现；点「复制命令」→ toast 可见', async () => {
    await mountMobile('/')
    // M1 的「发起」按钮（onOpenTerm 接的是 M11 的状态）
    click('#m-open-term')
    expect($('#m-sheet-term'), 'M8 终端弹层要真的打开').toBeTruthy()
    expect($('#m-term-preview')?.textContent, '预览里要有可复制的整行命令').toContain('forge run')
    // M8 的「复制命令」→ M11 的 useCopy → M10 的 toast
    click('#m-term-copy')
    // ⚠️ 必须让出一个微任务：`useCopy` 里是 `await copyText(...)` 之后才 `toast(...)`
    // ——同步断言会读到**更新前**的那一帧，现象是"toast 没出来"（而它其实出来了）。
    await act(async () => {
      await Promise.resolve()
    })
    const toast = $('#m-toast')
    expect(toast, 'toast 要挂在移动外壳里').toBeTruthy()
    expect(toast?.getAttribute('data-state'), '触发后要变成可见').toBe('visible')
  })
})

describe('集成 · B3 引导卡（§5.2：没有进行中的构建时）', () => {
  it('有进行中 ⇒ 引导卡不渲染（它与进行中卡同一格，二者互斥）', async () => {
    await mountMobile('/', RUNNING)
    expect($('#m-guide')).toBeNull()
    // m4：有进行中时**反过来必须有**「正在进行」标题——两态互斥、各有一个标志物。
    expect($('#m-active-title')?.textContent).toBe('正在进行')
    expect($$('[data-m-row="active"]').length).toBeGreaterThan(0)
  })

  it('🔴 有记录但没在跑 ⇒ 引导卡在，命令 = 最近一条记录 + ` --open`，点它能复制并出 toast', async () => {
    // 触发条件是「没有进行中的构建」，**不是**「没有任何记录」——这张卡教的是怎么发起下一轮。
    await mountMobile('/', [{ ...RUNNING[0], status: 'succeeded' }])
    expect($('#m-guide')).toBeTruthy()
    // m4：没有进行中 ⇒ **不能**留下一个空标题（设计稿是 sc-if hasActive / sc-if noActive 两态）
    expect($('#m-active-title'), '没有进行中时不该有「正在进行」标题').toBeNull()
    expect($('[data-m-row="active"]'), '这时不该有进行中卡').toBeNull()
    expect($('#m-guide-copy')?.textContent).toContain('forge run ./gradlew :app:assembleDebug --open')

    click('#m-guide-copy')
    await act(async () => {
      await Promise.resolve()
    })
    expect($('#m-toast')?.getAttribute('data-state'), '复制要走 M11 的 useCopy → M10 的 toast').toBe('visible')
  })

  it('一条记录都没有 ⇒ 用设计稿的示例命令兜底（§5.11 禁止的是编造数据，这是设计稿原文）', async () => {
    await mountMobile('/', [])
    expect($('#m-guide-copy')?.textContent).toContain('forge run ./gradlew :app:assembleDebug --open')
  })
})

describe('集成 · 约定核对（集成是最后一道关卡）', () => {
  it('移动端所有稳定 id 都带 `m-` 前缀（约定 ① 不靠人记得）', async () => {
    await mountMobile('/demo/job_1')
    const ids = $$('[id]').map((el) => el.id)
    const bad = ids.filter((id) => !id.startsWith('m-'))
    expect(bad, `这些 id 没带 m- 前缀：${bad.join(', ')}`).toEqual([])
  })

  it('两套外壳不会同时挂着（`data-shell` 与 DOM 一致）', async () => {
    await mountMobile('/demo/job_1')
    expect($('#m-shell')).toBeTruthy()
    expect($('#topbar'), 'PC 外壳不该在').toBeNull()
  })
})

describe('集成 · 点目录行 ⇒ 进工作目录页（W 第二轮）', () => {
  it('🔴 一次点击走完整条链：写 `?ws=` → 视图切换 → 返回时两边一起回首页', async () => {
    // 为什么非要有这一条：`onPickWs`、`buildWsPageProps`、`WsPageM` 各自都有单测，但
    // **「点击 → URL → 视图切换」这条接缝在任何一层都没被覆盖**（§115：验收粒度等于改动
    // 粒度，缺陷长在没被覆盖的接缝上）。写错 `view` 的优先级、或写入器忘了同步 state，
    // 上面那些测试**全都还是绿的**。
    await mountMobile('/')
    // 正对照：进之前两处都不该有 ws 的痕迹——否则后面那两条断言可能是空转的。
    expect($('#m-ws-card'), '进之前不该有 W 页').toBeNull()
    expect(window.location.search).not.toContain('ws=')

    // 目录名从 DOM 读，不写死：排序默认值是另一个维度的断言，这条只测"点击进页"。
    const row = $('[data-m-row="ws"]')
    if (!row) throw new Error('首页没有目录行——夹具或渲染有问题')
    const folder = row.getAttribute('data-m-folder')
    expect(folder, '目录行必须带 data-m-folder').toBeTruthy()

    click('[data-m-row="ws"]')
    await act(async () => {
      await new Promise((r) => setTimeout(r, 10))
    })

    expect(window.location.search, 'URL 必须记下这一页（设计稿要的是可分享深链）').toContain(`ws=${folder}`)
    expect($('#m-ws-card'), 'W 页真的渲染了').not.toBeNull()
    expect($('#m-ws-folder')?.textContent).toBe(folder)

    // 返回：状态与 URL **必须一起**回首页。`?ws=` 留在 URL 而界面已回首页、或反过来
    // 界面没回而 URL 已清，都是同一类「两边各自看都正常」的分叉（`lib/route.ts:62-65`）。
    click('#m-back')
    await act(async () => {
      await new Promise((r) => setTimeout(r, 10))
    })
    expect(window.location.search, 'URL 里的 ?ws= 必须跟着消失').not.toContain('ws=')
    expect($('#m-ws-card'), '回到首页').toBeNull()
  })
})

describe('集成 · W 页的空守卫：模型给 null 时外壳要出声（visual-qa 验收提出的缺口）', () => {
  it('🔴 深链到没有记录的目录 ⇒ 点「重跑上次」弹 toast，而不是静默什么都不做', async () => {
    // 为什么非要这条：`buildWsPageProps` 把空目录的 `last` 交付成 `null`（模型层两条用例钉着），
    // `WsPageM` 只负责把点击转出去（组件层钉着）—— 但**"null ⇒ 外壳 toast"这一跳两边都没测**。
    // 形状与第二轮那条接缝测试同源（§115）：改成静默 `return` 的话，按钮点了没反应，
    // 而模型层与组件层的测试**全都还是绿的**。
    await mountMobile('/?ws=no_such_folder')
    // 正对照：确实进到了 W 页、且确实是「0 条」——否则点到的可能是另一条路。
    expect($('#m-ws-card'), '深链应当进 W 页').not.toBeNull()
    expect($('#m-ws-count')?.textContent).toBe('0 条')
    expect($('#m-toast')?.getAttribute('data-state'), '点之前不该有 toast').not.toBe('visible')

    click('#m-ws-rerun')
    await act(async () => {
      await new Promise((r) => setTimeout(r, 10))
    })

    const toast = $('#m-toast')
    expect(toast?.getAttribute('data-state'), '点之后要弹出来').toBe('visible')
    expect(toast?.textContent).toContain('没有可重跑的记录')
  })
})

describe('集成 · 管理构建历史的两层浮层真的挂在外壳上（2026-09-15）', () => {
  /** 一条**已结论**的记录（`TERMINAL` 四值之一）——只有它才允许删。 */
  const DONE: Job[] = [
    {
      id: 'job_done',
      project: 'demo',
      cwd: '/ws/acme-app/A1_1',
      command: ['./gradlew', ':app:assembleDebug'],
      status: 'succeeded',
      startedAt: 1000,
      finishedAt: 2000,
      lastEventAt: Date.now(),
    },
  ]

  it('🔴 进度页点 ⋯ ⇒ 菜单真的挂上来了（组件单测只证明它自己画得对，接缝归这条）', async () => {
    // 为什么必须有这一层：`ActionSheetM` / `ConfirmSheetM` 各自的单测用的是**自己造的 props**
    // （§4.4 要的正是这个），所以"模型把 `history.sheet` 交付成 null、外壳没渲染它"这一跳
    // 在那两个文件里**一处都看不见**——它们各自全绿（§115/§136：缺陷长在接缝上）。
    await mountMobile('/demo/job_1')
    expect($('#m-action-sheet'), '点之前不该有菜单').toBeNull()

    click('#m-action-more')
    expect($('#m-action-sheet'), '点之后菜单要出来').not.toBeNull()
    expect($('#m-action-sheet-title')?.textContent).toBe('更多操作')
    // 三行动作，值就是契约里的 key（`data-m-sheet-item` 同类多个 ⇒ 用 data-* 不用 id）
    expect($$('[data-m-sheet-item]').map((e) => e.getAttribute('data-m-sheet-item'))).toEqual([
      'copy-job-id',
      'copy-link',
      'delete',
    ])
    // 点取消 ⇒ 关掉（受控：外壳持有 `sheetSpec`，组件自己不关）
    click('#m-action-sheet-cancel')
    expect($('#m-action-sheet')).toBeNull()
  })

  it('🔴 进行中的记录：删除那一行**禁用并写明原因**，点它不会弹出确认框', async () => {
    // `job_1` 是 running。判据是"点了之后确认框**不**出现"——只看 `disabled` 属性的话，
    // 一个 `disabled` 写了但 `onSelect` 照旧接上的实现同样能过（§㊸）。
    await mountMobile('/demo/job_1')
    click('#m-action-more')
    const del = $('[data-m-sheet-item="delete"]') as HTMLButtonElement
    expect(del.disabled, '还在跑的不许删').toBe(true)
    expect(del.title, '禁用原因必须说得出').toBe('还在进行中，先取消再删')
    click('[data-m-sheet-item="delete"]')
    expect($('#m-confirm-sheet'), '点了也不该有确认框').toBeNull()
    // 对照：菜单仍然开着（不是"整页被换掉了"造成的假通过）
    expect($('#m-action-sheet')).not.toBeNull()
  })

  it('🔴 已结论的记录：点删除 ⇒ 确认框出现；点取消 ⇒ 消失且留在原页（没删成就不许导航）', async () => {
    await mountMobile('/demo/job_done', DONE)
    click('#m-action-more')
    click('[data-m-sheet-item="delete"]')
    // 菜单先关（删除走的是确认框那条路，不是"菜单里直接执行"）
    expect($('#m-action-sheet'), '菜单该让位给确认框').toBeNull()

    const confirm = $('#m-confirm-sheet')
    expect(confirm, '确认框要出来').not.toBeNull()
    expect(confirm?.getAttribute('data-variant'), '不可逆动作走 destructive 语气').toBe('destructive')
    // ⚠️ 标题没有自己的 id（`#m-confirm-sheet` 下第一个 `div` 是**遮罩**，不是标题）
    // ——所以这条只能读整块文本；下面那条 message 才走锚点。
    expect(confirm?.textContent).toContain('删除这条构建记录？')
    // 🔴 **移动端给不出「撤销」，正文就不许承诺那 10 秒**（qa 2026-09-15 打回的那一条）：
    // 原先正文照旧写「10 秒内可撤销」，而删除后 toast 上**可点的「撤销」数全程为 0**
    // ⇒ 用户去找一个不存在的按钮（§㉞：不是不说话，是说了但说错了）。
    // 判据两头都要钉：既要说出**真有的**那条路（回收站），也要**不含**那句假承诺
    // ——只钉前者的话，"两句都写上去"的实现照样能过。
    const msg = $('#m-confirm-sheet-msg')?.textContent ?? ''
    expect(msg, '必须说清真的能走的那条路').toContain('之后仍能在回收站里手动还原')
    expect(msg, '不许承诺一个移动端没有的入口').not.toContain('10 秒内可撤销')
    // ⚠️ **这是一条能力断言，不是永久禁令**：哪天移动端真做出了能显示动作的撤销入口
    // （`ToastM` 支持 `onAction` + 这里传 `undoable: true`），**下面这句要跟着一起翻**
    // ——不翻的话它会变成一条**假红**，而假红和真红的输出同形，下一个人会先去怀疑自己的实现。
    // （2026-09-15 reviewer 提的边界；它同时也是「有人把 `undoable` 改回 `true`」的**唯一一条**
    //  会响的防线——mutation 实测：删掉 `useMobileModel` 里那句 `undoable: false`
    //  ⇒ 全量 1078 条里 1 failed，就是这条。）

    click('#m-confirm-sheet-cancel')
    expect($('#m-confirm-sheet'), '取消后确认框要消失').toBeNull()
    // 🔴 这条才是 `confirmAndDelete` 那个返回值的判据：取消**不算删成**，不能导航。
    // 一个不看返回值、点完就 `navigate('/')` 的实现会在这里红（`#m-actionbar` 会消失）。
    expect($('#m-actionbar'), '取消之后仍应留在进度页').not.toBeNull()
    expect($('#m-action-sheet'), '不该顺手把菜单也弹回来').toBeNull()
  })
})

/**
 * 集成 · 排障（设计稿 §11.1 的移动端形态）。
 *
 * 🔴 这一条防的是**形态错**：移动端要的是**独立整页**，不是桌面那个 600px 抽屉。
 * 单独的组件测试两种形态都渲染得出来（`variant` 只是个 prop），
 * 只有把真外壳挂起来才能回答「点顶栏那个图标，出来的是整页还是覆盖层」。
 */
describe('集成 · 排障整页', () => {
  it('🔴 顶栏「排障」出去的是**独立整页**（无覆盖层、无 600px 抽屉），返回键回来源页', async () => {
    await mountMobile('/demo/job_1')
    // 来源页：进度页（有底部操作栏）
    expect($('#m-actionbar'), '起点该是进度页').not.toBeNull()

    click('#m-diag')
    // 整页形态：`#diag-page` 在，覆盖层与抽屉**都不在**
    expect($('#diag-page'), '移动端是整页').not.toBeNull()
    expect($('#diag-overlay'), '整页不该有覆盖层（它下面没有东西要被盖住）').toBeNull()
    expect($('#diag-drawer')).toBeNull()
    // 顶栏换成本页的标题与返回（同一个组件、换一组 props）
    expect($('#m-title')?.textContent).toBe('排障')
    expect($('#m-back'), '整页要靠顶栏返回键退出').not.toBeNull()
    // 底部操作栏让位（它属于进度页，在排障页上按下去会操作别的构建）
    expect($('#m-actionbar'), '排障页不该留着进度页的操作栏').toBeNull()
    // 两块卡片都在，且上报**预选了这条构建**（入口在进度页 ⇒ 范围=该 job）
    expect($('#diag-card-report')).not.toBeNull()
    expect($('#diag-card-selftest')).not.toBeNull()
    expect($('#diag-scope-job')?.getAttribute('data-active'), '来源页有 job ⇒ 预选"挂在这条构建上"').toBe('true')
    expect($('#diag-scope-job')?.getAttribute('disabled')).toBeNull()

    // 返回 ⇒ 回来源页，且不残留排障页
    click('#m-back')
    expect($('#diag-page'), '返回后整页要消失').toBeNull()
    expect($('#m-title')?.textContent).not.toBe('排障')
    expect($('#m-actionbar'), '回到进度页，操作栏该回来').not.toBeNull()
  })

  it('首页顶栏进去时没有选中构建 ⇒ 范围退成"整机"（预选 job 那个选项禁用）', async () => {
    await mountMobile('/')
    click('#m-diag')
    expect($('#diag-page')).not.toBeNull()
    expect($('#diag-scope-job')?.getAttribute('data-active'), '没有 job 就不该预选它').toBe('false')
    expect(($('#diag-scope-job') as HTMLButtonElement).disabled, '没有 jobId 就选不了这一档').toBe(true)
    expect($('#diag-scope-machine')?.getAttribute('data-active')).toBe('true')
  })
})
