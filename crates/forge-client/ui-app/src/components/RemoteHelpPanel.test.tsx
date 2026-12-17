import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { setLocale, translateRequired } from '@/i18n'
import { RemoteHelpPanel } from './RemoteHelpPanel'

/**
 * 「远程求助」卡（`docs/design/36` §9.4）。
 *
 * 【这份测试要钉住什么】——都是"做错了但什么都不响"的那几类：
 * ① **发起前那两句风险提示必须都在**，且**来自服务端**（`GET current` 里那两行）
 *    ——前端自己写一份的后果是其中一份漏掉某句关键约束，而漏掉的那份不会报错；
 * ② **状态行三种处境分开**：等待使用 / 已连接（带服务端给的 IP）/ 已结束（带服务端给的那句话）；
 * ③ **`peerIp` 是 `null` 时不显示那一格**（兜底成"未知"会让"manager 没告诉我们"
 *    看起来像"来自某台机器"）；
 * ④ **命令列表以快照为准**：收到 `commandFinished` 要**回读一次 `GET current`**
 *    （命令的终态只有快照里有；只按事件在本地拼列表 = 把服务端的记账在前端重写一遍）；
 * ⑤ **发起/结束的失败按服务端那句话说话**（不是"发起失败"这种没有下一步的结论）。
 *
 * ⚠️ 断言一律打在**稳定 id / `data-*`** 上，不去数 class 串（与 `DiagDrawer.test.tsx` 同一条约定）。
 */

;(globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT: boolean }).IS_REACT_ACT_ENVIRONMENT = true

let container: HTMLDivElement | null = null
let root: Root | null = null

afterEach(() => {
  act(() => root?.unmount())
  container?.remove()
  root = null
  container = null
  vi.unstubAllGlobals()
  setLocale('zh-CN')
})

beforeEach(() => {
  setLocale('zh-CN')
})

/* ── 假 EventSource（jsdom 没有它） ─────────────────────────────────────── */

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
  emit(data: unknown, lastEventId: string): void {
    for (const fn of this.listeners.get('message') ?? []) {
      fn({ data: JSON.stringify(data), lastEventId } as MessageEvent<string>)
    }
  }
  close(): void {
    this.closed = true
  }
  static reset(): void {
    FakeEventSource.all = []
  }
}

/* ── 响应体 ────────────────────────────────────────────────────────────── */

const JOBS = [
  { id: 'job_a', project: 'demo', cwd: '/ws/a', status: 'succeeded', startedAt: 300 },
  { id: 'job_b', project: 'other', cwd: '/ws/b', status: 'failed', startedAt: 200 },
]

function snapshot(over: Record<string, unknown> = {}) {
  return {
    sid: '7KQ2MZ',
    code: '7KQ2MZ-H4X9P-2MCQA-8RTVW-Y3NEK-6DJQB',
    phase: 'waiting',
    projectDir: '/ws/a',
    ttlSeconds: 3600,
    codeExpiresAtMs: Date.now() + 600_000,
    sessionExpiresAtMs: null,
    boundAtMs: null,
    peerIp: null,
    endReason: null,
    auditPath: '/h/.forge/debug-sessions/7KQ2MZ.jsonl',
    commands: [],
    seq: 1,
    ...over,
  }
}

function viewBody(sessionOver: Record<string, unknown> = {}, over: Record<string, unknown> = {}) {
  return {
    ok: true,
    session: snapshot(sessionOver),
    helpText: '【forge 远程求助】dev-workstation-01 请求协助排查 forge 问题\n1. 先运行：forge debug info 7KQ2MZ…\n',
    riskLines: [RISK_A, RISK_B],
    ttlText: '1 小时',
    endReasonText: null,
    ...over,
  }
}

const command = (over: Record<string, unknown> = {}) => ({
  seq: 5,
  connId: '00112233445566778899aabbccddeeff',
  command: 'df -h',
  startedAtMs: Date.now() - 5000,
  exitCode: 0,
  durationMs: 200,
  timedOut: false,
  truncated: false,
  cancelled: false,
  rejected: null,
  ...over,
})

/** 按 URL 分派；每个端点的路径都是唯一的，所以只认路径不认方法。 */
function stubFetch(routes: Array<[string, () => unknown | { status: number; body: string }]>): string[] {
  const seen: string[] = []
  vi.stubGlobal('EventSource', FakeEventSource)
  vi.stubGlobal(
    'fetch',
    vi.fn(async (input: RequestInfo | URL) => {
      const url = typeof input === 'string' ? input : input instanceof URL ? input.pathname : input.url
      seen.push(url)
      for (const [prefix, make] of routes) {
        if (url.startsWith(prefix)) {
          const r = make()
          if (r && typeof r === 'object' && 'status' in (r as object)) {
            const fail = r as { status: number; body: string }
            return new Response(fail.body, { status: fail.status })
          }
          return new Response(JSON.stringify(r), { status: 200, headers: { 'Content-Type': 'application/json' } })
        }
      }
      return new Response('no route', { status: 404 })
    }),
  )
  return seen
}

/**
 * 两句风险提示的**逐字原文**——抄自 `crates/forge-client/src/debug_session/text.rs` 的
 * `risk_lines()`。测试里再写一遍是刻意的：这份字符串正是"前端不得自己写一份"的对象，
 * 抄错一个字（比如漏掉"不要贴到群里或任何公开渠道"）必须让下面那条断言红，
 * 而不是跟着一起错。
 */
const RISK_A = '知道这串码的人可以在本机以你的身份执行任意命令。'
const RISK_B = '只私聊发给你认识、并且正在帮你排查的同事；不要贴到群里或任何公开渠道，也不要发给主动来向你索要配对码的人。'

const NO_SESSION = (): Record<string, unknown> => ({ ok: true, session: null, riskLines: [RISK_A, RISK_B] })

function render(over: Partial<Parameters<typeof RemoteHelpPanel>[0]> = {}) {
  const toast = vi.fn()
  const props = { open: true, defaultCwd: '/ws/a' as string | null, toast, ...over }
  container = document.createElement('div')
  document.body.appendChild(container)
  root = createRoot(container)
  act(() => {
    root?.render(<RemoteHelpPanel {...props} />)
  })
  return { props, toast }
}

const q = (sel: string): HTMLElement | null => container?.querySelector(sel) ?? null
const text = (sel: string): string => q(sel)?.textContent ?? ''

async function settle(): Promise<void> {
  await act(async () => {
    await Promise.resolve()
    await Promise.resolve()
    await Promise.resolve()
  })
}

/* ── 用例 ──────────────────────────────────────────────────────────────── */

describe('远程求助卡', () => {
  beforeEach(() => FakeEventSource.reset())

  it('没有会话时显示发起前那一屏：工程目录来自构建历史、两句风险提示**来自服务端**', async () => {
    stubFetch([
      ['/api/jobs', () => ({ jobs: JOBS })],
      ['/api/debug-sessions/current', () => NO_SESSION()],
    ])
    render()
    await settle()

    // 候选目录按 history 的先后（最近的在前），默认选中抽屉传进来的那条
    const chips = [...(q('#rh-cwds')?.querySelectorAll('button') ?? [])]
    expect(chips.map((c) => c.getAttribute('data-cwd'))).toEqual(['/ws/a', '/ws/b'])
    expect(q('[data-cwd="/ws/a"]')?.getAttribute('data-active')).toBe('true')
    // ⚠️ **id 不含 cwd**（路径里的 `/` 会让 `#rh-cwd-/ws/a` 不是合法选择器，而验收脚本里
    // "选择器写错了"与"这个元素没渲染"长得一样）⇒ 定位一律用 `[data-cwd="…"]`。
    expect(q('[data-cwd="/ws/b"]')?.id).toBe('rh-cwd-1')

    // 🔴 两句风险提示都在（合成一句会让"该怎么发"消失在排版里）
    const risk = text('#rh-risk')
    expect(risk).toContain('任意命令')
    expect(risk).toContain('私聊')
    expect(risk).toContain('公开渠道')

    // 时长默认 1 小时
    expect(q('#rh-ttl-3600')?.getAttribute('data-active')).toBe('true')
    expect((q('#rh-start') as HTMLButtonElement).disabled).toBe(false)
  })

  it('发起：POST 的体是 `{cwd, ttlSeconds}`，成功后显示求助文本与「等待使用」', async () => {
    const seen: Array<{ url: string; body: string }> = []
    vi.stubGlobal('EventSource', FakeEventSource)
    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
        const url = typeof input === 'string' ? input : input instanceof URL ? input.pathname : input.url
        seen.push({ url, body: String(init?.body ?? '') })
        if (url.startsWith('/api/jobs')) return new Response(JSON.stringify({ jobs: JOBS }), { status: 200 })
        if (url.startsWith('/api/debug-sessions/current')) {
          return new Response(JSON.stringify(seen.some((s) => s.url === '/api/debug-sessions') ? viewBody() : NO_SESSION()), { status: 200 })
        }
        return new Response(JSON.stringify(viewBody()), { status: 200 })
      }),
    )
    render()
    await settle()

    // 切到另一个目录、换成 30 分钟，再发起 —— 两样都要真的带上
    act(() => (q('[data-cwd="/ws/b"]') as HTMLButtonElement).click())
    act(() => (q('#rh-ttl-1800') as HTMLButtonElement).click())
    await act(async () => {
      ;(q('#rh-start') as HTMLButtonElement).click()
      await Promise.resolve()
      await Promise.resolve()
      await Promise.resolve()
    })
    await settle()

    const post = seen.find((s) => s.url === '/api/debug-sessions')
    expect(post, '没有发出 POST /api/debug-sessions').toBeTruthy()
    expect(JSON.parse(post!.body)).toEqual({ cwd: '/ws/b', ttlSeconds: 1800 })

    // 求助文本原样显示（它要被复制去喂给另一个 AI）
    expect(text('#rh-help-text')).toContain('forge debug info 7KQ2MZ')
    expect(text('#rh-status')).toContain(translateRequired('等待使用', 'zh-CN'))
    expect(q('#rh-code-left'), '等待使用时要给配对码剩余时间').toBeTruthy()
  })

  /**
   * 「症状」那一格的接线：填进框里的东西要真的进 POST 体，**不填时那个键根本不该存在**。
   *
   * 🔴 为什么断言的是"键不存在"而不是"值为空串"：服务端按 `Option<String>` 收，`""` 与
   * `None` 在它那边会走同一条路（都当没填），但**空串会让这条接线以后再也测不出来**
   * —— 一个"永远发 `symptom: ''`"的实现同样能过"值为空"的断言，而它意味着前端**从来没有
   * 真正把用户填的东西传出去**（§㊸：有没有更笨的实现也能通过这条验收）。
   *
   * 真机背景（2026-09-16，两轮）：协助方的 AI 只拿到"怎么连"时会完全不动手，它反问
   * "对方没说坏在哪" —— 这一格就是给它一个诊断起点。
   */
  async function startWithSymptom(value: string): Promise<Record<string, unknown>> {
    const seen: Array<{ url: string; body: string }> = []
    vi.stubGlobal('EventSource', FakeEventSource)
    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
        const url = typeof input === 'string' ? input : input instanceof URL ? input.pathname : input.url
        seen.push({ url, body: String(init?.body ?? '') })
        if (url.startsWith('/api/jobs')) return new Response(JSON.stringify({ jobs: JOBS }), { status: 200 })
        // 始终"没有会话"：这样发起按钮一直在，且不会被 `AlreadyRunning` 分支截走
        if (url.startsWith('/api/debug-sessions/current')) return new Response(JSON.stringify(NO_SESSION()), { status: 200 })
        return new Response(JSON.stringify(viewBody()), { status: 200 })
      }),
    )
    render()
    await settle()

    act(() => {
      const input = q('#rh-symptom') as HTMLInputElement
      // React 受控组件：直接改 `.value` 不会触发 onChange，得走原生 setter + input 事件
      const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!
      setter.call(input, value)
      input.dispatchEvent(new Event('input', { bubbles: true }))
    })
    await act(async () => {
      ;(q('#rh-start') as HTMLButtonElement).click()
      await Promise.resolve()
      await Promise.resolve()
      await Promise.resolve()
    })
    await settle()

    const post = seen.find((s) => s.url === '/api/debug-sessions')
    expect(post, '没有发出 POST /api/debug-sessions').toBeTruthy()
    return JSON.parse(post!.body) as Record<string, unknown>
  }

  it('🔴 症状填了就进请求体，且两端空白被收掉', async () => {
    expect(await startWithSymptom('  构建卡在 syncing 不动  ')).toMatchObject({
      symptom: '构建卡在 syncing 不动',
    })
  })

  it('🔴 症状是空白时**那个键根本不存在** —— 否则求助文本里会多一个空标题', async () => {
    const body = await startWithSymptom('   ')
    expect(body).not.toHaveProperty('symptom')
    // 正对照：同一条接线在填了东西时**确实**会带上它 —— 否则上面那条断言可能只是因为
    // 这条路径整体没工作（"键不存在"与"我根本没测到"在这里长得一样）。
    expect(body).toMatchObject({ cwd: expect.any(String), ttlSeconds: expect.any(Number) })
  })

  it('🔴 已连接时显示服务端给的 IP；`peerIp` 为 null 时**不显示那一格**', async () => {
    stubFetch([
      ['/api/jobs', () => ({ jobs: JOBS })],
      [
        '/api/debug-sessions/current',
        () => viewBody({ phase: 'active', peerIp: '10.1.2.3', sessionExpiresAtMs: Date.now() + 3_600_000, boundAtMs: Date.now() }),
      ],
    ])
    render()
    await settle()
    expect(text('#rh-status')).toContain('已连接')
    expect(text('#rh-peer-ip')).toContain('10.1.2.3')
    expect(text('#rh-status')).toContain('剩余')

    // peerIp 为 null 的那一档（manager 拿不到对端地址）——**整格消失**，不是"未知"
    act(() => root?.unmount())
    container?.remove()
    stubFetch([
      ['/api/jobs', () => ({ jobs: JOBS })],
      ['/api/debug-sessions/current', () => viewBody({ phase: 'active', peerIp: null, sessionExpiresAtMs: Date.now() + 3_600_000 })],
    ])
    render()
    await settle()
    expect(text('#rh-status')).toContain('已连接')
    expect(q('#rh-peer-ip'), 'manager 没给 IP 时不该有这一格').toBeNull()
    expect(text('#rh-status')).not.toContain('来自')
  })

  it('④ 命令列表来自快照，被拒的命令也在（它**没有对应事件**）', async () => {
    const rejected = command({ seq: 5, command: 'sleep 1000', exitCode: null, durationMs: null, rejected: '对方机器同时最多跑 4 条命令，现在已满，请稍后重试' })
    stubFetch([
      ['/api/jobs', () => ({ jobs: JOBS })],
      [
        '/api/debug-sessions/current',
        () =>
          viewBody({ phase: 'active', commands: [command({ seq: 7, command: 'ls -la' }), rejected] }, { riskLines: ['a', 'b'] }),
      ],
    ])
    render()
    await settle()
    const rows = [...(q('#rh-rows')?.querySelectorAll('[data-kind="command"]') ?? [])]
    expect(rows.map((r) => r.id)).toEqual(['rh-row-7', 'rh-row-5'])
    expect(rows[1].textContent).toContain('没跑起来：对方机器同时最多跑 4 条命令')
    expect(rows[0].textContent).toContain('退出 0')
  })

  it('④ 收到 `commandFinished` 要回读一次 `GET current`（终态只有快照里有）', async () => {
    const seen = stubFetch([
      ['/api/jobs', () => ({ jobs: JOBS })],
      ['/api/debug-sessions/current', () => viewBody({ phase: 'active', commands: [command()] })],
    ])
    render()
    await settle()
    const before = seen.filter((u) => u === '/api/debug-sessions/current').length
    expect(before).toBe(1)

    const es = FakeEventSource.all[0]
    expect(es, '没有打开事件流').toBeTruthy()
    await act(async () => {
      es.emit(
        { kind: 'commandFinished', seq: 5, connId: 'aa', exitCode: 0, durationMs: 200, timedOut: false, truncated: false, cancelled: false },
        '1:5',
      )
      await Promise.resolve()
      await Promise.resolve()
      await Promise.resolve()
    })
    await settle()
    expect(
      seen.filter((u) => u === '/api/debug-sessions/current').length,
      '命令的终态只有快照里有 —— 收到命令事件就该回读一次',
    ).toBe(before + 1)

    // 而"不看快照、只按事件拼"的那一类事件**不该**额外发请求（回读也拿不到它们）
    const mid = seen.filter((u) => u === '/api/debug-sessions/current').length
    await act(async () => {
      es.emit({ kind: 'notice', seq: 6, message: '有人用错误的配对码尝试加入' }, '1:6')
      await Promise.resolve()
    })
    await settle()
    expect(seen.filter((u) => u === '/api/debug-sessions/current').length).toBe(mid)
    // 陌生人尝试要出现在列表里（它不在快照里，只能靠事件）
    expect(text('#rh-rows')).toContain('有人用错误的配对码尝试加入')
  })

  it('换会话代号时事件整段重来（新会话的 seq 从 1 开始，混着就是上一场的残留）', async () => {
    stubFetch([
      ['/api/jobs', () => ({ jobs: JOBS })],
      ['/api/debug-sessions/current', () => viewBody({ phase: 'active', commands: [] })],
    ])
    render()
    await settle()
    const es = FakeEventSource.all[0]
    await act(async () => {
      es.emit({ kind: 'notice', seq: 3, message: '上一场的提示' }, '1:3')
      await Promise.resolve()
    })
    await settle()
    expect(text('#rh-rows')).toContain('上一场的提示')

    await act(async () => {
      es.emit({ kind: 'notice', seq: 1, message: '新一场的提示' }, '2:1')
      await Promise.resolve()
    })
    await settle()
    const rows = text('#rh-rows')
    expect(rows, '新一场的提示要显示').toContain('新一场的提示')
    expect(rows, '上一场的事件必须清掉').not.toContain('上一场的提示')
  })

  it('⑤ 发起失败时说的是服务端那句话（不是"发起失败"这四个字）', async () => {
    const body = JSON.stringify({ ok: false, error: '本机已经有一次进行中的求助（7KQ2MZ）——先点「结束求助」，再发起新的', errorCode: 'DEBUG_SESSION_ALREADY_RUNNING' })
    vi.stubGlobal('EventSource', FakeEventSource)
    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
        const url = typeof input === 'string' ? input : input instanceof URL ? input.pathname : input.url
        if (url.startsWith('/api/jobs')) return new Response(JSON.stringify({ jobs: JOBS }), { status: 200 })
        if (init?.method === 'POST') return new Response(body, { status: 409 })
        return new Response(JSON.stringify(NO_SESSION()), { status: 200 })
      }),
    )
    render()
    await settle()
    await act(async () => {
      ;(q('#rh-start') as HTMLButtonElement).click()
      await Promise.resolve()
      await Promise.resolve()
      await Promise.resolve()
    })
    await settle()
    expect(text('#rh-error')).toContain('先点「结束求助」，再发起新的')
  })

  it('结束求助：POST `current/end`，成功后刷新并给一句 toast', async () => {
    const seen: string[] = []
    vi.stubGlobal('EventSource', FakeEventSource)
    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
        const url = typeof input === 'string' ? input : input instanceof URL ? input.pathname : input.url
        if (init?.method === 'POST') {
          seen.push(url)
          return new Response(JSON.stringify({ ok: true, ending: true }), { status: 200 })
        }
        if (url.startsWith('/api/jobs')) return new Response(JSON.stringify({ jobs: JOBS }), { status: 200 })
        const afterEnd = seen.includes('/api/debug-sessions/current/end')
        return new Response(
          JSON.stringify(
            afterEnd
              ? viewBody({ phase: 'ended', endReason: 'host_ended' }, { endReasonText: '你结束了这次求助。' })
              : viewBody({ phase: 'active' }),
          ),
          { status: 200 },
        )
      }),
    )
    const { toast } = render()
    await settle()
    await act(async () => {
      ;(q('#rh-end') as HTMLButtonElement).click()
      await Promise.resolve()
      await Promise.resolve()
      await Promise.resolve()
    })
    await settle()
    expect(seen).toEqual(['/api/debug-sessions/current/end'])
    expect(toast).toHaveBeenCalled()
    // 🔴 结束原因**用服务端给的那一句**，不是前端按 `endReason` 再分一次支
    expect(text('#rh-end-reason')).toContain('你结束了这次求助。')
    expect(q('#rh-end'), '已经结束了就不该再有结束按钮').toBeNull()
  })

  it('🔴 结束原因用服务端整句；服务端没给那句话时说的是"我不知道为什么"，不是"你结束了"', async () => {
    stubFetch([
      ['/api/jobs', () => ({ jobs: JOBS })],
      // `endReasonText` 缺失（更老的 daemon）但 `endReason` 有值 —— 这一档最容易被写错
      ['/api/debug-sessions/current', () => viewBody({ phase: 'ended', endReason: 'daemon_stopped' }, { endReasonText: null })],
    ])
    render()
    await settle()
    const reason = text('#rh-end-reason')
    expect(reason).toContain('daemon_stopped')
    expect(reason, '不能把它说成"你结束了"').not.toContain('你结束了')
  })

  it('实时流没连上时说得出来（不是假装一切正常）', async () => {
    stubFetch([
      ['/api/jobs', () => ({ jobs: JOBS })],
      ['/api/debug-sessions/current', () => viewBody({ phase: 'active' })],
    ])
    render()
    await settle()
    // 从没收到过 `open`/`message`
    expect(text('#rh-live')).toContain('未连接')
  })

  it('英文界面下静态文案都翻了；动态值走 `raw()` 原样带出（那是约定，不是漏翻）', async () => {
    stubFetch([
      ['/api/jobs', () => ({ jobs: JOBS })],
      ['/api/debug-sessions/current', () => NO_SESSION()],
    ])
    setLocale('en-US')
    // 🔴 **这条真正守住的是"有没有登记 key"**：`t()` 在 en-US 下对未登记的 key **直接抛**
    //（`i18n.ts` 的 `translateRequired`），而抛在 render 里 = 这个用例当场红。
    // 也就是说"新加一句 `t('…')` 忘了登记英文"不需要额外断言——框架替你报。
    render()
    await settle()
    expect(text('#diag-card-remote-help')).toContain('Remote help')
    expect(text('#rh-ttl')).toContain('1 hour')
    expect(text('#rh-start')).toContain('Start remote help')
    expect(q('#rh-cwds'), '有构建历史时应当列出候选目录').toBeTruthy()
    // 服务端给的那两句**保持原样**（它们是"原始内容"，同 `raw()` 的约定：界面不把外部
    // 诊断内容假翻译成另一种语言）——所以它们在这里仍然是中文，这不是漏翻。
    expect(text('#rh-risk')).toContain('知道这串码的人')
    expect(text('#rh-risk')).toContain('私聊')
  })
})
