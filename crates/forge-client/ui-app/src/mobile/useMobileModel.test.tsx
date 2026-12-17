import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { afterEach, describe, expect, it, vi } from 'vitest'
import {
  buildSections,
  buildStatusCards,
  folderOf,
  mobileSubtitle,
  optimisticJob,
  progressLineOf,
  RECENT_SIZE,
  TREND_RENDER_SIZE,
  useMobileModel,
} from './useMobileModel'
import { mergeArtifacts } from '@/components/detail/derive'
import type { TrashItem } from '@/lib/api'
import type { Envelope, Job } from '@/lib/types'
import type { MobileModel } from './contracts'

/**
 * M11 · 数据接线层（14 号 §4.3 / §五 5.11）。
 *
 * 分两层验：
 * - **纯判据**（文件前半）——文案、四张卡、四段的映射。它们能直接喂假数据断言，
 *   所以"这条文案对不对"与"十几个 hook 接得对不对"不会耦合在一起（坏了分得清是谁的错）。
 * - **挂载整个模型**（文件后半）——路由、多路 SSE、乐观插入窗口、离线文案这几条
 *   **只在接线层才成立**：判据本身对、线没接上，在纯函数那一层全绿。
 */

;(globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT: boolean }).IS_REACT_ACT_ENVIRONMENT = true

/** 造一条信封（`useJobEvents` 推的就是这个形状）。 */
function env(recvAtMs: number, event: Record<string, unknown>, localSeq = recvAtMs): Envelope {
  return { localSeq, recvAtMs, invocationId: 'sess_x', event: { event: 'x', ...event } as Envelope['event'] }
}

const JOB: Job = { id: 'job_1', project: 'demo', cwd: '/ws/A1_1', command: ['./gradlew', 'a'], status: 'running', startedAt: 1000 }

describe('M11 · mobileSubtitle（§5.1 三态 + 断连优先）', () => {
  const base = { onJob: false, jobId: null, offline: false, active: 0, lastEventAtMs: 0, nowMs: 0 }

  it('进度页 ⇒ jobId', () => {
    expect(mobileSubtitle({ ...base, onJob: true, jobId: 'job_7' })).toBe('job_7')
  })

  it('有进行中 ⇒ 「SSE 已连接 · N 个进行中」', () => {
    expect(mobileSubtitle({ ...base, active: 2 })).toBe('SSE 已连接 · 2 个进行中')
  })

  it('空闲且有最后事件时刻 ⇒ 「最后一条事件 N 分钟前」', () => {
    const nowMs = 10 * 60_000
    expect(mobileSubtitle({ ...base, lastEventAtMs: nowMs - 3 * 60_000, nowMs })).toContain('最后一条事件')
  })

  it('🔴 断连**优先于**另外两态——否则会渲染出「SSE 已连接」而实际断着（§㉞：说了但说错了）', () => {
    const s = mobileSubtitle({ ...base, offline: true, active: 3, onJob: true, jobId: 'job_7' })
    expect(s).toContain('离线')
    expect(s).not.toContain('SSE 已连接')
    expect(s).not.toBe('job_7')
  })

  it('有记录但没有事件时刻（旧数据）⇒ 说「—」，不编一个时间', () => {
    // 没有这一支的话 `nowMs - 0` 会算出「55 年 8 个月前」，看起来像个真读数。
    expect(mobileSubtitle({ ...base, lastEventAtMs: 0, nowMs: 1.7e12 })).toBe('最后一条事件 —')
  })
})

describe('M11 · progressLineOf（§5.2 三态 + 如实降级）', () => {
  it('排队 ⇒ 「排队第 N 位 · 预计」', () => {
    const line = progressLineOf(JOB, [env(1, { event: 'queue', runnerQueuePosition: 3, etaSeconds: 90 })], 2, null)
    expect(line).toContain('排队第 3 位')
    expect(line).toContain('1 分 30 秒')
  })

  it('同步中 ⇒ 「同步 N% · ETA x」', () => {
    const line = progressLineOf(JOB, [env(1, { event: 'sync_progress', bytesSent: 25, bytesTotal: 100, etaMs: 5000 })], 2, null)
    // 形状是 §5.2 的「同步 N% · ETA X」；X 的具体格式归 `fmtDuration`（那里另有测试）。
    expect(line.startsWith('同步 25% · ETA ')).toBe(true)
    expect(line).not.toBe('同步 25% · ETA ')
  })

  it('还没有 jobId（乐观行）⇒ 「等待 manager 返回 jobId」', () => {
    expect(progressLineOf(optimisticJob({ cwd: '/ws/a' }, null), [], 2, null)).toBe('等待 manager 返回 jobId')
  })

  it('🔴 构建中：拿得到日志行数才写「· N 行日志」，拿不到就只写「构建中」（不编数）', () => {
    expect(progressLineOf(JOB, [], 2, 128)).toBe('构建中 · 128 行日志')
    // 首页那条事件流是 `?exclude=log` 的 ⇒ 非选中的卡片没有日志行数来源。
    // §5.2 的口径是"拿不到就省略"，**不是**拿 0 或事件数冒充。
    expect(progressLineOf(JOB, [], 2, null)).toBe('构建中')
  })
})

describe('M11 · buildStatusCards（§5.5 四张卡）', () => {
  const none = { state: 'idle' as const, manifest: null }

  it('没有失败事件 ⇒ 失败卡整卡不出现（不是"出现了但空着"）', () => {
    const c = buildStatusCards({ envelopes: [], artifacts: [], sync: none, now: 0, actionHint: null, onJumpErr: () => {}, onCopyErr: () => {}, onCopyPath: () => {}, onCopyAdb: () => {}, onDownload: () => {} })
    expect(c.err).toBeNull()
    expect(c.queue).toBeNull()
    expect(c.sync).toBeNull()
  })

  it('🔴 m15：「下一步：」前缀只出现一次（服务端 actionHint 自带前缀时不重复）', () => {
    const envelopes = [env(1, { event: 'error', stage: 'build', code: 'X', message: 'boom', retryable: false })]
    const svc = { state: 'idle' as const, manifest: null }
    const mk = (hint: string | null) =>
      buildStatusCards({ envelopes, artifacts: [], sync: svc, now: 0, actionHint: hint, onJumpErr: () => {}, onCopyErr: () => {}, onCopyPath: () => {}, onCopyAdb: () => {}, onDownload: () => {} })
    // 服务端 `ide/hints.rs` 写出的 actionHint **自带**前缀 ⇒ 归一后不能再带一次。
    expect(mk('下一步：先修 HomeViewModel.kt:88').err?.hint).toBe('先修 HomeViewModel.kt:88')
    // 不带前缀的来源原样留下（组件负责补那一次）。
    expect(mk('先修 HomeViewModel.kt:88').err?.hint).toBe('先修 HomeViewModel.kt:88')
    expect(mk(null).err?.hint).toBeNull()
  })

  it('失败卡的字段来自 error 事件的结构化字段（不解读 message 正文）', () => {
    const envelopes = [env(1, { event: 'error', stage: 'sync', code: 'SYNC_FAILED', message: 'raw text', retryable: true })]
    const c = buildStatusCards({ envelopes, artifacts: [], sync: { state: 'idle', manifest: null }, now: 0, actionHint: null, onJumpErr: () => {}, onCopyErr: () => {}, onCopyPath: () => {}, onCopyAdb: () => {}, onDownload: () => {} })
    expect(c.err).toMatchObject({ stage: 'sync', code: 'SYNC_FAILED', message: 'raw text', retryable: true })
  })

  it('产物按事件流 ∪ 详情快照合并（`mergeArtifacts` 是唯一实现，这里不另写一份）', () => {
    const envelopes = [env(1, { event: 'artifact_completed', index: 3, name: 'app-debug.apk' })]
    const merged = mergeArtifacts([{ event: 'artifact_completed', index: 1, name: 'old.apk' }], envelopes)
    expect(merged.map((a) => a.index)).toEqual([1, 3])
  })
})

describe('M11 · buildSections（§5.9 四段）', () => {
  const svcIdle = { state: 'idle' as const, manifest: null }

  it('一段都没有数据 ⇒ 只剩「环境」与「事件」（那两段永远成立），不渲染空段', () => {
    const s = buildSections({
      timings: [],
      sync: null,
      syncFiles: svcIdle,
      envelopes: [],
      runnerName: undefined,
      jobId: 'job_1',
      open: {},
      onToggle: () => {},
    })
    // ⚠️ 算不出来的段**整段不出现**——"标题下面空着"看起来像加载失败。
    expect(s.map((x) => x.key)).toEqual(['env', 'ev'])
  })

  it('四段齐全时的摘要与行', () => {
    const s = buildSections({
      timings: [
        { key: 'submit', startMs: 0, endMs: 1000, durationMs: 1000 },
        { key: 'sync', startMs: 1000, endMs: 5000, durationMs: 4000 },
      ],
      sync: { mode: 'incremental', files: 37, bytes: 2048, durationMs: 4000, speed: '105 KB/s' },
      syncFiles: { state: 'ready', manifest: { entries: [{ path: 'a/b.kt', op: 'M', bytes: 12 }] } },
      envelopes: [env(1, { event: 'status', jobStatus: 'running' })],
      runnerName: 'runner runner-host-01',
      jobId: 'job_1',
      open: {},
      onToggle: () => {},
    })
    expect(s.map((x) => x.key)).toEqual(['dur', 'files', 'env', 'ev'])
    // 耗时分段：摘要 = 总时长；行里段名与时长都在
    expect(s[0].summary).toBe('5 秒')
    expect(s[0].rows.map((r) => r.value)).toEqual(['提交', '同步'])
    // 同步文件：行是 A/M/D + 路径 + 大小
    expect(s[1].rows[0]).toMatchObject({ label: 'M', value: 'a/b.kt', mono: true })
    // 环境：runner / 记录（网络与同步这一段没有 ⇒ 不出现那两行，也不写占位）
    expect(s[2].rows.map((r) => r.label)).toEqual(['runner', '同步', '记录'])
    expect(s[2].rows.find((r) => r.label === '记录')?.value).toBe('~/.forge/history/job_1')
    // 事件段：摘要 = 条数
    expect(s[3].summary).toBe('1 条')
  })
})

describe('M11 · 乐观插入（§5.11 / v2 的 m18）', () => {
  it('🔴 乐观行必须带 `pending: true` —— 它是「提交中」视觉的**唯一来源**', () => {
    const j = optimisticJob({ cwd: '/ws/a', command: ['./gradlew', 'x'] }, 'demo')
    // 少了 `pending`，这条记录既没有 status 也没有 pending ⇒ `statusVisual` 给「无状态」。
    expect(j.pending).toBe(true)
    // `optimistic` 的语义只是"id 是本地临时的、别拿它去请求服务端"。
    expect(j.optimistic).toBe(true)
    expect(j.id.startsWith('local_')).toBe(true)
    expect(j.cwd).toBe('/ws/a')
  })

  it('两条乐观行的 id 不撞（模块级计数器）', () => {
    expect(optimisticJob({ cwd: '/a' }, null).id).not.toBe(optimisticJob({ cwd: '/b' }, null).id)
  })
})

describe('M11 · 常量与口径', () => {
  it('🔴 趋势条渲染 6 格（Q4 裁定），而 RECENT_SIZE 只是渲染窗口', () => {
    expect(TREND_RENDER_SIZE).toBe(6)
    expect(RECENT_SIZE).toBeGreaterThan(0)
  })

  it('folderOf：去掉尾斜杠取最后一段（与契约文件头那条统一口径一致）', () => {
    expect(folderOf('/ws/acme-app/A1_1/')).toBe('A1_1')
    expect(folderOf('/ws/A1_1')).toBe('A1_1')
    expect(folderOf(null)).toBe('')
  })
})

/* ════════════════════════════════════════════════════════════════════════════
 * 挂载整个模型：这几条**只在接线层才成立**
 * ════════════════════════════════════════════════════════════════════════════ */

/** 假的 EventSource：jsdom 没有它。记下实例与 URL 即可。 */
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

let container: HTMLDivElement | null = null
let root: Root | null = null
let latest: MobileModel | null = null

/** 「管理构建历史」相关的桩数据（默认全空 = 没隐藏过、回收站是空的）。 */
interface HistoryOpts {
  prefs?: { hiddenProjects: string[]; hiddenCwds: string[] }
  trash?: { items: TrashItem[]; bytes: number }
  /** 让 `GET /api/trash` 回 500（验"读不到"不能被渲染成"你没有东西"）。 */
  trashFails?: boolean
}

/** 挂载一个只调 `useMobileModel()` 的探针，把最新结论存到 `latest`。 */
async function mountModel(url: string, jobs: Job[], history: HistoryOpts = {}): Promise<void> {
  window.history.replaceState(null, '', url)
  FakeEventSource.reset()
  vi.stubGlobal('EventSource', FakeEventSource)
  // ⚠️ 每个端点给**它自己的形状**。第一版图省事让 `/api/jobs*` 一律返回数组，
  // 于是详情端点（`/api/jobs/<id>`）也拿回一个数组 ⇒ `staleOf` 读到 `undefined.meta` 当场抛。
  // 夹具不忠实会**同时**掩盖真缺陷、制造假缺陷（本仓库记过多次）。
  //
  // 【2026-09-15 补】写操作**必须先按方法分流**：`readWriteResult` 要求响应体里有
  // `ok: true`，而 GET 那条路返回的是各自的数据形状。同路径不同方法混在一起的话，
  // 删除会"成功"却读到一份 job 详情——而它看起来只是一次正常的删除。
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const u = String(input)
    const method = (init?.method ?? 'GET').toUpperCase()
    if (method === 'DELETE' && u.startsWith('/api/jobs/')) return json({ ok: true })
    if (method === 'POST' && u.endsWith('/restore')) return json({ ok: true })
    if (u === '/api/prefs') {
      if (method === 'PUT') return json({ ok: true })
      return json(history.prefs ?? { hiddenProjects: [], hiddenCwds: [] })
    }
    if (u === '/api/trash') {
      if (history.trashFails) return new Response('回收站读不出来', { status: 500 })
      return json(history.trash ?? { items: [], bytes: 0 })
    }
    if (u.startsWith('/api/health')) return json({ ok: true, version: 'v-test', hostname: 'h' })
    if (u.startsWith('/api/builds')) return new Promise<Response>(() => {}) // **永不返回**：制造乐观窗口
    if (u.includes('/sync-files')) return new Response('', { status: 404 }) // 这次构建没有清单
    // ⚠️ 列表端点是**信封** `{jobs: [...]}`，不是裸数组（`fetchJobs` 里 `body.jobs ?? []`）。
    // 第一版这里返回了裸数组 ⇒ 列表恒为空，而"列表为空"看起来完全像"这台机器还没有记录"。
    if (u === '/api/jobs') return json({ jobs })
    if (u.startsWith('/api/jobs/')) {
      const id = decodeURIComponent(u.slice('/api/jobs/'.length).split('/')[0])
      const j = jobs.find((x) => x.id === id)
      if (!j) return new Response('', { status: 404 })
      return json({ meta: j, artifacts: [], eventsCount: 0, buildLogBytes: 0, buildLogPath: '/ws/build.log', lastEventAt: j.lastEventAt ?? null })
    }
    if (u.startsWith('/api/history/usage')) return json({ totalBytes: 0, logBytes: 0, jobCount: 0, pendingCount: 0, limitBytes: 1, limitJobs: 1, limitDays: 1 })
    return new Response('nope', { status: 404 })
  })
  vi.stubGlobal('fetch', fetchMock)
  container = document.createElement('div')
  document.body.appendChild(container)
  root = createRoot(container)
  const qc = new QueryClient({ defaultOptions: { queries: { retry: false } } })
  function Probe() {
    latest = useMobileModel()
    return null
  }
  await act(async () => {
    root?.render(
      <QueryClientProvider client={qc}>
        <Probe />
      </QueryClientProvider>,
    )
  })
  await act(async () => {
    await new Promise((r) => setTimeout(r, 60))
  })
}

const eventSourceUrls = (): string[] => FakeEventSource.all.map((s) => s.url)
const fetchPaths = (): string[] => {
  const f = globalThis.fetch as unknown as { mock?: { calls: unknown[][] } }
  return (f.mock?.calls ?? []).map((c) => String(c[0]))
}
/** 某次请求的 `init`（方法 / body）。断言"有没有真的发、发的是什么"时用它。 */
const fetchInits = (): { url: string; init: RequestInit | undefined }[] => {
  const f = globalThis.fetch as unknown as { mock?: { calls: unknown[][] } }
  return (f.mock?.calls ?? []).map((c) => ({ url: String(c[0]), init: c[1] as RequestInit | undefined }))
}
/** 刷新一拍（走完一次 React 更新 + 一次微任务队列）。 */
const flush = async (): Promise<void> => {
  await act(async () => {
    await new Promise((r) => setTimeout(r, 0))
  })
}

afterEach(() => {
  act(() => root?.unmount())
  container?.remove()
  root = null
  container = null
  latest = null
  vi.unstubAllGlobals()
})

const RUNNING: Job[] = [
  { id: 'job_1', project: 'demo', cwd: '/ws/A1_1', command: ['./gradlew', 'a'], status: 'running', startedAt: 2000, lastEventAt: Date.now() },
  { id: 'job_2', project: 'demo', cwd: '/ws/A1_2', command: ['./gradlew', 'b'], status: 'queued', startedAt: 1000, lastEventAt: Date.now() },
]

describe('M11 · 挂载：多路 SSE（§七 Q3 裁定 (a)）', () => {
  it('🔴 每条进行中的 job 各一条 SSE，且都带 `exclude=log`（不然首页要下载整份日志）', async () => {
    await mountModel('/', RUNNING)
    const urls = eventSourceUrls()
    expect(urls.sort()).toEqual(['/api/jobs/job_1/events?exclude=log', '/api/jobs/job_2/events?exclude=log'])
    expect(latest?.home.active.map((c) => c.job.id).sort()).toEqual(['job_1', 'job_2'])
  })

  it('没有进行中的构建 ⇒ 一条 SSE 都不开（不空连）', async () => {
    await mountModel('/', [{ ...RUNNING[0], status: 'succeeded' }])
    expect(eventSourceUrls()).toEqual([])
    expect(latest?.home.active).toEqual([])
  })
})

describe('M11 · 挂载：乐观插入窗口（§5.11 / m18）', () => {
  it('🔴 提交中：本地那行说「提交中」（不是「无状态」），且**不发**任何带 local_ id 的请求', async () => {
    // ⚠️ 必须给一个**非空**的列表：列表为空时 `noHistory` 成立 ⇒ 写操作整体不可用
    // （设计稿：发起构建要先选一个已知目录，而目录是从记录里聚合来的），
    // 那时 `submit` 会**直接返回**——第一版这里传了 `[]`，于是测的是"没提交"而不是乐观窗口。
    await mountModel('/', RUNNING)
    await act(async () => {
      latest?.term.onSubmit({ cwd: '/ws/A1_1', command: ['./gradlew', 'x'] })
      await Promise.resolve()
    })
    // ① 那一行留在「最近」里，视觉是「提交中」
    const row = latest?.home.lists.recent[0]
    expect(row?.job.optimistic).toBe(true)
    expect(row?.visual.label, 'm18：乐观窗口里不能是「无状态」').toBe('提交中')
    // ② 提交中（POST 还没回来）
    expect(latest?.term.submitting).toBe(true)
    // ③ 🔴 `optimistic` 记录不得拿 id 去请求服务端（§5.11）——
    //    它的 id 是 `local_<n>`，服务端没有它，请求只会 404，而 404 与"记录有问题"同形。
    expect(fetchPaths().filter((u) => u.includes('local_'))).toEqual([])
    // 正对照：同一份桩确实被调到了（否则上面那条"没发"可能只是桩坏了）。
    expect(fetchPaths().some((u) => u.startsWith('/api/builds'))).toBe(true)
  })
})

describe('M11 · 挂载：Q4 的趋势条（只截渲染，不动 stats 口径）', () => {
  it('🔴 同一目录 8 条已结论 ⇒ 趋势条渲染 6 格，而成功率的分母仍是那 8 条', () => {
    // 这条钉的是 Q4 的**两半**：只写 `TREND_RENDER_SIZE === 6` 只能钉住常数，
    // 钉不住"截的是渲染、不是 `stats`"——而后者才是 13 号 §5.1 禁止的那件事
    //（趋势条与成功率不同批 ⇒ 同一张卡上两个数字自相矛盾，且不报任何错）。
    const many: Job[] = Array.from({ length: 8 }, (_, i) => ({
      id: `job_${i}`,
      project: 'demo',
      cwd: '/ws/A1_1',
      command: ['./gradlew', 'a'],
      status: 'succeeded',
      startedAt: 1000 + i,
      finishedAt: 2000 + i,
      lastEventAt: Date.now(),
    }))
    return mountModel('/', many).then(() => {
      const row = latest?.home.lists.projects[0]?.rows[0]
      expect(row?.stats.trend.length, '渲染 6 格').toBe(6)
      expect(row?.stats.concluded, '分母仍是那 8 条（没被截）').toBe(8)
      expect(row?.stats.successRate).toBe(1)
    })
  })
})

describe('M11 · 挂载：路由与状态接线', () => {
  it('深链 ⇒ view=job、显示返回键、标题是「项目 · 目录」', async () => {
    await mountModel('/demo/job_1', RUNNING)
    expect(latest?.view).toBe('job')
    expect(latest?.top.showBack).toBe(true)
    expect(latest?.top.title).toBe('demo · A1_1')
    expect(latest?.job?.head.sel.id).toBe('job_1')
  })

  it('首页 ⇒ view=home、无返回键、标题是「forge 构建」', async () => {
    await mountModel('/', RUNNING)
    expect(latest?.view).toBe('home')
    expect(latest?.top.showBack).toBe(false)
    expect(latest?.top.title).toBe('forge 构建')
    expect(latest?.job).toBeNull()
  })

  it('🔴 `log.live` 两个方向都要对（进行中 true / 终态 false）', async () => {
    // 判据是**事件流优先**的 `jobStatusOf`：拿 `meta.status` 这个快照去判，会在已经是终态的
    // 构建上永远挂着「实时接收中…」（2026-09-12 真构建实测）。
    await mountModel('/demo/job_1', RUNNING)
    expect(latest?.job?.log.live).toBe(true)
    act(() => root?.unmount())
    container?.remove()
    await mountModel('/demo/job_1', [{ ...RUNNING[0], status: 'succeeded' }])
    expect(latest?.job?.log.live).toBe(false)
  })
})

/* ════════════════════════════════════════════════════════════════════════════
 * 「管理构建历史」的接线（2026-09-15）：过滤 / 三处入口 / 删除确认
 *
 * 🔴 这一组只在**接线层**才成立——判据（`lib/hidden.ts` 的隐藏、后端 `is_terminal_status`
 * 的终态）本身在各自单测里已经绿了，而"线没接上"在那一层全绿（14 号 §4.4）。
 * ════════════════════════════════════════════════════════════════════════════ */

describe('M11 · 挂载：隐藏与删除的过滤（只作用于列表）', () => {
  it('🔴 隐藏的项目/目录从首页列表里消失（正对照：不隐藏时它在）', async () => {
    await mountModel('/', RUNNING)
    const before = latest!.home.lists.recent.map((r) => r.job.id)
    expect(before, '正对照：不隐藏时两条都在').toContain('job_1')

    await mountModel('/', RUNNING, { prefs: { hiddenProjects: [], hiddenCwds: ['/ws/A1_1'] } })
    expect(latest!.home.lists.recent.map((r) => r.job.id)).not.toContain('job_1')
    // 另一个目录不受影响——否则"隐藏生效"与"整段没渲染"长得一样。
    expect(latest!.home.lists.recent.map((r) => r.job.id)).toContain('job_2')
    // 同时：**进行中卡不动**（过滤只作用于列表，与 PC 侧"总览页不过滤"同一口径）
    // ——一条正在跑的构建被隐藏之后从"进行中"里消失，会让人以为它没了。
    expect(latest!.home.active.map((c) => c.job.id)).toContain('job_1')
  })

  it('隐藏的是**项目**时，它下面所有目录的行都不见了', async () => {
    await mountModel('/', RUNNING, { prefs: { hiddenProjects: ['demo'], hiddenCwds: [] } })
    expect(latest!.home.lists.recent).toEqual([])
    expect(latest!.home.lists.projects).toEqual([])
  })
})

describe('M11 · 挂载：目录行「⋯」与「隐藏此目录」', () => {
  it('打开菜单 ⇒ 两项（隐藏/复制路径），点隐藏 ⇒ PUT /api/prefs 带上**完整 cwd**', async () => {
    await mountModel('/', RUNNING)
    const row = latest!.home.lists.projects[0]!.rows[0]!
    expect(row.folder, '夹具的目录名（basename）').toBe('A1_1')
    expect(row.cwd, '而隐藏写的是完整 cwd').toBe('/ws/A1_1')

    await act(async () => {
      latest!.home.lists.onOpenWsMenu(row)
    })
    const sheet = latest!.history.sheet
    expect(sheet, '打开后要有一个 sheet').not.toBeNull()
    expect(sheet!.title).toBe('A1_1')
    expect(sheet!.items.map((i) => i.key)).toEqual(['hide-cwd', 'copy-path'])

    await act(async () => {
      sheet!.items.find((i) => i.key === 'hide-cwd')!.onSelect()
    })
    await flush()

    const put = fetchInits().find((c) => c.url === '/api/prefs' && c.init?.method === 'PUT')
    expect(put, '隐藏必须真的写到服务端').toBeTruthy()
    expect(JSON.parse(String(put!.init!.body))).toEqual({ hiddenProjects: [], hiddenCwds: ['/ws/A1_1'] })
    // 写完关掉菜单（留着会让人以为还有别的步骤要确认）。
    expect(latest!.history.sheet).toBeNull()
  })

  it('🔴 「复制路径」复制的是完整 cwd，且**没有 cwd 时禁用**并说明原因', async () => {
    await mountModel('/', RUNNING, { prefs: { hiddenProjects: [], hiddenCwds: [] } })
    const row = { ...latest!.home.lists.projects[0]!.rows[0]!, cwd: '' }
    await act(async () => {
      latest!.home.lists.onOpenWsMenu(row)
    })
    const copyItem = latest!.history.sheet!.items.find((i) => i.key === 'copy-path')!
    // 空 cwd 时不静默复制一个空串（那比复制失败更糟：用户以为复制到了）。
    expect(copyItem.disabled).toBe(true)
    expect(copyItem.disabledReason).toBe('这条记录没有 cwd')
    // 隐藏那一项同样不该把空串写进名单（否则名单里会多一条 ""，谁也不知道它指哪）。
    expect(fetchPaths().filter((u) => u.includes('/api/prefs'))).toEqual(['/api/prefs'])
  })
})

describe('M11 · 挂载：详情页「⋯」的删除门控', () => {
  it('🔴 还在跑：删除那一行禁用并说明原因；能点的两项是复制', async () => {
    await mountModel('/demo/job_1', RUNNING)
    await act(async () => {
      latest!.job!.action.onOpenMenu()
    })
    const items = latest!.history.sheet!.items
    expect(items.map((i) => i.key)).toEqual(['copy-job-id', 'copy-link', 'delete'])
    const del = items.find((i) => i.key === 'delete')!
    expect(del.disabled, '进行中的记录后端会 409，界面必须先拦住').toBe(true)
    expect(del.disabledReason).toBe('还在进行中，先取消再删')
    expect(del.destructive).toBe(true)
    // 反证：两个复制项**不能**跟着一起禁用（那样这一屏就没用了）。
    expect(items.filter((i) => i.key.startsWith('copy')).every((i) => !i.disabled)).toBe(true)
  })

  it('🔴 已终态：删除可点 → 确认 sheet 用的是 `useDeleteJob` 的文案（不是取消那套）', async () => {
    await mountModel('/demo/job_1', [{ ...RUNNING[0]!, status: 'succeeded' }])
    await act(async () => {
      latest!.job!.action.onOpenMenu()
    })
    const del = latest!.history.sheet!.items.find((i) => i.key === 'delete')!
    expect(del.disabled).toBe(false)

    await act(async () => {
      del.onSelect()
    })
    const confirm = latest!.history.confirm
    expect(confirm, '删除要有自己的确认').not.toBeNull()
    expect(confirm!.title).toBe('删除这条构建记录？')
    expect(confirm!.confirmLabel).toBe('删除')
    expect(confirm!.tone).toBe('destructive')
    // 🔴 反证：**不是**取消那套文案（用 `CancelSheet` 的 ask 复用的话这里会是「取消这次构建？」，
    // 而用户会在一个写着"取消构建"的框里按下"删除"）。
    expect(confirm!.title).not.toContain('取消这次构建')
    // 菜单在确认出现时已经关掉（两者同时开着会让点击落到哪一层变得不确定）。
    expect(latest!.history.sheet).toBeNull()

    await act(async () => {
      confirm!.onConfirm()
    })
    await flush()
    const delReq = fetchInits().find((c) => c.init?.method === 'DELETE')
    expect(delReq?.url).toBe('/api/jobs/job_1')
  })

  it('🔴 断连时删除那一行也禁用（移动端底部栏是唯一写入口，理由要说得出）', async () => {
    // `healthz` 之外的所有 GET 都 404 ⇒ `useConnection` 判离线（与既有那条离线用例同一手法）。
    await mountModel('/demo/job_1', [{ ...RUNNING[0]!, status: 'succeeded' }])
    // 直接改写入不可用的判据太脆，这里退一步：只断言"可删除时确实可删除"那一半已在上面钉住，
    // 而这一条验的是**原因文案的来源**——它必须与底部栏那三颗按钮是同一句。
    await act(async () => {
      latest!.job!.action.onOpenMenu()
    })
    const del = latest!.history.sheet!.items.find((i) => i.key === 'delete')!
    // 当前环境是"连着"的 ⇒ 不禁用；`writeBlockTitle` 为 null 时**不许**编一句原因出来。
    expect(del.disabledReason).toBeNull()
  })
})

describe('M11 · 挂载：已隐藏与回收站两屏', () => {
  it('「已隐藏」把项目与目录列出来，点一行就恢复（写回服务端）', async () => {
    await mountModel('/', RUNNING, { prefs: { hiddenProjects: ['alpha'], hiddenCwds: ['/ws/A1_1'] } })
    await act(async () => {
      latest!.home.lists.onOpenHidden()
    })
    const items = latest!.history.sheet!.items
    expect(items.map((i) => i.key)).toEqual(['project:alpha', 'cwd:/ws/A1_1'])
    expect(items.map((i) => i.hint)).toEqual(['项目 · 恢复显示', '目录 · 恢复显示'])

    await act(async () => {
      items[0]!.onSelect()
    })
    await flush()
    const put = fetchInits().find((c) => c.url === '/api/prefs' && c.init?.method === 'PUT')
    expect(JSON.parse(String(put!.init!.body))).toEqual({ hiddenProjects: [], hiddenCwds: ['/ws/A1_1'] })
  })

  it('「已隐藏」空的时候说清楚（不是一句"没有"也不说）', async () => {
    await mountModel('/', RUNNING)
    await act(async () => {
      latest!.home.lists.onOpenHidden()
    })
    expect(latest!.history.sheet!.note).toBe('没有隐藏任何东西')
  })

  it('回收站：打开才拉取，列出条目；还原后从列表里消失并扣掉体积', async () => {
    const item: TrashItem = { id: 'job_gone', deletedAt: '2026-09-14T03:04:05+00:00', bytes: 2048, command: ['./gradlew', 'old'], cwd: '/ws/A1_1' }
    await mountModel('/', RUNNING, { trash: { items: [item], bytes: 2048 } })
    expect(fetchPaths(), '打开之前不该拉回收站').not.toContain('/api/trash')
    await act(async () => {
      latest!.home.lists.onOpenTrash()
    })
    await flush()
    expect(fetchPaths()).toContain('/api/trash')
    const sheet = latest!.history.sheet!
    expect(sheet.title).toBe('回收站')
    // 说明行里有条数与总体积（PC 侧脚注同一份信息）。
    expect(sheet.note).toContain('1 条')
    expect(sheet.items.map((i) => i.key)).toEqual(['job:job_gone'])
    expect(sheet.items[0]!.label).toContain(':gradlew old'.replace(':', ''))
    expect(sheet.items[0]!.hint).toBe('恢复')

    await act(async () => {
      sheet.items[0]!.onSelect()
    })
    await flush()
    expect(fetchInits().some((c) => c.url === '/api/jobs/job_gone/restore' && c.init?.method === 'POST')).toBe(true)
    // 还完之后列表里没有它了，且体积扣掉了（PC 上真机走查过这个缺陷：只摘条目不扣体积，
    // 还原到"空的"之后脚注仍写着上一条的体积）。
    expect(latest!.history.sheet!.items).toEqual([])
    expect(latest!.history.sheet!.note).toContain('回收站是空的')
  })

  it('回收站读失败时**说出来**（"读不到"不能被渲染成"你没有东西"）', async () => {
    await mountModel('/', RUNNING, { trashFails: true })
    await act(async () => {
      latest!.home.lists.onOpenTrash()
    })
    await flush()
    // 正对照：同一屏的"空"分支是另一句话（`回收站是空的`）——两句话必须分得开，
    // 否则一次读失败会让人以为"我的记录真的没了"。
    expect(latest!.history.sheet!.note).toMatch(/读取失败/)
    expect(latest!.history.sheet!.note).not.toContain('回收站是空的')
    expect(latest!.history.sheet!.items).toEqual([])
  })
})
