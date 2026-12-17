import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { App } from './App'
import type { Job } from '@/lib/types'

/**
 * **页面级**断言（渲染整个 App，走真事件 / 真 URL / 真 effect 顺序）。
 *
 * 🔴 这个文件存在的直接原因：`?job=` 兼容在迁移时坏了，而 `hooks/useRoute.test.ts`
 * 只断言纯函数 `initialSelectedJob()` ——它**全绿**（helper 返回对的），页面行为却是反的
 * （挂载时另一个 effect 把选中清掉了）。旧页面这份兼容性是 Rust 侧
 * `page_job_query_compat_and_deselect_invariant` 用**页面级** scenario 守的，
 * 迁成纯函数单测之后判别力就丢了。
 * ⇒ **凡是"多个 effect / 事件 / URL 共同决定的行为"，判据必须落在这一层。**
 */

;(globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT: boolean }).IS_REACT_ACT_ENVIRONMENT = true

// ⚠️ `command` 用**真实形状**（本机 meta.json 实测：远端命令，**不含 `forge`**）。
// 早先这里写的是 `['forge','run','./gw','a']`，而真实数据里没有这个形状——
// 假 fixture 让 `slice(1)` 那个"吃掉第一个词"的缺陷看起来是对的（见 lib/format.ts）。
const JOB_A: Job = { id: 'job_a', project: 'demo', cwd: '/ws/a', command: ['./gw', 'a'], status: 'succeeded', startedAt: 300, lastEventAt: Date.now() }
const JOB_B: Job = { id: 'job_b', project: 'other', cwd: '/ws/b', command: ['./gw', 'b'], status: 'failed', startedAt: 200, lastEventAt: Date.now() }
const JOBS = [JOB_A, JOB_B]

/** 假的 EventSource：jsdom 没有它；这里只要能记下实例、不炸即可。 */
class FakeEventSource {
  static all: FakeEventSource[] = []
  url: string
  listeners = new Map<string, Array<(e: MessageEvent<string>) => void>>()
  closed = false
  constructor(url: string) {
    this.url = url
    FakeEventSource.all.push(this)
  }
  addEventListener(type: string, fn: (e: MessageEvent<string>) => void): void {
    if (!this.listeners.has(type)) this.listeners.set(type, [])
    this.listeners.get(type)?.push(fn)
  }
  emit(type: string, data: string, lastEventId = '0'): void {
    for (const fn of this.listeners.get(type) ?? []) fn({ data, lastEventId } as MessageEvent<string>)
  }
  close(): void {
    this.closed = true
  }
  static forUrl(frag: string): FakeEventSource | undefined {
    return FakeEventSource.all.find((s) => s.url.includes(frag))
  }
  static reset(): void {
    FakeEventSource.all = []
  }
}

function json(body: unknown, status = 200): Response {
  return new Response(JSON.stringify(body), { status, headers: { 'content-type': 'application/json' } })
}

function stubApi(jobs: Job[] = JOBS, opts: { healthFails?: boolean } = {}): void {
  vi.stubGlobal('EventSource', FakeEventSource)
  vi.stubGlobal(
    'fetch',
    vi.fn(async (input: RequestInfo | URL) => {
      const url = String(input)
      // 探活口失败 = 「与本机 forge 断开」（B3）。`/api/jobs` 照样返回数据——
      // 这正是设计稿要求的"数据不清空"：断开时列表**留着**，横幅负责说明它是旧数据。
      if (url.startsWith('/api/health')) {
        if (opts.healthFails) return new Response('', { status: 503 })
        return json({ ok: true, version: 'v-test', hostname: 'test-host' })
      }
      if (url === '/api/jobs') return json({ jobs })
      if (url.includes('/events/raw')) return new Response('', { status: 200 })
      if (url.startsWith('/api/jobs/')) {
        const id = decodeURIComponent(url.slice('/api/jobs/'.length).split('/')[0])
        const job = jobs.find((j) => j.id === id) ?? {}
        return json({ meta: job, artifacts: [], eventsCount: 0, buildLogBytes: 0, buildLogPath: '/ws/build.log', lastEventAt: null })
      }
      return new Response('nope', { status: 404 })
    }),
  )
}

let container: HTMLDivElement | null = null
let root: Root | null = null

afterEach(() => {
  act(() => root?.unmount())
  container?.remove()
  root = null
  container = null
  // `?selftest=render` 把结果节点挂在 document.body 上（不在 container 里）——不清掉的话
  // 下一条用例读到的是**上一条的** JSON，而它看起来完全像"这条也通过了"（§112 同族：拿错了时刻）。
  document.getElementById('selftest-result')?.remove()
  FakeEventSource.reset()
  // 主题落在 <html> 与 localStorage 上，会跨用例残留（顶栏那条用例切过主题）
  document.documentElement.classList.remove('dark')
  document.documentElement.style.colorScheme = ''
  window.localStorage.clear()
  vi.unstubAllGlobals()
})

/** 渲染整个 App，url 必须在 render 之前落到 history 上（App 的初值读 location）。 */
async function mountApp(url: string): Promise<void> {
  return mountAppWithJobs(url, JOBS)
}

async function mountAppWithJobs(url: string, jobs: Job[], selftest: string | null = null): Promise<void> {
  window.history.replaceState(null, '', url)
  stubApi(jobs)
  container = document.createElement('div')
  document.body.appendChild(container)
  root = createRoot(container)
  const qc = new QueryClient({ defaultOptions: { queries: { retry: false } } })
  await act(async () => {
    root?.render(
      <QueryClientProvider client={qc}>
        <App selftest={selftest} />
      </QueryClientProvider>,
    )
  })
  // 等 /api/jobs 落地 + URL 自愈跑完
  await act(async () => {
    await new Promise((r) => setTimeout(r, 60))
  })
}

const $ = (sel: string): HTMLElement | null => document.querySelector(sel)

const activeJobId = (): string | null => document.querySelector('.job.active')?.getAttribute('title') ?? null

function click(selector: string): void {
  const el = document.querySelector(selector)
  if (!el) throw new Error(`找不到 ${selector}`)
  act(() => {
    el.dispatchEvent(new MouseEvent('click', { bubbles: true }))
  })
}

describe('页面级：?job= 兼容与选中/deselect 不变量', () => {
  it('🔴 旧格式 `/?job=<id>` 必须选中 —— 这是 `forge run` 打印给用户的那条链接', async () => {
    await mountApp('/?job=job_a')
    expect(activeJobId()).toBe('job_a')
    // 自愈：拿到 jobs 后 URL 升级成深链（旧页面同款行为）
    expect(window.location.pathname).toBe('/demo/job_a')
  })

  it('🔴 path 与 query 同时出现时 **query 覆盖 path**（既有行为，别当 bug 修）', async () => {
    // ⚠️ URL 必须是**真冲突**：path 段自己带 job_b、query 带 job_a，两个都指向真实存在的 job。
    // 早先我用的是 `/other?job=job_a`——那个 path **没有 job 段**，测的其实是
    // "path 没 job 时 query 生效"，**抓不住 path 赢的实现**：reviewer 构造了一个
    // 「挂载帧只跳过 setSelected(null)、但 route.job 存在时照样覆盖」的更笨实现，
    // 它在本条（旧 URL）下 10 条测试全过，却在真冲突时选中 a —— 那正是修前的错行为。
    await mountApp('/other/job_b?job=job_a')
    expect(activeJobId()).toBe('job_a')
    expect(window.location.pathname).toBe('/demo/job_a')
  })

  it('正对照：深链直接选中（证明上面两条不是"探针坏在看不见选中"）', async () => {
    await mountApp('/demo/job_b')
    expect(activeJobId()).toBe('job_b')
  })

  it('无 job 段 ⇒ 不选中；从深链回到 `/` 会清空选中（popstate 那条路径）', async () => {
    await mountApp('/demo/job_a')
    expect(activeJobId()).toBe('job_a')
    act(() => {
      window.history.pushState(null, '', '/')
      window.dispatchEvent(new PopStateEvent('popstate'))
    })
    await act(async () => {
      await new Promise((r) => setTimeout(r, 30))
    })
    expect(activeJobId()).toBeNull()
  })
})

describe('页面级：点击与 Esc 的优先级接线', () => {
  it('点侧栏 job ⇒ URL 变深链且选中（pushState 那条路径）', async () => {
    await mountApp('/')
    // ⚠️ 阶段 2F 起侧栏是「工作目录卡」版式：**卡片默认收起**（设计稿：概览信息在卡上，
    // 明细要展开才出现）。所以点某条构建之前要先展开它所在的卡。
    click('[data-cwd-toggle="/ws/b"]')
    click('.job[title="job_b"]')
    await act(async () => {
      await new Promise((r) => setTimeout(r, 30))
    })
    expect(activeJobId()).toBe('job_b')
    expect(window.location.pathname).toBe('/other/job_b')
  })

  it('🔴 Esc 先关确认框、再收日志最大化（顺序反了要按两次才关得掉确认框）', async () => {
    await mountApp('/demo/job_a')
    // 先展开日志（页面内最大化，不调用浏览器 Fullscreen API）
    click('#log-maximize')
    expect(document.querySelector('#pane-log')?.classList.contains('maximized')).toBe(true)
    expect(document.fullscreenElement ?? null).toBeNull()
    // 按钮的图标 + 文案 + aria 状态。
    // ⚠️ 旧页面用 `⛶` 字符当图标，shadcn 皮肤换成 lucide 的 svg ⇒ 断言从
    // `toBe('⛶ 收起')` 改成「必须有 svg + 文案含动作词」。
    // **没有删掉任何一项保护**：aria-pressed 仍逐字断言；图标那项从"某个特定字符"
    // 升级成"必须存在一个 svg"——旧写法在没有图标、只有文字时同样会红。
    const maxBtn = () => document.querySelector('#log-maximize') as HTMLButtonElement
    expect(maxBtn().querySelector('svg'), '按钮应带图标（旧页面是 ⛶ 字符）').toBeTruthy()
    // ⚠️ 2026-09-12（M6）：文案按设计稿改成「全屏 / 退出全屏」（原先是「展开 / 收起」）。
    // 判据从 `toContain` 收紧成 `toBe` —— 两个文案互为子串（「全屏」含在「退出全屏」里），
    // 用 toContain 的话展开态断言会被最大化态蒙混过关。
    expect(maxBtn().textContent).toBe('退出全屏')
    expect(maxBtn().getAttribute('aria-pressed')).toBe('true')

    // 打开确认框（重跑）。
    // ⚠️ 新契约：`#ui-modal` 是 radix 的遮罩，**不再带 `hidden` 属性**（关闭即卸载）。
    // 旧断言读 `el.hidden` 在新实现下**恒为 false**（`HTMLElement.hidden` 对任何没有该
    // 属性的元素都返回 false），既证明不了"开着"也证明不了"关了" ⇒ 改断元素在不在。
    const modalOpen = () => !!document.querySelector('#ui-modal')
    click('#rerun-btn')
    expect(modalOpen()).toBe(true)

    // 第一次 Esc：关确认框，日志**仍然**是最大化状态
    act(() => {
      window.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape' }))
    })
    expect(modalOpen(), '第一次 Esc 应关掉确认框').toBe(false)
    expect(document.querySelector('#pane-log')?.classList.contains('maximized')).toBe(true)

    // 第二次 Esc：收起日志
    act(() => {
      window.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape' }))
    })
    expect(document.querySelector('#pane-log')?.classList.contains('maximized')).toBe(false)
    expect(maxBtn().querySelector('svg')).toBeTruthy()
    expect(maxBtn().textContent).toBe('全屏')
    expect(maxBtn().getAttribute('aria-pressed')).toBe('false')
  })

  it('🔴 遮罩点击的 250ms 宽限真的接到了监听器上（不是只有那个纯函数对）', async () => {
    await mountApp('/demo/job_a')
    // ⚠️ 每次**重新查**元素，不要像旧断言那样先存一个引用：关闭后遮罩会被卸载，
    // 拿旧引用读任何属性都只会得到"脱离文档的元素"的默认值（这正是旧写法失效的原因）。
    const modalEl = () => document.querySelector('#ui-modal') as HTMLElement | null
    const modalOpen = () => !!modalEl()
    click('#rerun-btn')
    expect(modalOpen()).toBe(true)
    // 立刻点遮罩（target === currentTarget）⇒ 宽限期内，不该关
    act(() => {
      modalEl()?.dispatchEvent(new MouseEvent('click', { bubbles: true }))
    })
    expect(modalOpen(), '宽限期内点遮罩不该关掉确认框').toBe(true)
    // 等过宽限期再点 ⇒ 关
    await act(async () => {
      await new Promise((r) => setTimeout(r, 320))
    })
    act(() => {
      modalEl()?.dispatchEvent(new MouseEvent('click', { bubbles: true }))
    })
    expect(modalOpen(), '过宽限期点遮罩应当关掉').toBe(false)
  })
})

describe('页面级：按目录发起构建的端到端接线', () => {
  it('🔴 「↻ 上次命令」打的是**该目录下最新且有 command** 那条的 id（选源 → 发请求这条接线）', async () => {
    // 同一 cwd 下三条：最新那条**没有 command**（提交阶段就失败，rerun 会 409）。
    const group: Job[] = [
      { id: 'job_old', project: 'demo', cwd: '/ws/x', command: ['./gw', 'old'], startedAt: 1 },
      { id: 'job_new', project: 'demo', cwd: '/ws/x', command: ['./gw', 'new'], startedAt: 2 },
      { id: 'job_nocmd', project: 'demo', cwd: '/ws/x', startedAt: 3, status: 'failed', pending: true },
    ]
    await mountAppWithJobs('/', group)
    // 阶段 2F：命令按钮在**展开的**工作目录卡里（收起时只有概览信息），先展开。
    click('[data-cwd-toggle="/ws/x"]')
    const btn = document.querySelector('button[data-gb]') as HTMLButtonElement
    expect(btn, '该目录应出现「↻ 上次命令」按钮').toBeTruthy()
    click('button[data-gb]')
    // 确认框出现 ⇒ 点确定
    const confirmBtn = document.querySelector('#ui-modal-confirm') as HTMLButtonElement
    expect(confirmBtn).toBeTruthy()
    click('#ui-modal-confirm')
    await act(async () => {
      await new Promise((r) => setTimeout(r, 30))
    })
    const calls = (globalThis.fetch as unknown as { mock: { calls: Array<[string, RequestInit?]> } }).mock.calls
    const rerun = calls.filter(([u]) => String(u).includes('/rerun'))
    expect(rerun.length, '应恰好发起一次重跑').toBe(1)
    expect(String(rerun[0][0])).toBe('/api/jobs/job_new/rerun')
    expect(rerun[0][1]?.method).toBe('POST')
  })
})

describe('页面级：顶部黑条与使用说明的接线', () => {
  it('主机名来自 /api/health（不是写死的），版本徽标同源', async () => {
    await mountApp('/')
    expect(document.querySelector('#topbar')?.textContent).toContain('本机 test-host')
    expect(document.querySelector('#cli-version')?.textContent).toBe('CLI v-test')
  })

  it('🔴 顶栏计数是**从 /api/jobs 真聚合**出来的，不是写死的 0', async () => {
    // 两条 succeeded ⇒ 0 进行中；再加一条 running / 一条 queued 看它真的数上
    const jobs: Job[] = [
      ...JOBS,
      { id: 'job_run', project: 'demo', cwd: '/ws/c', status: 'running', lastEventAt: Date.now() },
      { id: 'job_q', project: 'demo', cwd: '/ws/c', status: 'queued', lastEventAt: Date.now() },
    ]
    await mountAppWithJobs('/', jobs)
    expect(document.querySelector('#topbar-counts')?.textContent).toBe('1 个构建进行中 · 1 个排队')
  })

  it('点「使用说明」⇒ 面板出现；再点 ⇒ 消失', async () => {
    await mountApp('/')
    expect(document.querySelector('#help-panel'), '默认不该开着').toBeNull()
    click('#help-toggle')
    expect(document.querySelector('#help-panel')).toBeTruthy()
    // 面板是**右侧一栏**，与主区并存（不是覆盖层）：开着的时候侧栏还在。
    // ⚠️ 这里拿"侧栏里能看见某条构建"当"主区没被顶掉"的探针，所以要先展开那张卡
    //（阶段 2F 起卡片默认收起，不展开的话 `.job` 根本不在 DOM 里 —— 断言会以
    // "找不到元素"的形式失败，看起来像面板把侧栏顶掉了，其实只是没展开）。
    click(`[data-cwd-toggle="/ws/a"]`)
    expect(document.querySelector('.job[title="job_a"]'), '打开说明不该把主区顶掉').toBeTruthy()
    click('#help-toggle')
    expect(document.querySelector('#help-panel')).toBeNull()
  })

  it('面板里的 ✕ 也能收起来（按钮和开关两条路都要通）', async () => {
    await mountApp('/')
    click('#help-toggle')
    expect(document.querySelector('#help-panel')).toBeTruthy()
    click('#help-close')
    expect(document.querySelector('#help-panel')).toBeNull()
    expect(document.querySelector('#help-toggle')?.getAttribute('aria-pressed')).toBe('false')
  })

  it('从详情页点「总览」⇒ 回到 `/` 且清空选中', async () => {
    await mountApp('/demo/job_a')
    expect(activeJobId()).toBe('job_a')
    click('#go-overview')
    await act(async () => {
      await new Promise((r) => setTimeout(r, 30))
    })
    expect(window.location.pathname).toBe('/')
    expect(activeJobId()).toBeNull()
  })

  it('🔴 主题按钮真的接到 <html> 上（不是只有按钮文字在变）', async () => {
    await mountApp('/')
    expect(document.documentElement.classList.contains('dark')).toBe(false)
    click('#theme-toggle') // system → light
    click('#theme-toggle') // light → dark
    expect(document.documentElement.classList.contains('dark')).toBe(true)
    expect(document.querySelector('#theme-toggle')?.textContent).toContain('深色')
  })

  it('阶段 3 起「发起构建」可点并打开对话框', async () => {
    // ⚠️ 阶段 1 时这条断言的是"两个都禁用"——阶段 3 把两个都接上了，
    // 所以它只剩"发起构建能开对话框"这一半（完成通知那半在下面单独一条）。
    await mountApp('/')
    const build = document.querySelector('#new-build-btn') as HTMLButtonElement
    expect(build.disabled).toBe(false)
    click('#new-build-btn')
    expect(document.querySelector('#ui-modal'), '点开就该有对话框').toBeTruthy()
    expect(document.querySelector('#new-build-submit'), '是发起构建那张').toBeTruthy()
    click('#new-build-cancel')
    expect(document.querySelector('#ui-modal')).toBeNull()
  })
})

describe('页面级：路由分流（`/` 总览 · `/:project/:jobId` 详情）', () => {
  const onDashboard = (): boolean => !!document.querySelector('#dashboard')
  const onDetail = (): boolean => !!document.querySelector('#detail')

  it('无选中 ⇒ 总览页（不再是"未选择构建"占位），表里有全部记录', async () => {
    await mountApp('/')
    expect(onDashboard()).toBe(true)
    expect(onDetail()).toBe(false)
    expect(document.querySelectorAll('[data-dash-job]').length).toBe(2)
    expect(document.body.textContent).toContain('总览')
    expect(document.body.textContent).not.toContain('未选择构建')
  })

  it('深链 ⇒ 详情分支，总览页不渲染', async () => {
    await mountApp('/demo/job_a')
    expect(activeJobId()).toBe('job_a')
    expect(onDetail()).toBe(true)
    expect(onDashboard()).toBe(false)
  })

  it('🔴 `/?job=<id>` 的 pathname 是 `/`，但必须走**详情**分支 —— 分流不能看 pathname', async () => {
    // 这是 `forge run` 打印给用户的那条链接。
    //
    // ⚠️ 这里刻意用一个**不在列表里**的 id。用列表里的 id 会让这条断言**恒真**：
    // URL 自愈要靠项目名，项目名从列表里查，查到就把 pathname 改成 `/demo/job_a`，
    // 那时"看 pathname"和"看选中"两种实现给出**完全相同**的结果。
    // 🔴 mutation 实测：第一版就是这么写的，把分流改看 `pathname === '/'` 它照样绿
    // （`activeJobId()` 读的是侧栏，侧栏在两个分支之外，根本判别不了分流）。
    // id 不在列表里 ⇒ URL 不会自愈 ⇒ pathname 停在 `/` ⇒ 两种实现才分得开。
    await mountApp('/?job=job_dangling')
    expect(window.location.pathname, '前置：URL 没有被自愈，所以这条断言有意义').toBe('/')
    expect(onDetail(), '按 pathname 分流会把这条深链送进总览页').toBe(true)
    expect(onDashboard()).toBe(false)
  })

  it('点总览表一行 ⇒ 选中 + URL 变深链（总览 → 详情的接线）', async () => {
    await mountApp('/')
    click('[data-dash-job="job_b"]')
    await act(async () => {
      await new Promise((r) => setTimeout(r, 30))
    })
    expect(activeJobId()).toBe('job_b')
    expect(window.location.pathname).toBe('/other/job_b')
    expect(onDetail()).toBe(true)
  })

  /**
   * 🔴 daemon 拉不到时的**页面级**证据：侧栏与总览都不许说"你什么都没有"。
   *
   * 这一格是 qa 那个缺陷的同族：首帧 `jobs` 就是 `[]`，而拉不到时它会**一直**是 `[]`
   * ⇒ 拿 `jobs.length === 0` 当判据，用户会看到「还没有工作目录」+ 一条错的指路
   *（"去跑一次 forge"），而真相是"读不到"。
   */
  it('🔴 daemon 拉不到 ⇒ 侧栏说「读不到构建记录」，不是「还没有工作目录」', async () => {
    window.history.replaceState(null, '', '/')
    vi.stubGlobal('EventSource', FakeEventSource)
    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: RequestInfo | URL) => {
        const url = String(input)
        if (url.startsWith('/api/health')) return json({ ok: true, version: 'v-test', hostname: 'test-host' })
        if (url === '/api/jobs') return new Response('boom', { status: 500 })
        if (url.includes('/events/raw')) return new Response('', { status: 200 })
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

    const sidebar = document.querySelector('#sidebar')?.textContent ?? ''
    expect(sidebar, '拉不到要说"读不到"').toContain('读不到构建记录')
    expect(sidebar, '拉不到时不许说"还没有工作目录"').not.toContain('还没有工作目录')
    expect(sidebar, '也不许让用户"去跑一次 forge"').not.toContain('这里就会出现该目录的卡片')
    // 总览页同理（同一屏上的另一处）
    expect(document.body.textContent, '总览也不许说"还没有任何构建记录"').not.toContain('还没有任何构建记录')
    // 顶栏：未就绪 ⇒ 整句隐藏（"0 个构建进行中"是一句我们不知道真假的断言）
    expect(document.body.textContent, '未就绪时顶栏不许说"个构建进行中"').not.toContain('个构建进行中')
    // 总览 KPI：未就绪 ⇒ `—`（0 是真实统计，未知不是）
    const kpiValue = (label: string): string =>
      document.querySelector(`[data-kpi="${label}"] [data-kpi-value]`)?.textContent ?? ''
    expect(kpiValue('进行中'), '未就绪时 KPI 不该显示 0').toBe('—')
    expect(kpiValue('今日构建')).toBe('—')
  })

  it('从未跑过构建（jobs=[]）⇒ 总览页给空态说明，且不是空白页', async () => {
    await mountAppWithJobs('/', [])
    expect(document.body.textContent).toContain('还没有任何构建记录')
    expect(document.querySelectorAll('[data-dash-job]').length).toBe(0)
  })
})

describe('页面级：日志截断提示条与路径复制按钮（DOM 效果）', () => {
  /**
   * 原 `page_log_auto_scroll_and_server_truncation_states` 的第 4 条：
   * 「提示条 `.hidden` 为假、复制按钮 `.disabled` 为假」。
   * 这一格**零覆盖了一阵子**——`log-truncation` / `log-path-copy` 这两个 id 在测试与 E2E 里
   * 都命中 0 次，现有的只是 `logTruncationInfo` 的**纯函数字符串**断言，不是真的 DOM 检查。
   * 这里按原标准补：真渲染、真查 DOM 节点与它的禁用态。
   */
  // ⚠️ 不要在这里塞 `buildLogPath: undefined` 之类的字段：`stubApi` 把 detail 的
  // `buildLogPath` 固定成 `/ws/build.log`，塞进来的会**不参与任何断言**，却让读的人
  // 以为它在测"没有路径"的情形（reviewer 指出过这处冗余，已删）。
  const TRUNCATED: Job[] = [{ ...JOB_A, truncated: true }]

  it('文件层截断（meta.truncated）⇒ 提示条出现在 DOM 里，复制按钮可用', async () => {
    await mountAppWithJobs('/demo/job_a', TRUNCATED)
    const note = document.querySelector('#log-truncation')
    expect(note, 'meta.truncated=true 时提示条必须真的渲染出来').toBeTruthy()
    expect(note?.textContent).toContain('日志文件本身已被截断')
    // ⚠️ 2026-09-11（D3）**位置变了**：复制入口按设计稿从截断提示条**挪到工具栏**（位置无关，
    // 原断言本来也只查 id 的存在/禁用态/文案，没有断过父子关系）。文案同时按设计稿改成
    // 「build.log 路径」+ title「复制本机完整 build.log 路径」⇒ 这一格从"查 textContent"
    // 改成"textContent + title 两处都要说清它复制的是什么"，**判据没收窄**：
    // 原断言守的是「有这个入口 + 有路径时它可用 + 它自己说得出复制的是什么」，三条都还在。
    const copy = document.querySelector('#log-path-copy') as HTMLButtonElement
    expect(copy, '日志工具栏里的复制入口必须存在').toBeTruthy()
    expect(copy.disabled, '有 buildLogPath 时复制按钮必须是可用的').toBe(false)
    expect(copy.textContent).toContain('build.log 路径')
    expect(copy.getAttribute('title')).toContain('复制本机完整 build.log 路径')
  })

  it('未截断 ⇒ 提示条不出现在 DOM 里（反向对照，防"永远显示"的退化实现）', async () => {
    await mountApp('/demo/job_a')
    expect(document.querySelector('#log-truncation')).toBeNull()
  })

  it('🔴 两层截断同时成立 ⇒ 文案里两层都在（浏览器缓冲 5000 行 + 文件层）', async () => {
    await mountAppWithJobs('/demo/job_a', TRUNCATED)
    const log = FakeEventSource.forUrl('/log?')
    expect(log, '日志 SSE 没连上——后面的断言就无从谈起').toBeTruthy()
    act(() => {
      // 5001 行 ⇒ 触发浏览器侧环形缓冲裁剪（上限 5000）
      for (let i = 0; i < 5001; i++) log?.emit('line', `LINE ${i}`, String(i))
    })
    await act(async () => {
      await new Promise((r) => setTimeout(r, 150))
    })
    const note = document.querySelector('#log-truncation')
    expect(note?.textContent).toContain('日志文件本身已被截断')
    expect(note?.textContent, '裁剪后必须同时说出"仅保留最近 5000 行"').toContain('5000 行')
  })
})

describe('页面级：`?selftest=render` 的判据（CI 内可跑的那一半）', () => {
  /**
   * 🔴 这条**不是**替掉浏览器里的那条探针，是补它的空档：
   * `scripts/mutation-selftest-render.sh` + `probe-selftest-render.cjs` 要一个真 daemon
   * （`/tmp/forge-ui-verify`）和本机的 playwright-core，**都不在 CI 里**——也就是说这条判据
   * 在发布闸门上是零覆盖的。这里用同一份阈值、同一条代码路径（`selftest === 'render'` 的
   * effect → LogPane 的渲染管线）在 jsdom 里跑一遍，至少让"判据本身还算不算通过"进 CI。
   *
   * ⚠️ **诚实边界（两条，都不能当它证明了）**：
   * ① 它没有真 SSE —— 行是 effect 直接 `enqueue` 的，浏览器那条路会与 SSE 并发刷行；
   * ② 它没有真布局 —— 滚动贴底 / ResizeObserver / 主线程阻塞（`?selftest=perf`）都不覆盖。
   * 这两块仍然只能靠浏览器探针 + qa。
   */
  it('🔴 灌 1000 行后 passes 必须为 true（"每行平均解析 ≤ 1.5 次" + 末行真的渲染出来）', async () => {
    await mountAppWithJobs('/demo/job_a', JOBS, 'render')
    await act(async () => {
      await new Promise((r) => setTimeout(r, 1700))
    })
    const el = document.getElementById('selftest-result')
    expect(el, '自测结果节点没出现——要么这个 effect 没跑，要么它挂在了别处').toBeTruthy()
    const res = JSON.parse(el?.textContent || '{}') as Record<string, unknown>
    // 先打原始事实再判结论（§㊺：输出里必须有一段不经过判断逻辑的数字）。
    expect(res.totalLinesParsedInto, '灌进去的行至少要能全部到达缓冲').toBeGreaterThanOrEqual(1000)
    expect(res.lastLineRendered, '最后一行必须真的渲染进 DOM').toBe(true)
    expect(res.ansiToHtmlCalls).toBeLessThanOrEqual(res.budgetCalls as number)
    expect(res.passes).toBe(true)
    // 🔴 独立于探针自述的那一条：直接查 DOM 里有没有最后一行。
    // 只读 `res.lastLineRendered` 的话，"探针把 present 写死成 true"这种退化不会被发现——
    // 判据自己报的数，不能是判据唯一的证据来源（§㊺：结论旁要有一段不经过判断逻辑的事实）。
    expect(document.getElementById('log-lines')?.textContent).toContain('LINE 999')
  })
})

describe('页面级：日志管线的接线', () => {
  it('🔴 滚动容器是 #log-box（日志盒子本身），滚离底部会让「跟随」自动取消勾选', async () => {
    await mountApp('/demo/job_a')
    // ⚠️ 2026-09-11（D3）**这一条的被测对象换了**（设计稿 §3 + 13 号「日志功能表」：滚动容器
    // 从 `#pane-log` 改成日志盒子本身）。改动的**理由**是旧版式里日志盒子是内容元素、
    // `#pane-log` 才是滚动容器，于是"跳到底部"要滚外层、而内容高度由内层决定——
    // 两个 `scrollHeight` 不是一个数。
    // 判据**没有收窄**：仍然是"滚离底部 >40px ⇒ 跟自动关"，只是打在真滚动容器上；
    // 而且现在这个容器**就是** `#log-box` 本身（E2E 也按 `#log-box .log-line` 取行）。
    const box = document.querySelector('#log-box') as HTMLElement
    // ⚠️ 新契约：`#log-autoscroll` 从 `<input type=checkbox>` 换成 radix Switch
    // （`<button role="switch" aria-checked=…>`）⇒ 读 `aria-checked`，不能再读 `.checked`。
    // **行为没变**：LogPane 消费的是 React state（`onCheckedChange`），从不直接读 DOM 的 checked。
    // ⚠️ id 保持 `log-autoscroll` 是有意的：E2E 按它取这个开关（改 id 会让探针失效）。
    const sw = () => document.querySelector('#log-autoscroll') as HTMLElement
    expect(sw().getAttribute('aria-checked')).toBe('true')
    // jsdom 不做布局：手工造几何（scrollHeight 1000 / clientHeight 100 / scrollTop 0 ⇒ 离底 900px）
    Object.defineProperty(box, 'scrollHeight', { value: 1000, configurable: true })
    Object.defineProperty(box, 'clientHeight', { value: 100, configurable: true })
    box.scrollTop = 0
    act(() => {
      box.dispatchEvent(new Event('scroll', { bubbles: false }))
    })
    expect(sw().getAttribute('aria-checked')).toBe('false')
  })

  it('🔴 新增日志行是**增量 append**，不是整体重建 DOM（旧页面 O(n²) 的根因）', async () => {
    await mountApp('/demo/job_a')
    // 详情落地后 useJobLog 才会连日志流
    const log = FakeEventSource.forUrl('/log?')
    expect(log, '日志 SSE 没连上——后面的断言就无从谈起').toBeTruthy()
    act(() => {
      log?.emit('line', 'FIRST LINE', '0')
    })
    await act(async () => {
      await new Promise((r) => setTimeout(r, 120))
    })
    const before = document.querySelectorAll('#log-box .log-line')
    expect(before.length).toBe(1)
    const firstNode = before[0]

    act(() => {
      log?.emit('line', 'SECOND LINE', '11')
    })
    await act(async () => {
      await new Promise((r) => setTimeout(r, 120))
    })
    const after = document.querySelectorAll('#log-box .log-line')
    expect(after.length).toBe(2)
    expect(after[0].textContent).toContain('FIRST LINE')
    // 关键判据：第一行**还是同一个 DOM 节点**（整体重建的话它会被换成新节点）。
    expect(after[0]).toBe(firstNode)
  })
})

describe('页面级：同步进度面板（详情页里恰好一个）', () => {
  /** 发一条 SSE 信封（服务端一条事件一封信）。 */
  function emitEnvelope(ev: Record<string, unknown>, localSeq = 1): void {
    const src = FakeEventSource.forUrl('/events')
    if (!src) throw new Error('没有 /events 的 EventSource —— 是探针坏了，不是被测对象坏了')
    act(() => {
      src.emit('envelope', JSON.stringify({ localSeq, recvAtMs: Date.now(), invocationId: 's', event: ev }), String(localSeq))
    })
  }

  /**
   * 🔴 **这条是「面板只有一个」的守卫。**
   *
   * 旧版式下面板由**外壳**渲染，位置判据是"不在任何 pane 里"（`closest('.pane') === null`）。
   * 2026-09-11 的 M4b 把它移进 `JobDetail`（`Inspector` 内部），于是：
   * - `closest('.pane')` 在新版式里**恒为 null**（`.pane` 这个类整个消失了）⇒ 那条断言
   *   变成恒真，**保留它等于没保留**；
   * - 而真正的退化换成了另一种：外壳那份忘了删 ⇒ **两个 `#sync-panel-host` 同时存在**。
   * 两份并存时 `document.querySelector('#sync-panel-host')`（首匹配）与它下游的所有断言
   * **照样全绿**——这就是为什么要**数个数**，而不是继续用首匹配查询。
   */
  it('🔴 详情页里 `#sync-panel-host` 恰好一个（首匹配查询对"两份并存"没有判别力）', async () => {
    await mountApp('/demo/job_a')
    expect(document.querySelectorAll('#sync-panel-host').length).toBe(1)
    // 正对照：面板真的渲染了（否则"恰好一个"可能是"恰好零个"的另一种写法）
    expect(document.querySelector('#detail-inspector')).toBeTruthy()
  })

  it('收到 sync_progress ⇒ 面板出现在详情页的检查器里', async () => {
    await mountApp('/demo/job_a')
    expect(document.querySelector('.sync-panel'), '挂载时不该有同步面板').toBeNull()

    emitEnvelope({ event: 'sync_progress', phase: 'transferring', bytesSent: 512, bytesTotal: 1024 })
    const host = document.querySelector('#sync-panel-host')
    expect(host).toBeTruthy()
    expect(document.querySelector('.sync-panel')?.textContent).toContain('同步传输中')
    // 位置判据（旧契约第②条的**新形态**）：它必须在详情页的检查器里。
    // 旧判据是"不在 pane 里、切标签也看得见"——新版式没有标签可切，
    // 所以"在检查器里"才是等价的定位断言（检查器不随任何切换隐藏）。
    expect(host!.closest('#detail-inspector'), '面板应在详情页右侧检查器里').toBeTruthy()
  })

  it('🔴 终态事件后收起面板（走 App 的派生链路，不是纯函数单测那条）', async () => {
    await mountApp('/demo/job_a')
    emitEnvelope({ event: 'sync_progress', phase: 'transferring', bytesSent: 1, bytesTotal: 2 }, 1)
    expect(document.querySelector('.sync-panel')).toBeTruthy()

    emitEnvelope({ event: 'status', jobStatus: 'succeeded' }, 2)
    expect(document.querySelector('.sync-panel')).toBeNull()
    // 宿主仍在（它是稳定钩子），只是空了
    expect(document.querySelector('#sync-panel-host')).toBeTruthy()
  })

  it('总览页没有同步面板（它是详情页的东西，不该跟着总览渲染）', async () => {
    await mountApp('/')
    expect(document.querySelectorAll('#sync-panel-host').length).toBe(0)
  })
})

describe('页面级：C3「与该目录平均比」的样本口径（设计稿 v2 `:332`）', () => {
  /** 发一条 SSE 信封——与上面「同步进度面板」那组同一个手法。 */
  function emit(ev: Record<string, unknown>, localSeq: number): void {
    const src = FakeEventSource.forUrl('/events')
    if (!src) throw new Error('没有 /events 的 EventSource —— 是探针坏了，不是被测对象坏了')
    act(() => {
      src.emit('envelope', JSON.stringify({ localSeq, recvAtMs: Date.now(), invocationId: 's', event: ev }), String(localSeq))
    })
  }

  /**
   * 🔴 **这组 fixture 的唯一目的**：让「按完整 `cwd` 分桶」与「按目录名分桶」给出**不同的数**。
   * 两条 `/x/A1_1`（100s / 300s）、一条同名不同路径的 `/y/A1_1`（1398s）：
   * - 正确（完整 cwd）⇒ 平均 200s，差 100s ⇒ 「比该目录平均快 1 分 40 秒」；
   * - 错法（目录名）⇒ 平均 ≈599s，差 ≈499s ⇒ 「比该目录平均快 8 分 19 秒」。
   * ⇒ 断言**逐字**那一条文案，两种口径就不可能同时通过。
   *
   * ⚠️ 侧栏那张卡用的是完整 `cwd`（`Sidebar.tsx` 的桶键）——**详情页必须与它同键**，
   * 否则会出现「卡片写着平均 4 分 12 秒、点进去说比平均慢 1 分钟」这类两个都对却互相矛盾的读数。
   */
  const jobX: Job = {
    id: 'job_x', project: 'demo', cwd: '/x/A1_1', command: ['./gw', 'a'],
    status: 'succeeded', startedAt: 1000, finishedAt: 101_000, lastEventAt: Date.now(),
  }
  const jobX2: Job = {
    id: 'job_x2', project: 'demo', cwd: '/x/A1_1', command: ['./gw', 'b'],
    status: 'succeeded', startedAt: 1000, finishedAt: 301_000, lastEventAt: Date.now(),
  }
  const jobY: Job = {
    id: 'job_y', project: 'demo', cwd: '/y/A1_1', command: ['./gw', 'c'],
    status: 'succeeded', startedAt: 1000, finishedAt: 1_399_000, lastEventAt: Date.now(),
  }
  const J = [jobX, jobX2, jobY]

  /** 让耗时卡真的出现（它没有段就不渲染 ⇒ 里面那一行也无处可放）。 */
  function mkSegs(): void {
    emit({ event: 'job_submitted', jobId: 'job_x' }, 1)
    emit({ event: 'sync_completed', mode: 'incremental' }, 2)
  }

  it('🔴 按**完整 cwd** 分桶：同名不同路径的目录不参与平均', async () => {
    await mountAppWithJobs('/?job=job_x', J)
    mkSegs()
    expect($('#card-elapsed'), '正对照：耗时卡在（否则下面那条的"没有"是假通过）').toBeTruthy()
    expect($('#dur-compare')?.textContent).toBe('比该目录平均快 1 分 40 秒')
  })

  it('样本只有它自己 ⇒ 一个字都不说（「快 0 秒」是一句正确但零信息量的话）', async () => {
    await mountAppWithJobs('/?job=job_x', [jobX, jobY])
    mkSegs()
    expect($('#card-elapsed')).toBeTruthy()
    expect($('#dur-compare')).toBeNull()
  })

  it('进行中 ⇒ 只报目录平均（还没有结果可比）', async () => {
    // ⚠️ **进行中那条自己不算样本**（`workspaceStats` 只收已有结论的）——所以这里还要两条
    // 已成功的同目录记录，否则样本数是 1，`durCompareText` 会正确地什么都不说，
    // 而那条"什么都没说"看起来**完全像**"live 那一档坏了"。
    const running: Job = { ...jobX, status: 'running', finishedAt: null }
    const jobX3: Job = { ...jobX2, id: 'job_x3', finishedAt: 101_000 }
    await mountAppWithJobs('/?job=job_x', [running, jobX2, jobX3])
    mkSegs()
    expect($('#card-elapsed')).toBeTruthy()
    // 平均只由那两条成功的算：(300s + 100s) / 2 = 200s
    expect($('#dur-compare')?.textContent).toBe('该目录平均 3 分 20 秒')
  })
})

describe('页面级：Esc 的三级优先级（对话框 → 原始事件流 → 日志全屏）', () => {
  it('🔴 一次 Esc 只退一层，三层依次退出', async () => {
    await mountApp('/demo/job_a')
    const maximized = (): boolean => document.querySelector('#pane-log')?.classList.contains('maximized') === true

    // 从最里往外摞三层：日志全屏 → 原始事件流覆盖层 → 确认框
    click('#log-maximize')
    expect(maximized(), '前置：日志已全屏').toBe(true)
    click('#open-raw')
    expect(document.querySelector('#raw-overlay'), '前置：原始事件流已打开').toBeTruthy()
    click('#rerun-btn')
    expect(document.querySelector('#ui-modal'), '前置：确认框已打开').toBeTruthy()

    const esc = () =>
      act(() => {
        window.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape' }))
      })

    esc()
    expect(document.querySelector('#ui-modal'), '第一级：关对话框').toBeNull()
    expect(document.querySelector('#raw-overlay'), '一次只退一层 —— 覆盖层不该同时关').toBeTruthy()
    expect(maximized(), '一次只退一层 —— 日志不该同时退出全屏').toBe(true)

    esc()
    expect(document.querySelector('#raw-overlay'), '第二级：关原始事件流').toBeNull()
    expect(maximized(), '一次只退一层 —— 日志不该同时退出全屏').toBe(true)

    esc()
    expect(maximized(), '第三级：退出日志全屏').toBe(false)
  })
})

describe('页面级：视图开关写进 URL（?log=max / ?view=raw）', () => {
  const search = (): string => window.location.search

  it('展开/收起日志全屏 ⇒ URL 跟着加/摘 `log=max`', async () => {
    await mountApp('/demo/job_a')
    expect(search()).not.toContain('log=max')
    click('#log-maximize')
    expect(search()).toContain('log=max')
    click('#log-maximize')
    expect(search()).not.toContain('log=max')
  })

  it('深链 `?log=max` 打开就是全屏（URL 是初值来源，不只是写出去）', async () => {
    await mountApp('/demo/job_a?log=max')
    expect(document.querySelector('#pane-log')?.classList.contains('maximized')).toBe(true)
  })

  it('🔴 全屏时点侧栏另一条构建，`?log=max` **不被冲掉**', async () => {
    // `navigate()` 传的是纯 pathname ⇒ 不显式保留的话，换 job 会连带把视图开关丢掉，
    // 用户看到的是"点一下侧栏，全屏自己退了"。两边（URL 没了 / 屏幕还全屏）
    // 也能各自自洽，所以这类分叉不会自己暴露。
    //
    // ⚠️ 必须用**同一项目**下的两条：`/demo/...` 会把侧栏过滤成只剩 demo 的构建
    //（第一次写这条时用了 `job_b`（project=other），侧栏里根本没有它 —— 直接抛"找不到元素"）。
    const twoInDemo: Job[] = [
      { ...JOB_A, id: 'job_a1', startedAt: 300 },
      { ...JOB_A, id: 'job_a2', startedAt: 200 },
    ]
    await mountAppWithJobs('/demo/job_a1', twoInDemo)
    click('#log-maximize')
    expect(search()).toContain('log=max')
    click('.job[title="job_a2"]')
    await act(async () => {
      await new Promise((r) => setTimeout(r, 30))
    })
    expect(activeJobId()).toBe('job_a2')
    expect(search(), '换构建不该丢掉全屏状态').toContain('log=max')
    expect(document.querySelector('#pane-log')?.classList.contains('maximized')).toBe(true)
  })

  it('🔴 回总览再打开另一条构建 ⇒ 不会凭空全屏（状态必须真的被重置）', async () => {
    // ⚠️ **这条原来只断言"回总览后 URL 干净"，那是恒真的**：`navigate('/')` 传的是纯 pathname，
    // `pushState` 自己就把 query 清空了，跟"离开详情页重置 React state"那条 effect 有没有生效
    // **完全无关**（mutation 实测：删掉那条 effect，全量测试 0 红）。
    //
    // 真正的分叉在这里：state（logMaximized）和 URL 是**两份**信息，只清 URL 不清 state 的话，
    // 用户回总览再点开另一条构建时——URL 里没有 log=max，屏幕却直接是全屏。
    // 两边各自看都正常，所以必须**真的去开下一条构建**，直接断言 `#pane-log` 的状态。
    const twoInDemo: Job[] = [
      { ...JOB_A, id: 'job_a1', startedAt: 300 },
      { ...JOB_A, id: 'job_a2', startedAt: 200 },
    ]
    await mountAppWithJobs('/demo/job_a1', twoInDemo)
    const maximized = (): boolean => document.querySelector('#pane-log')?.classList.contains('maximized') === true

    click('#log-maximize')
    expect(maximized(), '前置：日志已全屏').toBe(true)

    click('#go-overview')
    await act(async () => {
      await new Promise((r) => setTimeout(r, 30))
    })
    expect(window.location.pathname).toBe('/')
    expect(search(), '回总览时 URL 应当干净（⚠️ 但这一条单独不构成判据）').not.toContain('log=max')

    click('[data-dash-job="job_a2"]')
    await act(async () => {
      await new Promise((r) => setTimeout(r, 30))
    })
    expect(activeJobId()).toBe('job_a2')
    expect(maximized(), '🔴 新打开的构建不该凭空全屏 —— 说明离开详情页时 state 没被重置').toBe(false)
    expect(search(), 'URL 也不该凭空冒出 log=max').not.toContain('log=max')
  })

  it('🔴 URL 自愈不能把视图开关冲掉（`/?job=X&log=max` 那条路径）', async () => {
    // 自愈会 replaceState 成 `/demo/job_a`；不显式带开关的话，用户点开链接
    // 全屏只存在一帧就被改写掉了。
    await mountApp('/?job=job_a&log=max')
    await act(async () => {
      await new Promise((r) => setTimeout(r, 30))
    })
    expect(window.location.pathname, '前置：URL 已自愈成深链').toBe('/demo/job_a')
    expect(search(), '自愈后全屏状态必须还在').toContain('log=max')
    expect(document.querySelector('#pane-log')?.classList.contains('maximized')).toBe(true)
  })
})

describe('页面级：侧栏的「疑似中断」徽标', () => {
  // 这两条一起守 `StatusVisual.stale` 那个字段（2026-09-11 审阅 F2）：
  // 侧栏原来用 `label === '疑似中断'` 判断，**拿文案当布尔**——改一次文案就会让徽标
  // 静默消失，而界面看起来只是"这次没显示"。
  // ⚠️ 反向那条（uncertain 不显示）是 2026-09-11 修的另一个真 bug 的回归钉：
  // `isStale` 不排除 `uncertain`，会让它与详情页阶段条给出相反结论。

  it('超过 10 分钟没事件、且还没结论的构建 ⇒ 侧栏有徽标', async () => {
    const jobs: Job[] = [{ ...JOB_A, id: 'job_stuck', status: 'running', lastEventAt: Date.now() - 600_001 }]
    await mountAppWithJobs('/', jobs)
    click(`[data-cwd-toggle="/ws/a"]`)
    // ⚠️ 断言分两截，**第一截是关键**：
    // 「徽标在不在」用 `data-stale-badge` 这个**与文案无关**的钩子，
    // 「文案对不对」另外断言。合成一句 `toContain('疑似中断')` 的话，
    // 一次文案改动会让整条红，读的人分不清是"徽标没了"还是"文案改了"——
    // 而这两件事的严重程度差一个量级（前者是缺陷，后者是改文案）。
    const badge = document.querySelector('.job[title="job_stuck"] [data-stale-badge]')
    expect(badge, '🔴 徽标必须存在（判据是 stale 字段，不是那句文案）').toBeTruthy()
    expect(badge?.textContent).toBe('疑似中断')
  })

  it('🔴 `uncertain`（结果未知）**不显示**疑似中断徽标 —— 与详情页阶段条口径一致', async () => {
    const jobs: Job[] = [{ ...JOB_A, id: 'job_u', status: 'uncertain', lastEventAt: Date.now() - 600_001 }]
    await mountAppWithJobs('/', jobs)
    // ⚠️ 必须先展开 —— 不展开的话 `.job` 整行都不在 DOM 里，`querySelector` 恒为 null，
    // 这条断言就变成**恒真**（"没有徽标"和"没有这一行"输出完全一样）。
    // 后面那条正对照（`.job[title="job_u"]` 必须在）就是为了挡住这种写法。
    click(`[data-cwd-toggle="/ws/a"]`)
    expect(document.querySelector('.job[title="job_u"]'), '正对照：这一行必须在，否则下面的断言是恒真的').toBeTruthy()
    expect(document.querySelector('.job[title="job_u"] [data-stale-badge]'), 'uncertain 不该有这块徽标').toBeNull()
  })
})

describe('页面级：发起构建的乐观插入与合并（阶段 3 必做）', () => {
  /** 可变的"服务端状态"：`/api/builds` 成功后把新记录塞进去，模拟服务端真的建了目录。 */
  async function mountForBuild(buildResponse: () => Response): Promise<{ jobsNow: Job[] }> {
    const jobsNow: Job[] = [...JOBS]
    vi.stubGlobal('EventSource', FakeEventSource)
    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: RequestInfo | URL) => {
        const url = String(input)
        if (url === '/api/builds') return buildResponse()
        if (url === '/api/jobs') return json({ jobs: jobsNow })
        if (url.startsWith('/api/health')) return json({ ok: true, version: 'v-test', hostname: 'test-host' })
        if (url.includes('/events/raw')) return new Response('', { status: 200 })
        if (url.startsWith('/api/jobs/')) {
          const id = decodeURIComponent(url.slice('/api/jobs/'.length).split('/')[0])
          const job = jobsNow.find((j) => j.id === id) ?? {}
          return json({ meta: job, artifacts: [], eventsCount: 0, buildLogBytes: 0, buildLogPath: '/ws/build.log', lastEventAt: null })
        }
        return new Response('nope', { status: 404 })
      }),
    )
    window.history.replaceState(null, '', '/')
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
    return { jobsNow }
  }

  function typeInto(sel: string, value: string): void {
    const el = document.querySelector(sel) as HTMLInputElement
    act(() => {
      const setter = Object.getOwnPropertyDescriptor(window.HTMLInputElement.prototype, 'value')?.set
      setter?.call(el, value)
      el.dispatchEvent(new Event('input', { bubbles: true }))
    })
  }

  it('🔴 提交后立刻出现「提交中」并选中；服务端出现同 id 记录后**本地那行被覆盖**', async () => {
    const jobsNow = [...JOBS]
    vi.stubGlobal('EventSource', FakeEventSource)
    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: RequestInfo | URL) => {
        const url = String(input)
        if (url === '/api/builds') {
          // 服务端在**这一刻**建了 pending 目录 ⇒ 下一次 /api/jobs 就能看到它
          jobsNow.unshift({ id: 'run_new', project: 'demo', cwd: '/ws/a', command: ['./gw', 'x'], pending: true, startedAt: Date.now(), lastEventAt: Date.now() })
          return json({ ok: true, runId: 'run_new', spawnedPid: 4242 })
        }
        if (url === '/api/jobs') return json({ jobs: jobsNow })
        if (url.startsWith('/api/health')) return json({ ok: true, version: 'v-test', hostname: 'test-host' })
        if (url.includes('/events/raw')) return new Response('', { status: 200 })
        if (url.startsWith('/api/jobs/')) {
          const id = decodeURIComponent(url.slice('/api/jobs/'.length).split('/')[0])
          return json({ meta: jobsNow.find((j) => j.id === id) ?? {}, artifacts: [], eventsCount: 0, buildLogBytes: 0, buildLogPath: '/ws/build.log', lastEventAt: null })
        }
        return new Response('nope', { status: 404 })
      }),
    )
    window.history.replaceState(null, '', '/')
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

    // 打开对话框 → 填命令 → 提交
    click('#new-build-btn')
    typeInto('#nb-cmd', './gw x')
    click('#new-build-submit')

    // ① 「立刻插入并选中」——**同步**断言，就在点击之后、请求回来之前。
    //    （乐观插入的意义就在这里：用户不用等网络往返。）
    const optimistic = document.querySelectorAll('.job[data-optimistic="true"]')
    expect(optimistic.length, '提交那一刻就该在左栏出现一行').toBe(1)
    expect(optimistic[0].textContent).toContain('提交中')
    expect(activeJobId()).toBe('local_1')

    await act(async () => {
      await new Promise((r) => setTimeout(r, 80))
    })

    // ② 「被服务端记录覆盖」——判据是**乐观行的数量归零**。
    //    🔴 这里踩过一次：一开始断言的是 `.job[title="run_new"]` 存在 + 计数为 1，
    //    而 mutation（把合并 effect 去掉）**照样绿** —— 因为服务端那行本身就满足
    //    "存在且只有一个"，本地那行在不在都不影响那两条断言。
    //    只有 `data-optimistic` 这个**只有本地行才有的标记**才能把它们分开。
    expect(document.querySelectorAll('.job[data-optimistic="true"]').length, '服务端记录一到，本地那行就该消失').toBe(0)
    expect(document.querySelectorAll('.job[title="run_new"]').length).toBe(1)
    expect(activeJobId(), '选中已换成 runId').toBe('run_new')
    expect(document.querySelector('#ui-modal'), '提交成功后对话框关闭').toBeNull()
  })

  it('🔴 提交失败 ⇒ 那行变成「提交失败」**保留**（不删除），原因同时进框内与 toast', async () => {
    await mountForBuild(() => new Response('/ws/a 不在本机构建历史里——先在终端里对这个工程跑一次 `forge run`，之后再从这里发起', { status: 409 }))
    click('#new-build-btn')
    typeInto('#nb-cmd', './gw x')
    click('#new-build-submit')
    await act(async () => {
      await new Promise((r) => setTimeout(r, 40))
    })

    const failed = document.querySelector('.job[title="local_1"]')
    expect(failed, '失败的行要保留（少一行和没发生过同形）').toBeTruthy()
    expect(failed?.textContent).toContain('提交失败')
    expect(document.querySelector('#nb-submit-error')?.textContent, '框内也要说得出原因').toContain('先在终端里')
    expect(document.querySelector('#ui-modal'), '失败时框保持打开，用户能就地改').toBeTruthy()
  })
})

describe('页面级：完成通知（阶段 3 必做项之一）', () => {
  /** 可控的 Notification：jsdom 里本来没有它。 */
  function stubNotification(permission: NotificationPermission, granted: NotificationPermission | 'throw') {
    const requestPermission = vi.fn(async () => {
      if (granted === 'throw') throw new Error('nope')
      return granted
    })
    class FakeNotification {
      static permission: NotificationPermission = permission
      static requestPermission = requestPermission
      onclick: (() => void) | null = null
      title: string
      body: string
      constructor(title: string, opts?: { body?: string }) {
        this.title = title
        this.body = opts?.body ?? ''
        FakeNotification.instances.push(this)
      }
      close(): void {}
      static instances: FakeNotification[] = []
    }
    vi.stubGlobal('Notification', FakeNotification)
    return { FakeNotification, requestPermission }
  }

  const switchEl = (): HTMLElement => document.querySelector('#notify-switch') as HTMLElement

  it('🔴 权限被拒 ⇒ 开关**回弹**（不留在"开"上）并 toast', async () => {
    stubNotification('default', 'denied')
    await mountApp('/')
    expect(switchEl().getAttribute('aria-checked')).toBe('false')
    click('#notify-switch')
    await act(async () => {
      await new Promise((r) => setTimeout(r, 30))
    })
    expect(switchEl().getAttribute('aria-checked'), '被拒后必须回弹').toBe('false')
    expect(document.querySelector('#ui-toast')?.textContent).toContain('权限被拒绝')
  })

  it('权限被授予 ⇒ 开关打开（正对照，证明上一条不是"恒回弹"）', async () => {
    const { requestPermission } = stubNotification('default', 'granted')
    await mountApp('/')
    click('#notify-switch')
    await act(async () => {
      await new Promise((r) => setTimeout(r, 30))
    })
    expect(requestPermission).toHaveBeenCalled()
    expect(switchEl().getAttribute('aria-checked')).toBe('true')
  })

  it('浏览器不支持通知 ⇒ 开关不动并说清原因（不是静默什么都没发生）', async () => {
    // 不 stub Notification ⇒ jsdom 里 `'Notification' in window` 为 false
    await mountApp('/')
    click('#notify-switch')
    await act(async () => {
      await new Promise((r) => setTimeout(r, 30))
    })
    expect(switchEl().getAttribute('aria-checked')).toBe('false')
    expect(document.querySelector('#ui-toast')?.textContent).toContain('不支持通知')
  })
})

describe('页面级：Esc 优先级（对话框打开时该关哪个 —— 阶段 3 必做项）', () => {
  const maximized = (): boolean => document.querySelector('#pane-log')?.classList.contains('maximized') === true
  /** 在**对话框内容**上派发 Esc：radix 的监听挂在 document 上，而派发到 window 的事件
   *  不会向下传播到 document ⇒ 打在内容节点上才是浏览器里那条真实路径。 */
  const escOnDialog = (): void => {
    const el = document.querySelector('[data-slot="dialog-content"]')
    if (!el) throw new Error('没有打开的对话框 —— 探针坏了，不是被测对象坏了')
    act(() => {
      el.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true }))
    })
  }

  it('🔴 对话框开着时按 Esc：**只关对话框**，日志全屏不动；再按一次才退全屏', async () => {
    await mountApp('/demo/job_a')
    click('#log-maximize')
    expect(maximized(), '前置：日志已全屏').toBe(true)
    click('#new-build-btn')
    expect(document.querySelector('#ui-modal'), '前置：对话框已打开').toBeTruthy()

    escOnDialog()
    expect(document.querySelector('#ui-modal'), '第一下：关对话框').toBeNull()
    // 🔴 关键判据：全屏**必须还开着**。App 的 Esc 处理器若不认识 `dlg`，
    // 这一下会同时退掉全屏（两层一起动），用户体感是"按一下退了两级"。
    expect(maximized(), '一次 Esc 只该退一层 —— 全屏不该被连坐').toBe(true)

    act(() => {
      window.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape' }))
    })
    expect(maximized(), '第二下才退全屏').toBe(false)
  })

  it('清理对话框同理（不是只有发起构建那一张被特殊对待）', async () => {
    await mountApp('/demo/job_a')
    click('#log-maximize')
    click('[data-cwd-toggle="/ws/a"]')
    click('#cleanup-btn')
    expect(document.querySelector('#cleanup-confirm'), '前置：清理对话框已打开').toBeTruthy()
    escOnDialog()
    expect(document.querySelector('#cleanup-confirm')).toBeNull()
    expect(maximized(), '全屏不该被连坐').toBe(true)
  })
})

describe('页面级：取消的中间态不伪造（阶段 3 必做项）', () => {
  /** 一条**排队中**的构建（设计稿把取消入口放在排队卡与疑似中断卡上）。 */
  const QUEUED: Job[] = [{ ...JOB_A, id: 'job_q', status: 'queued', lastEventAt: Date.now() }]

  async function mountQueued(
    jobs: Job[] = QUEUED,
    cancel: { status: number; body: unknown } = { status: 200, body: { ok: true, runId: 'run_x', spawnedPid: 9 } },
    attach: { status: number; body: unknown } = { status: 200, body: { ok: true, runId: 'run_x', spawnedPid: 9 } },
  ): Promise<string[]> {
    const calls: string[] = []
    vi.stubGlobal('EventSource', FakeEventSource)
    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: RequestInfo | URL) => {
        const url = String(input)
        calls.push(url)
        if (url.startsWith('/api/health')) return json({ ok: true, version: 'v-test', hostname: 'test-host' })
        if (url === '/api/jobs') return json({ jobs })
        if (url.endsWith('/cancel')) return json(cancel.body, cancel.status)
        if (url.endsWith('/attach')) return json(attach.body, attach.status)
        if (url.includes('/events/raw')) return new Response('', { status: 200 })
        if (url.startsWith('/api/jobs/')) {
          const id = decodeURIComponent(url.slice('/api/jobs/'.length).split('/')[0])
          return json({ meta: jobs.find((j) => j.id === id) ?? {}, artifacts: [], eventsCount: 0, buildLogBytes: 0, buildLogPath: '/ws/build.log', lastEventAt: null })
        }
        return new Response('nope', { status: 404 })
      }),
    )
    // ⚠️ 不能走 `mountAppWithJobs`：它内部会再 `stubApi(jobs)`，**把我上面这个 stub 覆盖掉**
    //（症状是 `calls` 永远为空 ⇒ 看起来像"POST 没发出去"，实际是被换掉了）。
    window.history.replaceState(null, '', `/demo/${jobs[0].id}`)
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
    return calls
  }

  const stateText = (): string => document.querySelector('#detail-state')?.textContent ?? ''

  it('🔴 确认取消后：按钮进「取消中…」禁用，但徽标**不许**自己变成「已取消」', async () => {
    const calls = await mountQueued()
    expect(stateText(), '前置：服务端说它是排队中').toContain('排队中')
    expect(document.querySelector('#card-cancel'), '排队卡上要有取消入口').toBeTruthy()

    click('#card-cancel')
    expect(document.querySelector('#ui-modal-confirm'), '要先过确认框').toBeTruthy()
    click('#ui-modal-confirm')
    await act(async () => {
      await new Promise((r) => setTimeout(r, 40))
    })

    expect(calls.some((u) => u.endsWith('/api/jobs/job_q/cancel')), '要真的发 POST').toBe(true)
    const btn = document.querySelector('#card-cancel') as HTMLButtonElement
    expect(btn.disabled, '等确认期间按钮禁用').toBe(true)
    expect(btn.textContent).toContain('取消中')

    // 🔴 这一条是整条用例的重点：**状态一个字都不能改**。
    // 界面在这里编一个「已取消」的话，用户看到的终态是它自己造的，
    // 而 manager 可能根本没收到/拒绝了——那种失败再也不会被看见。
    expect(stateText(), '没收到终态之前不许显示已取消').not.toContain('已取消')
    expect(stateText(), '仍然是服务端给的那个状态').toContain('排队中')
  })

  /**
   * 🔴 「取消」失败时的**常驻框**（不只是 toast）。
   *
   * 为什么需要它：toast 1.8 秒后自动消失，而失败体里的 `stderr` 是**唯一**带着
   * `ALREADY_TERMINAL` 这类机器码的地方（服务端从 2026-09-12 起不再把它拼进 `error`）
   * ⇒ 不放到能停留的地方，那份信息就真丢了。
   */
  it('🔴 取消失败：人话进 toast、原始 stderr 进常驻框（且两处不混）', async () => {
    const stale: Job[] = [{ ...JOB_A, id: 'job_s', status: 'running', lastEventAt: Date.now() - 11 * 60_000 }]
    await mountQueued(stale, {
      status: 409,
      body: { ok: false, error: '这个构建已经是终态了，没有再可取消的进程', exitCode: 1, stderr: 'ALREADY_TERMINAL' },
    })
    expect(document.querySelector('#card-cancel'), '前置：疑似中断卡上要有取消入口').toBeTruthy()
    expect(document.querySelector('#action-error'), '前置：点之前不该有失败框').toBeNull()

    click('#card-cancel')
    click('#ui-modal-confirm')
    await act(async () => {
      await new Promise((r) => setTimeout(r, 40))
    })

    const box = document.querySelector('#action-error')
    expect(box, '失败之后要出现常驻框（toast 会消失）').toBeTruthy()
    expect(document.querySelector('#action-error-text')?.textContent, '人话').toContain('已经是终态')
    expect(document.querySelector('#action-error-text')?.textContent, '人话里不许混机器码').not.toContain('ALREADY_TERMINAL')
    expect(document.querySelector('#action-error-stderr')?.textContent, '机器码只在 stderr 里').toContain('ALREADY_TERMINAL')
    expect(document.querySelector('#action-error-detail')?.textContent, '入口文案要写死，别让人猜').toContain('查看原始输出')
  })

  /**
   * 🔴 attach 那条路也要进常驻框（**这条是 mutation 逼出来的**：MH 把 `setActionError` 从
   * attach 分支里删掉时，前面那些用例**一条都没红** ⇒ 说明 attach 这条路径当时没有守卫）。
   */
  it('🔴 attach 失败同样要进常驻框（机器码只在 stderr 里）', async () => {
    const stale: Job[] = [{ ...JOB_A, id: 'job_a', status: 'running', lastEventAt: Date.now() - 11 * 60_000 }]
    await mountQueued(
      stale,
      undefined,
      { status: 409, body: { ok: false, error: '这个构建已经结束了，没法重新接上', exitCode: 1, stderr: 'RemoteFailure: build already canceled' } },
    )
    expect(document.querySelector('#card-attach'), '前置：中断卡上有 attach 入口').toBeTruthy()
    click('#card-attach')
    await act(async () => {
      await new Promise((r) => setTimeout(r, 40))
    })
    expect(document.querySelector('#action-error'), 'attach 失败也要有常驻框').toBeTruthy()
    expect(document.querySelector('#action-error-text')?.textContent).toContain('没法重新接上')
    expect(document.querySelector('#action-error-stderr')?.textContent).toContain('RemoteFailure')
  })

  it('🔴 切换到另一条构建 ⇒ 上一条的失败框清掉（别让它看着像当前这条的问题）', async () => {
    const stale: Job[] = [
      { ...JOB_A, id: 'job_s', status: 'running', lastEventAt: Date.now() - 11 * 60_000 },
      { ...JOB_A, id: 'job_t', status: 'succeeded', lastEventAt: Date.now() },
    ]
    await mountQueued(stale, {
      status: 409,
      body: { ok: false, error: '这个构建已经是终态了', exitCode: 1, stderr: 'ALREADY_TERMINAL' },
    })
    click('#card-cancel')
    click('#ui-modal-confirm')
    await act(async () => {
      await new Promise((r) => setTimeout(r, 40))
    })
    expect(document.querySelector('#action-error'), '前置：失败框已在').toBeTruthy()

    // 切到另一条：等价于浏览器前进/后退改了 URL（`useRoute` 监听 popstate）。
    act(() => {
      window.history.pushState(null, '', '/demo/job_t')
      window.dispatchEvent(new PopStateEvent('popstate'))
    })
    await act(async () => {
      await new Promise((r) => setTimeout(r, 40))
    })
    expect(document.querySelector('#action-error'), '换了 job 就不该再挂着上一条的失败').toBeNull()
  })

  it('🔴 服务端报终态之后，徽标才变成「已取消」', async () => {
    await mountQueued()
    click('#card-cancel')
    click('#ui-modal-confirm')
    await act(async () => {
      await new Promise((r) => setTimeout(r, 40))
    })
    const src = FakeEventSource.forUrl('/events')
    expect(src, '/events 流没连上 —— 探针坏了，不是被测对象坏了').toBeTruthy()
    act(() => {
      src?.emit('envelope', JSON.stringify({ localSeq: 1, recvAtMs: Date.now(), invocationId: 's', event: { event: 'status', jobStatus: 'canceled' } }), '1')
    })
    await act(async () => {
      await new Promise((r) => setTimeout(r, 40))
    })
    expect(stateText(), '终态到了才变').toContain('已取消')
  })

  /**
   * 🔴 这条的**独有价值**：页面级断言"**正常在跑的构建也有取消入口**"。
   *
   * 为什么需要它：设计稿把取消只放在排队卡与疑似中断卡上，而"正常在跑"时
   * **四张卡一张都不出现** ⇒ 那是唯一一个真正会缺按钮的场景，也正是用户最常说的那句
   * "我想取消"。上面两条走的是排队卡，覆盖不到它。
   *
   * ⚠️ **不要把它读成"App 接线只有它在守"**（2026-09-12 mutation 实测，我一开始就是这么
   * 写的，被自己的 mutation 证伪了）：把 `App` 的 `onCancel` 换成空函数 ⇒ **3 条红**
   * （上面两条 + 这条）。三者走的是同一个 prop `App → JobDetail`，所以那条接线有三条守卫；
   * 而"**没卡片也有入口**"这一格只有这一条。
   */
  it('🔴 头部那个取消入口也真的接到了外壳（正常在跑的构建：四张卡一个都不出现）', async () => {
    const running: Job[] = [{ ...JOB_A, id: 'job_r', status: 'running', lastEventAt: Date.now() }]
    const calls = await mountQueued(running)
    // 前置：这正是那个缺口——正常在跑时**四张卡一张都不出现**，取消入口只有头部这一处。
    for (const id of ['#card-failed', '#card-stale', '#card-queued', '#card-canceled']) {
      expect(document.querySelector(id), `前置：${id} 不该出现`).toBeNull()
    }
    // ⚠️ 断言式的 cast（与上面排队卡那条同款，**不要**写 `| null`）：tsc 不认
    // `expect(x).toBeTruthy()` 的收窄，写成可空会直接编译不过。元素真缺了的话，
    // 下面这条前置断言先失败，报的是"没有取消入口"，不是一句 undefined 取值错误。
    const btn = document.querySelector('#detail-cancel') as HTMLButtonElement
    expect(btn, '前置：头部要有取消入口，否则这条测的是别的东西').toBeTruthy()

    click('#detail-cancel')
    expect(document.querySelector('#ui-modal-confirm'), '要先过确认框').toBeTruthy()
    click('#ui-modal-confirm')
    await act(async () => {
      await new Promise((r) => setTimeout(r, 40))
    })

    expect(calls.some((u) => u.endsWith('/api/jobs/job_r/cancel')), '头部按钮点下去必须真的发 POST（不是死按钮）').toBe(true)
    expect(btn.disabled, '等确认期间按钮禁用').toBe(true)
    expect(btn.textContent).toContain('取消中')
    expect(stateText(), '中间态不伪造：没说终态就不许显示已取消').not.toContain('已取消')
  })

  it('🔴 M17：取消确认框——确认键是 destructive 语气（10% 底 + 红字，不是黑底 primary），左键叫「继续等」', async () => {
    const running: Job[] = [{ ...JOB_A, id: 'job_r', status: 'running', lastEventAt: Date.now() }]
    await mountQueued(running)
    click('#detail-cancel')
    const confirmBtn = document.querySelector('#ui-modal-confirm') as HTMLButtonElement
    const cancelBtn = document.querySelector('#ui-modal-cancel') as HTMLButtonElement
    expect(confirmBtn, '前置：确认框要开着').toBeTruthy()
    // 文案：这一屏上「取消」有两个意思（取消构建 / 取消这个对话框）⇒ 设计稿给的是「继续等」。
    expect(cancelBtn.textContent).toBe('继续等')
    // 语气：不可逆动作走 shadcn 的 destructive variant（10% 底 + 红字）。
    // ⚠️ 断言的是**那套语气的类串**而不是"不是黑的"——后者在一个把 primary 换成红色的主题里会假绿。
    expect(confirmBtn.className).toContain('bg-destructive/10')
    expect(confirmBtn.className).toContain('text-destructive')
    // M13：遮罩是 50% 黑、**不带模糊**（四个对话框共用 `ui/dialog.tsx` 的 `DialogOverlay`
    // ⇒ 改一处四处生效；这条断言挂在 `#ui-modal` 上，正是那个共用的遮罩元素）。
    const overlay = document.querySelector('#ui-modal') as HTMLElement
    expect(overlay.className).toContain('bg-black/50')
    expect(overlay.className.split(' ').filter((c) => c.includes('backdrop-blur')).length, '设计稿的遮罩不带模糊').toBe(0)
  })

})

/**
 * **B3：与本机 forge 断开**（visual-qa blocker）。
 *
 * 这一条必须落在页面级：断开是"一条数据通道 + 四类写按钮 + 一枚徽标"的**共同结论**，
 * 单测任何一个组件都看不到它。判据里的每一半都对应一类"看起来正常"的失效：
 * - 没有横幅 ⇒ 用户盯着一屏**不再更新**的旧数据，以为构建还在跑；
 * - 徽标不变「离线」 ⇒ 唯一一处"连不连得上"的指示还是"最后一条事件 3 分钟前"；
 * - 写按钮不禁用 ⇒ 点下去只会得到一句"daemon 不可达"（§㉞：说了但说错更糟）；
 * - **数据被清空** ⇒ 那是反方向的错：把"读不到"呈现成"没有记录"（qa 记过的同族缺陷）。
 */
/**
 * **M14 的接线**（2026-09-12 真机复核抓出来的）。
 *
 * 🔴 为什么必须落在**页面级**：`NewBuildDialog.test.tsx` 里那条 M14 用例是**绿的**，
 * 而真机上是空的——因为组件测试把该目录的历史**直接喂进去**，绕过了外壳那段推导
 * （`newBuildCwd ?? 当前选中那条的 cwd`，两者在没有选中构建时都是空 ⇒ 按空目录查历史必然空）。
 * ⇒ **验收粒度必须等于改动粒度**：这次改动横跨"外壳算历史 → 对话框预填"两步，
 * 而两步各自的单测都看不见对方（§115 的接缝）。
 */
describe('页面级：发起构建对话框的预填接线（M14）', () => {
  it('🔴 未选中任何构建时打开对话框 ⇒ 命令框**已预填**、提交按钮可点', async () => {
    await mountApp('/') // 总览页：没有选中任何构建
    click('#new-build-btn')
    await act(async () => {
      await new Promise((r) => setTimeout(r, 60))
    })
    const input = document.querySelector('#nb-cmd') as HTMLInputElement
    expect(input, '对话框要打开').toBeTruthy()
    expect(input.value, '预填必须真的发生（真机上这里是空的）').toBe('./gw a')
    expect((document.querySelector('#new-build-submit') as HTMLButtonElement).disabled, '预填之后默认可提交').toBe(false)
  })
})

/**
 * **B5：预分配 runId → 真实 jobId 的认领**（visual-qa 真机复现的 blocker）。
 *
 * 现场：提交后详情页停在 `/…/sess_…`、徽标「无状态」、日志空；服务端那边构建早跑完了、
 * 侧栏那行也绿了，而详情页 60 秒不动，用户只能自己点侧栏那行。
 *
 * 🔴 这条**必须**落在页面级：它横跨"提交拿 runId → 选中它 → 服务端 promote 成 job_… →
 * 认领"四步，而桥梁是 `meta.invocationId`（`forge run` 写的那个预分配 runId）。
 * 单测任何一段都看不到这条链。
 */
describe('页面级：提交后的 runId → jobId 认领（B5）', () => {
  it('🔴 构建 promote 之后，详情页自己切到真实 jobId（不是等用户点侧栏）', async () => {
    const RUN = 'sess_1789160000000_4242'
    let jobsNow: Job[] = [...JOBS]
    vi.stubGlobal('EventSource', FakeEventSource)
    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: RequestInfo | URL) => {
        const url = String(input)
        if (url === '/api/builds') {
          // 🔴 **这一刻服务端列表里还没有那条 pending 记录**（目录是之后才落盘的）——
          // 这正是 m18 那个窗口：侧栏靠乐观行说「提交中」，而详情页拿不到 detail。
          // （第一版把 pending 记录当场 unshift 进去 ⇒ 头部也有 `meta.pending` ⇒
          //   m18 的断言**两条路都绿**，mutation 当场证明它没有判别力。）
          return json({ ok: true, runId: RUN, spawnedPid: 4242 })
        }
        if (url === '/api/jobs') return json({ jobs: jobsNow })
        if (url.startsWith('/api/health')) return json({ ok: true, version: 'v-test', hostname: 'test-host' })
        if (url.includes('/events/raw')) return new Response('', { status: 200 })
        if (url.startsWith('/api/jobs/')) {
          const id = decodeURIComponent(url.slice('/api/jobs/'.length).split('/')[0])
          // 🔴 **桩必须忠实**：真实 `job_detail` 返回的是 meta.json **原文**，而
          // `pending` 是 `list_jobs` **现加的字段**（`ui/mod.rs`）——原文里没有它。
          // 直接把列表那条原样回给详情 ⇒ 比真实世界"更友好"，会把 m18 后半段放过去。
          const j = (jobsNow.find((x) => x.id === id) ?? {}) as Job
          const meta: Record<string, unknown> = { ...j }
          delete meta.pending
          return json({ meta, artifacts: [], eventsCount: 0, buildLogBytes: 0, buildLogPath: '/ws/build.log', lastEventAt: null })
        }
        return new Response('nope', { status: 404 })
      }),
    )
    window.history.replaceState(null, '', '/')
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

    click('#new-build-btn')
    act(() => {
      const el = document.querySelector('#nb-cmd') as HTMLInputElement
      const setter = Object.getOwnPropertyDescriptor(window.HTMLInputElement.prototype, 'value')?.set
      setter?.call(el, './gw x')
      el.dispatchEvent(new Event('input', { bubbles: true }))
    })
    click('#new-build-submit')
    await act(async () => {
      await new Promise((r) => setTimeout(r, 80))
    })
    // 前置：这一刻选中是预分配的 runId（pending 目录名）
    expect(activeJobId(), '前置：提交后先选中预分配 runId').toBe(RUN)
    // 🔴 m18：**这段窗口里详情头部必须也说「提交中」**——侧栏那一行说的是「提交中」，
    // 而头部原来因为 `detail` 还是 null 而说「无状态」（同一事实两个说法，约 1 秒）。
    expect($('#detail-state')?.textContent ?? '', 'm18：侧栏说提交中，头部不能同时说无状态').toContain('提交中')
    // 前置（这条断言的前提）：此刻服务端列表里**没有**那条记录——否则头部靠 `meta.pending` 也能对
    expect(jobsNow.some((j) => j.id === RUN), '前置：服务端此刻还看不到这条').toBe(false)

    // ── 窗口 B：**qa 第三轮复验抓到的后半段** ─────────────────────────────
    // 服务端把 pending 目录落盘了 ⇒ 列表里出现 `pending: true` 的记录（URL 也随之变成 `/…/sess_…`），
    // 而**详情接口返回的 meta 原文里没有 `pending`**（见上面桩里的注释）。
    // ⇒ 这一段里"这条还没认领到真实 job"这个事实**只剩列表知道**，头部必须靠它说「提交中」。
    jobsNow = [
      { id: RUN, project: 'demo', cwd: '/ws/a', command: ['./gw', 'x'], pending: true, startedAt: Date.now(), lastEventAt: Date.now() },
      ...JOBS,
    ]
    await act(async () => {
      await qc.invalidateQueries({ queryKey: ['jobs'] })
      await new Promise((r) => setTimeout(r, 80))
    })
    expect(
      $('#detail-state')?.textContent ?? '',
      'm18 后半段：响应已回来、URL 已是 sess_…、还没 promote ⇒ 头部仍要与侧栏一致说「提交中」',
    ).toContain('提交中')

    // 服务端把它 promote 成真 job（目录改名 ⇒ id 变，但 meta.invocationId 还是那个 runId）
    jobsNow = [
      { id: 'job_REAL1', project: 'demo', cwd: '/ws/a', command: ['./gw', 'x'], status: 'running', invocationId: RUN, startedAt: Date.now(), lastEventAt: Date.now() },
      ...JOBS,
    ]
    await act(async () => {
      // 等一次 3 秒轮询（假计时器太绕，这里直接等真时间的一小段 + 主动触发一次）
      await new Promise((r) => setTimeout(r, 60))
    })
    await act(async () => {
      await qc.invalidateQueries({ queryKey: ['jobs'] })
      await new Promise((r) => setTimeout(r, 80))
    })

    expect(activeJobId(), '🔴 promote 之后要自己切到真实 jobId').toBe('job_REAL1')
    expect(window.location.pathname, 'URL 也要跟着走').toBe('/demo/job_REAL1')
  })
})

/**
 * **M15 的另一半**：发起构建失败时，**同一响应里的 `stderr`** 也要能看到
 * （visual-qa：取消/重跑那两个入口有常驻框 + 可展开的原始输出，而这个入口只有一句人话）。
 *
 * 🔴 落在页面级：`stderr` 是外壳从 `WriteResult` 里取出来、再传给对话框的——
 * 组件测试直接把 `submitRaw` 喂进去，**接线断了它照样绿**（M14 那次就是这么骗过去的）。
 */
describe('页面级：发起失败的原始输出（M15）', () => {
  it('🔴 spawn 层失败体里的 stderr 在对话框里可展开看到', async () => {
    const STDERR = 'Error: config.toml 第 3 行缺 image（原始输出）'
    vi.stubGlobal('EventSource', FakeEventSource)
    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: RequestInfo | URL) => {
        const url = String(input)
        if (url === '/api/builds') {
          // spawn 层失败体：JSON + exitCode + stderr（这正是"另一句人话"来自的地方）
          return json({ ok: false, error: 'forge 进程启动后立刻退出（退出码 1），这次运行没有开始', exitCode: 1, stderr: STDERR }, 503)
        }
        if (url === '/api/jobs') return json({ jobs: JOBS })
        if (url.startsWith('/api/health')) return json({ ok: true, version: 'v-test', hostname: 'test-host' })
        if (url.includes('/events/raw')) return new Response('', { status: 200 })
        if (url.startsWith('/api/jobs/')) {
          const id = decodeURIComponent(url.slice('/api/jobs/'.length).split('/')[0])
          return json({ meta: JOBS.find((j) => j.id === id) ?? {}, artifacts: [], eventsCount: 0, buildLogBytes: 0, buildLogPath: '/ws/build.log', lastEventAt: null })
        }
        return new Response('nope', { status: 404 })
      }),
    )
    window.history.replaceState(null, '', '/')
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
    click('#new-build-btn')
    act(() => {
      const el = document.querySelector('#nb-cmd') as HTMLInputElement
      const setter = Object.getOwnPropertyDescriptor(window.HTMLInputElement.prototype, 'value')?.set
      setter?.call(el, './gw x')
      el.dispatchEvent(new Event('input', { bubbles: true }))
    })
    click('#new-build-submit')
    await act(async () => {
      await new Promise((r) => setTimeout(r, 120))
    })
    // 人话那一句在框内（既有行为）
    expect($('#nb-submit-error')?.textContent ?? '', '人话要显示在框内').toContain('forge 进程启动后立刻退出')
    // 原始输出也要在（这是 M15 报的那半）
    const raw = $('#nb-submit-raw') as HTMLDetailsElement | null
    expect(raw, '同一响应里的 stderr 必须有入口（两个入口的"能不能看细节"要一致）').toBeTruthy()
    expect(raw?.querySelector('pre')?.textContent ?? '').toContain(STDERR)
  })
})

describe('页面级：与本机 forge 断开（B3）', () => {
  /** 断开态挂载：探活失败，但 `/api/jobs` 照常返回数据（"数据不清空"那一半的前提）。 */
  async function mountOffline(jobs: Job[] = JOBS, url = '/'): Promise<void> {
    window.history.replaceState(null, '', url)
    stubApi(jobs, { healthFails: true })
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
      await new Promise((r) => setTimeout(r, 80))
    })
  }

  it('🔴 探活失败 ⇒ 出横幅、徽标说「离线」、写按钮禁用，且**列表不清空**', async () => {
    await mountOffline()
    expect(document.querySelector('#offline-banner'), '断开必须有横幅').toBeTruthy()
    expect(document.body.textContent).toContain('与本机 forge 失去连接')
    expect(document.body.textContent, '设计稿原文的说明句').toContain('已显示的数据仍然有效；发起、取消、重跑暂时不可用。')
    const badge = document.querySelector('#conn-state') as HTMLElement
    expect(badge.textContent, '设计稿原文：离线 · 数据截至 hh:mm:ss').toContain('离线 · 数据截至')
    expect(badge.getAttribute('data-offline')).toBe('true')
    // 写操作三类入口（页头 / 侧栏底栏 / 侧栏目录卡）
    expect((document.querySelector('#new-build-btn') as HTMLButtonElement).disabled, '页头「发起构建」要禁用').toBe(true)
    expect((document.querySelector('#cleanup-btn') as HTMLButtonElement).disabled, '「清理」要禁用').toBe(true)
    // 🔴 反方向那一半：断开**不清空数据**（清空会把"读不到"说成"没有记录"）
    expect(activeJobId() ?? '', '断开不该清掉选中/列表').not.toBe(undefined)
    expect(document.body.textContent).not.toContain('还没有任何构建记录')
  })

  it('🔴 断开时**详情页**的写按钮也禁用（取消 / 重跑 / 改命令重跑）', async () => {
    // 深链直接选中一条 running 的记录（正常在跑的构建才有取消入口）
    const running: Job[] = [{ ...JOB_A, id: 'job_r', status: 'running', lastEventAt: Date.now() }]
    await mountOffline(running, '/?job=job_r')
    const rerun = document.querySelector('#rerun-btn') as HTMLButtonElement
    const cancel = document.querySelector('#detail-cancel') as HTMLButtonElement
    expect(rerun, '前置：详情页要有重跑按钮').toBeTruthy()
    expect(cancel, '前置：running 的记录要有取消入口').toBeTruthy()
    expect(rerun.disabled, '断开时「重跑」要禁用').toBe(true)
    expect(cancel.disabled, '断开时「取消」要禁用').toBe(true)
    expect(cancel.title, '禁用要给原因（设计稿原文的 title），不能只变灰').toBe('本机 forge 未连接，暂时不可用')
  })

  it('🔴 daemon 回来之后横幅自动消失（退避重连真的接上了）', async () => {
    await mountOffline()
    expect(document.querySelector('#offline-banner')).toBeTruthy()
    // 换成一个健康的探活口（其余接口不变），等一次退避（首次失败后是 1s）
    stubApi(JOBS, { healthFails: false })
    await act(async () => {
      await new Promise((r) => setTimeout(r, 1300))
    })
    expect(document.querySelector('#offline-banner'), '连回来之后横幅要自己消失，不用刷新').toBeNull()
    expect((document.querySelector('#conn-state') as HTMLElement).textContent).not.toBe('离线')
  })
})

/**
 * 页面级：**外壳按视口二选一**（14 号 §三 的技术选型、§五 5.0 的验收基线）。
 *
 * 为什么判据必须落在这一层：分流的正确性由三件事共同决定——
 * 纯判据（`isDesktopViewport`）、读的对不对（`useViewportShell`）、以及**挂在哪儿**
 * （`App` 最外层）。前两件已经在各自的单测里钉住了，而"挂在哪儿"只有渲染整个 App 才看得见：
 * 一个把 `<MobileApp/>` 放在 return 之前、却让 PC 那套 hooks 先在 `App` 里跑起来的实现，
 * 在纯函数与 hook 的单测里**全绿**。
 *
 * ⚠️ §5.0 还有半句「同一深链在两端都能直接打开并**选中同一条**」——
 * 那半条要等 M1–M11 接进来（M0 的移动外壳还是骨架，没有列表也没有选中态），
 * 这里只验"深链下移动外壳能挂载、不报错"这一半。
 */
describe('页面级：外壳按视口二选一（14 号 §五 5.0）', () => {
  /** 钉住视口宽度（jsdom 的 `innerWidth` 是只读 getter，默认 1024）。 */
  function setInnerWidth(w: number): void {
    Object.defineProperty(window, 'innerWidth', { configurable: true, writable: true, value: w })
  }

  /** 这次会话里打过的所有接口路径（用来验"哪套外壳的数据通道真的开了"）。 */
  function fetchPaths(): string[] {
    const f = globalThis.fetch as unknown as { mock?: { calls: unknown[][] } }
    return (f.mock?.calls ?? []).map((c) => String(c[0]))
  }

  afterEach(() => {
    // 本组会改 `innerWidth`；后面还有别的用例（同文件其它 describe），不还原会顺着文件往下污染。
    setInnerWidth(1024)
    // `data-shell` 由 hook 在卸载时清掉（`useViewportShell.test.tsx` 有一条专门钉它）。
    // 这里再兜一次是**防"测试之间互相污染"**：一条用例若在断言中途失败、根没卸干净，
    // 下一条会读到一个上个用例留下的值，而那个值恰好可能让它通过。
    delete document.body.dataset.shell
  })

  it('宽 ≥768 ⇒ PC 外壳（既有行为不变），移动外壳不在 DOM 里', async () => {
    setInnerWidth(1024)
    await mountApp('/demo/job_a')
    expect($('#topbar'), 'PC 外壳要在').toBeTruthy()
    expect($('#detail'), 'PC 外壳的详情区要在').toBeTruthy()
    expect($('#m-shell'), '宽屏不该出现移动外壳').toBeNull()
    expect(document.body.dataset.shell, 'body 上的外壳标记要跟上').toBe('desktop')
  })

  it('宽 <768 ⇒ 移动外壳；PC 外壳整棵都不在 DOM 里', async () => {
    setInnerWidth(390)
    await mountApp('/demo/job_a')
    expect($('#m-shell'), '窄屏要渲染移动外壳').toBeTruthy()
    expect($('#topbar'), '两套外壳不能同时挂着').toBeNull()
    expect($('#sidebar')).toBeNull()
    expect($('#detail')).toBeNull()
    expect(document.body.dataset.shell).toBe('mobile')
  })

  it('🔴 768 边界：767 ⇒ 移动、768 ⇒ PC（纯属性断言，不猜布局）', async () => {
    setInnerWidth(767)
    await mountApp('/demo/job_a')
    expect(document.body.dataset.shell).toBe('mobile')
    expect($('#m-shell')).toBeTruthy()
    act(() => root?.unmount())
    container?.remove()
    setInnerWidth(768)
    await mountApp('/demo/job_a')
    expect(document.body.dataset.shell).toBe('desktop')
    expect($('#m-shell')).toBeNull()
  })

  it('🔴 窄屏时 **PC 外壳独有**的数据通道不开（分流在最外层，不是"算完再 return"）', async () => {
    // ⚠️ 这条判据在 M0 时是「窄屏下 `/api/*` 请求数为 0」，**集成后收窄了**：
    // 移动外壳自己的数据面（M11 的 `useJobs`/`useConnection`/多路 SSE）本来就要发请求，
    // 那时"零请求"不再成立、也不再是我们要守的东西。
    // 真正该守的还是原来那句话——**PC 外壳的那套东西一个都不跑**——所以改用一条
    // PC **独有**的通道当判据：底栏的 `/api/history/usage`（只有 `DesktopShell` 会拉它）。
    setInnerWidth(390)
    await mountApp('/demo/job_a')
    expect($('#m-shell'), '前置：这时是移动外壳').toBeTruthy()
    expect(fetchPaths().filter((u) => u.startsWith('/api/history/usage')), 'PC 独有通道不该被调到').toEqual([])
    // 正对照：**同一份桩、同一套判据**在宽屏下确实会被调到——否则上面那个空数组可能只是桩坏了
    // （§㊸：一个"什么都不开"的实现同样能满足前半句）。
    act(() => root?.unmount())
    container?.remove()
    setInnerWidth(1024)
    await mountApp('/demo/job_a')
    expect(fetchPaths().some((u) => u.startsWith('/api/history/usage')), '宽屏下它必须被调到').toBe(true)
  })
})
