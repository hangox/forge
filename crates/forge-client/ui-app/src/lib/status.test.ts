import { describe, expect, it } from 'vitest'
import {
  activeJobs,
  CONCLUDED_STATUSES,
  countActive,
  dashboardKpis,
  filterCounts,
  isStale,
  JOB_STATUSES,
  jobVisual,
  matchesFilter,
  matchesQuery,
  pickRerunSource,
  statusOf,
  statusVisual,
  succeededDurationMs,
  TERMINAL,
  workspaceStats,
  type SidebarFilter,
} from './status'
import type { Job } from './types'

/**
 * 状态读法与侧栏两条纯逻辑。
 *
 * `pickRerunSource` 的来源是 `crates/forge-client/src/ui/mod.rs` 的
 * `page_group_build_picks_newest_with_command_and_sends_csrf`——**期望行为一字未改**
 * （"最新且有 command"、失败的构建不跳过）。
 */
describe('statusOf', () => {
  it('status 优先，其次 childState，都没有 → unknown', () => {
    expect(statusOf({ id: 'a', status: 'running', childState: 'x' } as Job)).toBe('running')
    expect(statusOf({ id: 'a', childState: 'failed' } as Job)).toBe('failed')
    expect(statusOf({ id: 'a' } as Job)).toBe('unknown')
  })

  it('终态集合就是这四个（新增状态别忘同步，否则"疑似中断"会误报）', () => {
    expect([...TERMINAL].sort()).toEqual(['canceled', 'expired', 'failed', 'succeeded'])
  })
})

describe('isStale（疑似中断）', () => {
  const now = 1_000_000_000_000
  it('未到终态且最后事件超过 10 分钟', () => {
    expect(isStale({ id: 'a', status: 'running', lastEventAt: now - 600001 } as Job, now)).toBe(true)
    expect(isStale({ id: 'a', status: 'running', lastEventAt: now - 599999 } as Job, now)).toBe(false)
  })
  it('已到终态的一律不算（哪怕很旧）', () => {
    expect(isStale({ id: 'a', status: 'succeeded', lastEventAt: now - 10 * 86400_000 } as Job, now)).toBe(false)
  })
  it('没有 lastEventAt 不算（空值不是"很久没更新"）', () => {
    expect(isStale({ id: 'a', status: 'running' } as Job, now)).toBe(false)
  })

  it('🔴 只给 `lastEventAtMs`（= 详情接口的形状）也必须判得出来（B1 回归钉）', () => {
    // 详情接口返回的是 meta.json 原文，里面**只有 `lastEventAtMs`**，没有 `lastEventAt`
    // （实测 job_8_Fel_KN1CRn）。只读后者的后果是**详情页永远不显示「疑似中断」**：
    // 一个 12 小时没有事件的构建，侧栏写「疑似中断」、同屏详情头部还是「构建中」并在脉冲。
    expect(isStale({ id: 'a', status: 'running', lastEventAtMs: now - 12 * 3600_000 } as Job, now)).toBe(true)
    expect(isStale({ id: 'a', status: 'running', lastEventAtMs: now - 1000 } as Job, now)).toBe(false)
  })

  it('两个字段都在时以 `lastEventAtMs` 为准（它是原始接收时刻，`lastEventAt` 可能是 mtime 冒充的）', () => {
    // 构造一个"看起来刚更新"的 mtime 冒充值 + 一个真实的旧接收时刻 ⇒ 仍应判中断。
    const j = { id: 'a', status: 'running', lastEventAtMs: now - 20 * 60_000, lastEventAt: now - 1000 } as Job
    expect(isStale(j, now)).toBe(true)
  })
})

describe('pickRerunSource', () => {
  const jobs: Job[] = [
    { id: 'old', command: ['forge', 'run', 'a'], startedAt: 100 },
    { id: 'new', command: ['forge', 'run', 'b'], startedAt: 300 },
    // 提交阶段就失败的记录：没有 command —— rerun 会 409，不能选它
    { id: 'failed_submit', status: 'failed', startedAt: 400 },
    { id: 'failed_build', command: ['forge', 'run', 'c'], status: 'failed', startedAt: 200 },
  ]

  it('选「时间最新**且有 command**」的那条', () => {
    expect(pickRerunSource(jobs)?.id).toBe('new')
  })

  it('🔴 失败的构建**不跳过**——失败的命令也是用户想重试的那个', () => {
    expect(pickRerunSource([{ id: 'only', command: ['forge', 'run', 'x'], status: 'failed', startedAt: 1 }])?.id).toBe('only')
    expect(pickRerunSource([jobs[3]])?.id).toBe('failed_build')
  })

  it('没有带命令的记录 → null（按钮不出现，而不是点了报 409）', () => {
    expect(pickRerunSource([jobs[2]])).toBeNull()
    expect(pickRerunSource([])).toBeNull()
  })

  it('空 command 数组等同于没有 command', () => {
    expect(pickRerunSource([{ id: 'x', command: [], startedAt: 5 }])).toBeNull()
  })
})

/**
 * 状态 → 颜色/徽标（设计稿 §5.2）。
 *
 * 判据是「每个状态各自应该长什么样」，所以下面**逐状态列举**，不用循环跑一遍
 * ——循环断言的失败信息是"第 7 个不一样"，而这一层的错误是"排队中画成了黄色"
 * 这种**语义错位**，逐条写才知道错的是哪一条。
 */
describe('statusVisual：状态 → 视觉', () => {
  it('进行中的三种（running / syncing）是 ok 脉冲，文案按阶段区分', () => {
    const run = statusVisual('running')
    expect(run).toMatchObject({ tone: 'active', label: '构建中' })
    expect(run.dotClass).toContain('bg-ok')
    expect(run.dotClass).toContain('animate-pulse')
    expect(run.badgeClass).toContain('bg-ok-active')
    expect(run.badgeClass).toContain('text-ok-active-foreground')

    expect(statusVisual('syncing')).toMatchObject({ tone: 'active', label: '同步中' })
  })

  it('「提交中」与「同步中」「构建中」同一档：ok 脉冲（交接文档 §5.2 把它们列为一档）', () => {
    // 🔴 waiting/leased 曾经被分进"排队"档，那是**分档错**不是文案错：
    // 阶段条（D2/§5.1）把 Waiting/Leased 归到第一段"提交"，而 §5.2 明写
    // 「提交中 / 同步中 / 构建中」共用 ok + 脉冲。分错会造成三方矛盾：
    // 顶栏计数说"排队"、状态点画成灰的、详情页阶段条说"提交"。
    for (const s of ['waiting', 'leased']) {
      const v = statusVisual(s)
      expect(v, s).toMatchObject({ tone: 'active', label: '提交中', tag: null })
      expect(v.dotClass, s).toContain('bg-ok')
      expect(v.dotClass, s).toContain('animate-pulse')
      expect(v.badgeClass, s).toContain('text-ok-active-foreground')
    }
  })

  it('animate-pulse 只出现在 active 档（遍历全部 JOB_STATUSES 断言）', () => {
    for (const s of JOB_STATUSES) {
      const v = statusVisual(s)
      if (v.tone === 'active') {
        expect(v.dotClass, `${s} 作为 active 档必须有 animate-pulse`).toContain('animate-pulse')
      } else {
        expect(v.dotClass, `${s} 非 active 档绝不允许出现 animate-pulse`).not.toContain('animate-pulse')
      }
    }
  })

  it('排队族只剩三个：muted 点 + secondary 徽标，**不用黄**', () => {
    // 设计稿 §5.2 明写「排队中：muted-foreground / bg secondary · 边 border（不用黄）」
    // ——黄在这套语义里专属"需要注意"，排队是正常态。
    // 这三个对应阶段条的"排队"段（§5.1：Ready/Queued/Assigned）。
    for (const s of ['ready', 'queued', 'assigned']) {
      const v = statusVisual(s)
      expect(v, s).toMatchObject({ tone: 'queued', label: '排队中', tag: null })
      expect(v.dotClass, s).toContain('bg-muted-foreground')
      expect(v.badgeClass, s).toContain('bg-secondary')
      // 反向断言：整条 class 字符串里不许出现 warn 家族的 token
      expect(v.badgeClass, s).not.toContain('warn')
      expect(v.dotClass, s).not.toContain('warn')
    }
  })

  it('成功：ok 点 + ok/14 底 + ok 前景', () => {
    const v = statusVisual('succeeded')
    expect(v).toMatchObject({ tone: 'ok', label: '成功', tag: null })
    expect(v.dotClass).toContain('bg-ok')
    expect(v.dotClass).not.toContain('animate-pulse')
    expect(v.badgeClass).toContain('bg-ok/14')
    expect(v.badgeClass).toContain('text-ok')
  })

  it('失败：destructive 点 + destructive/10 底，行尾没有标签', () => {
    const v = statusVisual('failed')
    expect(v).toMatchObject({ tone: 'failed', label: '失败', tag: null })
    expect(v.dotClass).toContain('bg-destructive')
    expect(v.badgeClass).toContain('bg-destructive/10')
    expect(v.badgeClass).toContain('text-destructive')
  })

  it('提交失败（pending）：文案不同，且行尾多一个标签', () => {
    expect(statusVisual('failed', { pending: true })).toMatchObject({
      tone: 'failed',
      label: '提交失败',
      tag: '提交失败',
    })
  })

  it('🔴 已过期 ≠ 失败：同为失败族配色，但文案必须是「已过期」', () => {
    // 把"过期"说成"失败"会掩盖「runner/manager 掉线」与「编译报错」的区别，
    // 而这两件事用户该做的下一步完全不同。
    const v = statusVisual('expired')
    expect(v.tone).toBe('failed')
    expect(v.label).toBe('已过期')
    expect(v.label).not.toBe(statusVisual('failed').label)
  })

  it('已取消：点是 warn、徽标是中性底 + warn 前景（不是 warn 底）', () => {
    const v = statusVisual('canceled')
    expect(v).toMatchObject({ tone: 'canceled', label: '已取消' })
    expect(v.dotClass).toContain('bg-warn')
    expect(v.badgeClass).toContain('bg-secondary')
    expect(v.badgeClass).toContain('text-warn')
    expect(v.badgeClass).not.toContain('bg-warn-bg')
  })

  it('结果未知（uncertain）：warn 三件套，与「疑似中断」区分文案', () => {
    const v = statusVisual('uncertain')
    expect(v).toMatchObject({ tone: 'warn', label: '结果未知' })
    expect(v.badgeClass).toContain('bg-warn-bg')
    expect(v.label).not.toBe(statusVisual('running', { stale: true }).label)
  })

  it('无状态：既没有 status 也没有 childState', () => {
    expect(statusVisual('unknown')).toMatchObject({ tone: 'unknown', label: '无状态', tag: null })
  })

  it('正在提交（pending 且还没有状态）不是「无状态」，是「提交中」', () => {
    expect(statusVisual('unknown', { pending: true })).toMatchObject({ tone: 'active', label: '提交中' })
    expect(statusVisual('unknown', { pending: true }).dotClass).toContain('animate-pulse')
  })

  it('疑似中断覆盖任何未到终态的状态', () => {
    for (const s of ['running', 'syncing', 'queued', 'unknown']) {
      const v = statusVisual(s, { stale: true })
      expect(v, s).toMatchObject({ tone: 'warn', label: '疑似中断', tag: '疑似中断' })
      expect(v.badgeClass, s).toContain('bg-warn-bg')
      expect(v.badgeClass, s).toContain('border-warn-bd')
    }
  })

  it('🔴 stale 只覆盖「还没有结论」的状态 —— 有结论的一律不许被覆盖', () => {
    // ⚠️ 两份分类是**独立写出来的**，不是从实现里抄的：
    // 左边 = "这条构建还在跑或还在排队"，右边 = "已经有结论了"（manager 已经给过判断，
    // 再盖一层「疑似中断」就是用更笼统的文案冲掉更具体的结论）。
    //
    // 🔴 上一版这个用例只列了 TERMINAL 的四个字面量——**正好抄了实现的排除集合**——
    // 于是漏掉 `uncertain`，自家实现的那个 bug 全绿（`uncertain` 不在 TERMINAL 里，
    // 会被 stale 覆盖成「疑似中断」，与详情页阶段条判的"已结束"直接矛盾；
    // 本机历史里有 15 条这样的真实记录）。所以这里 12 个状态逐个点名，
    // 并用最后一条断言保证两份分类合起来**不重不漏**：新增状态时会当场红，
    // 逼着写的人给它归一次类。
    const IN_PROGRESS = ['waiting', 'leased', 'syncing', 'ready', 'queued', 'assigned', 'running']
    const CONCLUDED = ['succeeded', 'failed', 'expired', 'canceled', 'uncertain']

    for (const s of IN_PROGRESS) {
      expect(statusVisual(s, { stale: true }).label, `${s} 还没跑完，应被覆盖成疑似中断`).toBe('疑似中断')
    }
    for (const s of CONCLUDED) {
      expect(statusVisual(s, { stale: true }).label, `${s} 已经有结论，不许被 stale 覆盖`).not.toBe('疑似中断')
    }

    // 不重不漏：两份分类必须正好等于全部 12 个状态
    expect([...IN_PROGRESS, ...CONCLUDED].sort()).toEqual([...JOB_STATUSES].sort())
  })

  it('🔴 `uncertain` 超过 10 分钟没新事件，仍然是「结果未知」而不是「疑似中断」', () => {
    // 单列一条（而不是只靠上面那张表的循环）：这是**真实发生过的 bug**，
    // 列在表里失败信息是"第 7 个不一样"，单列一条才一眼知道错在哪。
    // 场景：manager 报了"结果未知"，之后自然不会再有任何新事件 ⇒ 必然超过 10 分钟。
    const j = { id: 'u', status: 'uncertain', lastEventAt: 1 } as Job
    expect(isStale(j, 1_000_000), '前置：isStale 对它返回 true（v1 语义，本轮不动）').toBe(true)
    expect(jobVisual(j, 1_000_000)).toMatchObject({ tone: 'warn', label: '结果未知' })
  })

  it('🔴 没列举过的状态：不静默归入任何一类（CLAUDE.md §117）', () => {
    const v = statusVisual('paused') // 服务端将来新增的状态
    expect(v.tone).toBe('unlisted')
    // 文案是**服务端原值**——用户看得见"来了个我们不认识的状态"，而不是被画成灰点混过去
    expect(v.label).toBe('paused')
    // 且它不会顶替任何已知状态的文案
    const knownLabels = JOB_STATUSES.map((s) => statusVisual(s).label)
    expect(knownLabels).not.toContain(v.label)
  })

  it('空字符串/undefined 这类空洞值也不会被说成某个已知状态', () => {
    expect(statusVisual('').tone).toBe('unlisted')
    expect(statusVisual('').label).toBe('未知状态')
  })
})

/**
 * 枚举完整性：`JOB_STATUSES` 是 `file_sink.rs::job_status_str()` 的手抄副本，
 * 那边加一个变体时这里**不会有任何东西报错**。这条断言把"漏抄"变成一个会响的失败
 * ——新增状态时它会红，而不是让界面静默显示英文原文。
 */
describe('JOB_STATUSES 与视觉表一一对应', () => {
  it('枚举里的每个状态都有专属视觉，没有一个是 unlisted', () => {
    const missing = JOB_STATUSES.filter((s) => statusVisual(s).tone === 'unlisted')
    expect(missing).toEqual([])
  })

  it('枚举里没有重复项', () => {
    expect(new Set(JOB_STATUSES).size).toBe(JOB_STATUSES.length)
  })

  it('枚举与本文件内的那份副本逐字一致（⚠️ 它**不**读 Rust 源码，见下）', () => {
    // 🔴 这条**只是跟本文件里另抄的一份列表比对**，不是跨文件读取——
    // 别把它读成"守住了 file_sink.rs 的 12 个字面量"。真要守那个，
    // 得去读 `crates/forge-client/src/ide/file_sink.rs`（本工程没有跨文件读源码的先例，
    // 而 `tsconfig.app.json` 故意不给 node 类型）。
    // 它的真实作用只有一个：**枚举里少一个 / 多一个 / 顺序变了，这条会红**。
    expect([...JOB_STATUSES]).toEqual([
      'waiting',
      'leased',
      'syncing',
      'ready',
      'queued',
      'assigned',
      'running',
      'succeeded',
      'failed',
      'expired',
      'canceled',
      'uncertain',
    ])
  })
})

describe('jobVisual：把 job 上的 pending / isStale 一并算上', () => {
  const now = 1_000_000_000_000

  it('普通 running job', () => {
    const j = { id: 'a', status: 'running', lastEventAt: now - 1000 } as Job
    expect(jobVisual(j, now)).toMatchObject({ status: 'running', tone: 'active', label: '构建中' })
  })

  it('最后事件超过 10 分钟 → 疑似中断', () => {
    const j = { id: 'a', status: 'running', lastEventAt: now - 600001 } as Job
    expect(jobVisual(j, now)).toMatchObject({ tone: 'warn', label: '疑似中断' })
  })

  it('pending 且提交失败 → 提交失败（不是 running 也不是 无状态）', () => {
    const j = { id: 'run_1', pending: true, status: 'failed' } as Job
    expect(jobVisual(j, now)).toMatchObject({ label: '提交失败', tag: '提交失败' })
  })

  it('pending 且还没有状态 → 提交中', () => {
    const j = { id: 'run_1', pending: true } as Job
    expect(jobVisual(j, now)).toMatchObject({ tone: 'active', label: '提交中' })
  })
})

/**
 * 顶栏计数的口径。
 *
 * 这一组的重点是**三个刻意排除**——正常状态都数得对是显然的，
 * 而"看起来在跑其实没有"的那些数错才是真正的缺陷（用户会以为还有活在建）。
 */
describe('countActive：顶栏「N 个构建进行中 · M 个排队」', () => {
  const now = 1_000_000_000_000
  /** 新鲜的：最后事件就在刚刚，不会被判成疑似中断。 */
  const fresh = (id: string, status: string): Job => ({ id, status, lastEventAt: now - 1000 })

  it('running / syncing 算进行中', () => {
    expect(countActive([fresh('a', 'running'), fresh('b', 'syncing')], now)).toEqual({ running: 2, queued: 0 })
  })

  it('🔴 顶栏计数的分档与 statusVisual 一致：waiting/leased 算「进行中」而不是「排队」', () => {
    // 这条与上面两条视觉断言是**同一件事在两个消费者上的体现**。它们必须一起改：
    // 只改视觉不改计数 ⇒ 顶栏写「0 个构建进行中 · 2 个排队」而状态点亮着 primary 脉冲。
    const jobs = ['waiting', 'leased'].map((s, i) => fresh(`w${i}`, s))
    expect(countActive(jobs, now)).toEqual({ running: 2, queued: 0 })
  })

  it('排队档只剩 ready/queued/assigned', () => {
    const jobs = ['ready', 'queued', 'assigned'].map((s, i) => fresh(`j${i}`, s))
    expect(countActive(jobs, now)).toEqual({ running: 0, queued: 3 })
  })

  it('终态一条都不算', () => {
    const jobs = ['succeeded', 'failed', 'expired', 'canceled'].map((s, i) => fresh(`j${i}`, s))
    expect(countActive(jobs, now)).toEqual({ running: 0, queued: 0 })
  })

  it('🔴 疑似中断不算「进行中」——最后事件超过 10 分钟的多半已经被 kill', () => {
    const stale: Job = { id: 's', status: 'running', lastEventAt: now - 600001 }
    expect(isStale(stale, now), '前置：这条确实该被判成疑似中断').toBe(true)
    expect(countActive([stale, fresh('live', 'running')], now)).toEqual({ running: 1, queued: 0 })
  })

  it('🔴 正在提交的（pending 且还没有状态）不算——它还没有 jobId，严格说还没进队列', () => {
    const submitting: Job = { id: 'run_1', pending: true, lastEventAt: now - 1000 }
    expect(countActive([submitting], now)).toEqual({ running: 0, queued: 0 })
  })

  it('结果未知 / 无状态都不算', () => {
    expect(countActive([fresh('a', 'uncertain'), { id: 'b' } as Job], now)).toEqual({ running: 0, queued: 0 })
  })

  it('空列表 ⇒ 0 / 0（不是不显示）', () => {
    expect(countActive([], now)).toEqual({ running: 0, queued: 0 })
  })

  it('混在一起时各归各的', () => {
    const jobs = [fresh('1', 'running'), fresh('2', 'queued'), fresh('3', 'succeeded'), fresh('4', 'syncing'), fresh('5', 'assigned')]
    expect(countActive(jobs, now)).toEqual({ running: 2, queued: 2 })
  })
})

/**
 * 总览页的派生量。
 *
 * 这一层的缺陷形态是**数字看起来合理但与事实不符**——「今日 12」里混进了昨天的、
 * 「成功率 0%」其实是"今天还没有终态构建"、「平均耗时」被一次失败构建拉偏。
 * 三条都不是崩溃，页面上也看不出异常，所以逐条钉住。
 */
describe('activeJobs / dashboardKpis', () => {
  // 固定一个"现在"：2026-09-11 15:00 本地时间。所有用例都以它为基准构造时刻，
  // 不依赖跑测试的机器现在几点（否则同一条断言白天过、凌晨挂）。
  const now = new Date(2026, 8, 11, 15, 0, 0).getTime()
  const todayAt = (h: number) => new Date(2026, 8, 11, h, 0, 0).getTime()
  const yesterdayAt = (h: number) => new Date(2026, 8, 10, h, 0, 0).getTime()

  const job = (over: Partial<Job> & { id: string }): Job => ({ lastEventAt: now - 1000, ...over })

  it('activeJobs 与 countActive 是同一个判定（拆成两个函数不许各写一遍）', () => {
    const jobs = [job({ id: '1', status: 'running' }), job({ id: '2', status: 'queued' }), job({ id: '3', status: 'succeeded' })]
    const a = activeJobs(jobs, now)
    expect(a.running.map((j) => j.id)).toEqual(['1'])
    expect(a.queued.map((j) => j.id)).toEqual(['2'])
    expect(countActive(jobs, now)).toEqual({ running: a.running.length, queued: a.queued.length })
  })

  it('「今日」按本地时区自然日：今天 00:00 之后的算，昨天的不算', () => {
    const jobs = [
      job({ id: 'edge_today', startedAt: todayAt(0), status: 'succeeded' }),
      job({ id: 'edge_yesterday', startedAt: yesterdayAt(23), status: 'succeeded' }),
      job({ id: 'yesterday', startedAt: yesterdayAt(9), status: 'failed' }),
    ]
    const k = dashboardKpis(jobs, now)
    expect(k.todayBuilds, '只有 00:00 那条算今天').toBe(1)
  })

  it('没有 startedAt 的不算今日（空值不是"今天早上"）', () => {
    expect(dashboardKpis([job({ id: 'x', status: 'succeeded' })], now).todayBuilds).toBe(0)
  })

  it('今日工作目录去重', () => {
    const jobs = [
      job({ id: '1', startedAt: todayAt(9), cwd: '/ws/a', status: 'succeeded' }),
      job({ id: '2', startedAt: todayAt(10), cwd: '/ws/a', status: 'failed' }),
      job({ id: '3', startedAt: todayAt(11), cwd: '/ws/b', status: 'running' }),
    ]
    expect(dashboardKpis(jobs, now).todayCwds).toBe(2)
  })

  it('🔴 今日成功率的分母只算终态：进行中的构建不能被算成失败', () => {
    const jobs = [
      job({ id: '1', startedAt: todayAt(9), status: 'succeeded' }),
      job({ id: '2', startedAt: todayAt(10), status: 'running' }),
      job({ id: '3', startedAt: todayAt(11), status: 'queued' }),
    ]
    const k = dashboardKpis(jobs, now)
    expect(k.todayTerminal).toBe(1)
    expect(k.todaySuccessRate).toBe(1) // 不是 1/3
  })

  it('🔴 今天还没有终态构建 ⇒ 成功率是 null，不是 0', () => {
    // 0 会被读成"今天全挂了"，而事实是"还不知道"。
    const k = dashboardKpis([job({ id: '1', startedAt: todayAt(9), status: 'running' })], now)
    expect(k.todaySuccessRate).toBeNull()
    expect(k.todaySuccessRate, 'null 和 0 必须能区分开').not.toBe(0)
  })

  it('🔴 平均耗时只算 succeeded 的 finishedAt − startedAt（失败的不算进去）', () => {
    const jobs = [
      job({ id: 'ok1', startedAt: 1000, finishedAt: 3000, status: 'succeeded' }), // 2000ms
      job({ id: 'ok2', startedAt: 1000, finishedAt: 5000, status: 'succeeded' }), // 4000ms
      job({ id: 'bad', startedAt: 1000, finishedAt: 3_600_000, status: 'failed' }), // 会把均值拉到 1 小时
    ]
    const k = dashboardKpis(jobs, now)
    expect(k.avgSamples).toBe(2)
    expect(k.avgDurationMs).toBe(3000)
  })

  it('时间戳缺失或倒挂的样本不进平均值（不拿 0 当"已结束"）', () => {
    const jobs = [
      job({ id: 'noFinish', startedAt: 1000, status: 'succeeded' }),
      job({ id: 'noStart', finishedAt: 2000, status: 'succeeded' }),
      job({ id: 'backwards', startedAt: 5000, finishedAt: 1000, status: 'succeeded' }),
      job({ id: 'ok', startedAt: 1000, finishedAt: 2000, status: 'succeeded' }),
    ]
    const k = dashboardKpis(jobs, now)
    expect(k.avgSamples).toBe(1)
    expect(k.avgDurationMs).toBe(1000)
  })

  it('没有任何成功样本 ⇒ 平均耗时 null（不是 0 秒）', () => {
    expect(dashboardKpis([job({ id: 'f', startedAt: 1, finishedAt: 2, status: 'failed' })], now).avgDurationMs).toBeNull()
  })

  it('进行中的文案去重（三条 running 不显示成「构建中 · 构建中 · 构建中」）', () => {
    const jobs = [job({ id: '1', status: 'running' }), job({ id: '2', status: 'running' }), job({ id: '3', status: 'queued' })]
    const k = dashboardKpis(jobs, now)
    expect(k.active).toBe(3)
    expect(k.activeLabels).toBe('构建中 · 排队中')
  })

  it('没有进行中的构建 ⇒ 文案是「—」，不是空串', () => {
    expect(dashboardKpis([job({ id: '1', status: 'succeeded' })], now).activeLabels).toBe('—')
    expect(dashboardKpis([], now).activeLabels).toBe('—')
  })

  it('空列表全 0/全 null，不抛', () => {
    expect(dashboardKpis([], now)).toEqual({
      active: 0,
      activeLabels: '—',
      todayBuilds: 0,
      todayCwds: 0,
      todaySucceeded: 0,
      todayTerminal: 0,
      todaySuccessRate: null,
      avgDurationMs: null,
      avgSamples: 0,
    })
  })

  it('疑似中断的构建不进「进行中」计数，也不进文案', () => {
    const jobs = [job({ id: 'stale', status: 'running', lastEventAt: now - 600001 })]
    const k = dashboardKpis(jobs, now)
    expect(k.active).toBe(0)
    expect(k.activeLabels).toBe('—')
    // ⚠️ 但它仍在「最近构建」表里（那里用的是全量列表）——这是有意的：
    // 卡片说"没有正在跑的"，表里却有一条 running，用户得能看见它卡住了。
    expect(jobs.length).toBe(1)
  })
})

/**
 * `stale` 字段（2026-09-11 审阅 F2 补的 API 缺口）。
 *
 * 起因：侧栏原来靠 `jobVisual(…).label === '疑似中断'` 判断要不要显示徽标 ——
 * **拿文案当布尔**。改一次文案（哪怕只是措辞）就会让徽标静默消失，
 * 而界面看起来只是"这次没显示"，没有任何东西会报错。
 */
describe('StatusVisual.stale：判据是字段，不是文案', () => {
  it('stale 为真时字段为 true，否则 false', () => {
    expect(statusVisual('running', { stale: true }).stale).toBe(true)
    expect(statusVisual('running').stale).toBe(false)
    expect(statusVisual('succeeded').stale).toBe(false)
  })

  it('🔴 `uncertain` 不因超时被判成 stale（与详情页阶段条的口径一致）', () => {
    expect(statusVisual('uncertain', { stale: true }).stale).toBe(false)
    expect(statusVisual('uncertain', { stale: true }).label).toBe('结果未知')
  })

  it('🔴 字段与「疑似中断」这条视觉一一对应 —— 它不是摆设', () => {
    // 覆盖全部 12 个状态 + 一个枚举外的值，×{stale 开, 关}：
    // 任何一条分支忘了同步这个字段，这里就会红。
    for (const s of [...JOB_STATUSES, 'paused', '']) {
      for (const f of [false, true]) {
        const v = statusVisual(s, { stale: f })
        expect(v.stale, `${s} / stale=${f}`).toBe(v.label === '疑似中断')
      }
    }
  })

  it('jobVisual 也带上这个字段（侧栏用的就是它）', () => {
    const now = 1_000_000_000_000
    const staleJob = { id: 'x', status: 'running', lastEventAt: now - 600001 } as Job
    expect(jobVisual(staleJob, now).stale).toBe(true)
    expect(jobVisual({ id: 'y', status: 'running', lastEventAt: now - 1000 } as Job, now).stale).toBe(false)
  })
})

/**
 * 侧栏的筛选 / 搜索 / 工作目录卡统计（阶段 2F）。
 *
 * 这一层的缺陷形态是「看起来对但口径错」：成功率把没跑完的算进分母、
 * 趋势条与成功率取自**不同的两批**、平均耗时被一次失败构建拉偏。
 * 三种都不会崩、也不会报错，只会让同一张卡上的两个数字互相矛盾。
 */
describe('matchesFilter / matchesQuery（侧栏筛选与搜索）', () => {
  const now = 1_000_000_000_000
  const fresh = (over: Partial<Job> & { id: string }): Job => ({ lastEventAt: now - 1000, ...over })

  it('四个筛选各自命中哪些（用真实的 12 个状态点名，不写范围）', () => {
    const st = (s: string) => fresh({ id: s, status: s })
    const hit = (f: SidebarFilter) => [...JOB_STATUSES].filter((s) => matchesFilter(st(s), f, now)).sort()

    expect(hit('all'), '「全部」不许漏任何状态').toEqual([...JOB_STATUSES].sort())
    // 「进行中」= 阶段条里跑着/排队的那两档（提交中/同步中/构建中 + 排队中）
    expect(hit('running')).toEqual(['assigned', 'leased', 'queued', 'ready', 'running', 'syncing', 'waiting'])
    // 「失败」= 失败族 + 疑似中断
    expect(hit('failed')).toEqual(['expired', 'failed'])
    expect(hit('succeeded')).toEqual(['succeeded'])
  })

  it('🔴 已取消 / 结果未知**只出现在「全部」**（设计稿四个 chip 没有它们的位置）', () => {
    // 把取消算进"失败"会让失败数虚高；算进"成功"更不对。这是有意的，不是漏了。
    const c = fresh({ id: 'c', status: 'canceled' })
    const u = fresh({ id: 'u', status: 'uncertain' })
    for (const f of ['running', 'failed', 'succeeded'] as SidebarFilter[]) {
      expect(matchesFilter(c, f, now), `canceled / ${f}`).toBe(false)
      expect(matchesFilter(u, f, now), `uncertain / ${f}`).toBe(false)
    }
    expect(matchesFilter(c, 'all', now)).toBe(true)
  })

  it('🔴 疑似中断落进「失败」而不是「进行中」', () => {
    const stale = fresh({ id: 's', status: 'running', lastEventAt: now - 600_001 })
    expect(matchesFilter(stale, 'running', now)).toBe(false)
    expect(matchesFilter(stale, 'failed', now)).toBe(true)
  })

  it('搜索匹配 命令 / 目录 / id / 项目，大小写不敏感；空串一律命中', () => {
    const j = fresh({ id: 'job_AbC', project: 'acme-app', cwd: '/ws/Demo', command: ['forge', 'run', './gradlew', 'assemble'] })
    expect(matchesQuery(j, '')).toBe(true)
    expect(matchesQuery(j, '   '), '只有空白等于没搜').toBe(true)
    expect(matchesQuery(j, 'gradlew')).toBe(true)
    expect(matchesQuery(j, 'acme-app')).toBe(true)
    expect(matchesQuery(j, 'job_abc')).toBe(true)
    expect(matchesQuery(j, '/ws/demo')).toBe(true)
    expect(matchesQuery(j, '不存在的词')).toBe(false)
  })

  it('chip 计数：四个数各自独立，all 等于总数', () => {
    const jobs = [
      fresh({ id: '1', status: 'running' }),
      fresh({ id: '2', status: 'not-a-status' }), // 枚举外，只进「全部」
      fresh({ id: '3', status: 'succeeded' }),
      fresh({ id: '4', status: 'failed' }),
    ]
    expect(filterCounts(jobs, now)).toEqual({ all: 4, running: 1, failed: 1, succeeded: 1 })
  })
})

describe('workspaceStats（工作目录卡的趋势条 / 成功率 / 平均耗时）', () => {
  const job = (over: Partial<Job> & { id: string }): Job => ({ ...over })

  it('🔴 趋势条与成功率取自**同一批**（最近 10 次已有结论的构建）', () => {
    // 12 次成功 + 1 次失败（最新）：截断到 10 之后，"那一批"里只有失败那一条是最新的…
    // 这条用例的重点是**两个输出必须自洽**：trend 里 ok 的个数 ÷ trend 长度 === successRate。
    const jobs: Job[] = [
      job({ id: 'f', status: 'failed', startedAt: 1000 }),
      ...Array.from({ length: 12 }, (_, i) => job({ id: `s${i}`, status: 'succeeded', startedAt: 900 - i })),
    ]
    const w = workspaceStats(jobs)
    expect(w.trend.length, '最多 10 格').toBe(10)
    const okCells = w.trend.filter((c) => c === 'ok').length
    expect(w.successRate).toBe(okCells / w.trend.length)
    expect(w.concluded).toBe(10)
  })

  it('只统计**已有结论**的状态，进行中的不进分母', () => {
    const jobs: Job[] = [
      job({ id: 'ok', status: 'succeeded', startedAt: 5 }),
      job({ id: 'run', status: 'running', startedAt: 4 }),
      job({ id: 'q', status: 'queued', startedAt: 3 }),
    ]
    const w = workspaceStats(jobs)
    expect(w.concluded, '进行中的不算').toBe(1)
    expect(w.successRate).toBe(1)
  })

  it('趋势条颜色：成功绿 / 失败与过期红 / 取消与结果未知黄', () => {
    const jobs: Job[] = [
      job({ id: 'a', status: 'succeeded', startedAt: 5 }),
      job({ id: 'b', status: 'failed', startedAt: 4 }),
      job({ id: 'c', status: 'expired', startedAt: 3 }),
      job({ id: 'd', status: 'canceled', startedAt: 2 }),
      job({ id: 'e', status: 'uncertain', startedAt: 1 }),
    ]
    expect(workspaceStats(jobs).trend).toEqual(['ok', 'failed', 'failed', 'warn', 'warn'])
  })

  it('趋势条新的在前（输入顺序被打乱也要按 startedAt 倒序）', () => {
    const jobs: Job[] = [
      job({ id: 'old', status: 'failed', startedAt: 1 }),
      job({ id: 'new', status: 'succeeded', startedAt: 9 }),
    ]
    expect(workspaceStats(jobs).trend).toEqual(['ok', 'failed'])
  })

  it('🔴 一条结论都没有 ⇒ 成功率是 null（不是 0，0 会被读成"全挂了"）', () => {
    expect(workspaceStats([job({ id: 'r', status: 'running', startedAt: 1 })]).successRate).toBeNull()
    expect(workspaceStats([]).successRate).toBeNull()
  })

  it('🔴 平均耗时只算成功构建（失败的那次不计入）', () => {
    const jobs: Job[] = [
      job({ id: 'ok1', status: 'succeeded', startedAt: 1000, finishedAt: 3000 }), // 2000ms
      job({ id: 'ok2', status: 'succeeded', startedAt: 1000, finishedAt: 5000 }), // 4000ms
      job({ id: 'bad', status: 'failed', startedAt: 1000, finishedAt: 3_600_000 }),
    ]
    const w = workspaceStats(jobs)
    expect(w.avgSamples).toBe(2)
    expect(w.avgDurationMs).toBe(3000)
  })

  it('时间戳缺失/倒挂的样本不进平均（不拿 0 当"已结束"）', () => {
    const jobs: Job[] = [
      job({ id: 'noFinish', status: 'succeeded', startedAt: 1000 }),
      job({ id: 'backwards', status: 'succeeded', startedAt: 5000, finishedAt: 1000 }),
      job({ id: 'ok', status: 'succeeded', startedAt: 1000, finishedAt: 2000 }),
    ]
    const w = workspaceStats(jobs)
    expect(w.avgSamples).toBe(1)
    expect(w.avgDurationMs).toBe(1000)
  })

  it('succeededDurationMs 是总览 KPI 与侧栏共用的那一份口径', () => {
    expect(succeededDurationMs(job({ id: 'x', status: 'succeeded', startedAt: 10, finishedAt: 30 }))).toBe(20)
    expect(succeededDurationMs(job({ id: 'y', status: 'failed', startedAt: 10, finishedAt: 30 }))).toBeNull()
    expect(succeededDurationMs(job({ id: 'z', status: 'succeeded', startedAt: 10 }))).toBeNull()
  })
})

/**
 * 「已有结论」这个集合本身（`CONCLUDED_STATUSES`）。
 *
 * 它现在是**显式列表**（不再是 `[...TERMINAL, 'uncertain']`），为的是"哪几个算有结论"
 * 变成一份能被人读到、能被测试钉住的清单。代价是可能与 `TERMINAL` 漂移——
 * 下面那条子集断言就是为此：谁往 `TERMINAL` 里加状态，它会红，逼人回来回答
 * "它算不算有结论"（而不是让它悄悄从趋势条和成功率里消失）。
 */
describe('CONCLUDED_STATUSES', () => {
  it('就是那五个字面量，不多不少', () => {
    expect([...CONCLUDED_STATUSES].sort()).toEqual(['canceled', 'expired', 'failed', 'succeeded', 'uncertain'])
  })

  it('🔴 `TERMINAL` 必须是它的子集（往 TERMINAL 加状态时这条会红）', () => {
    for (const s of TERMINAL) {
      expect(CONCLUDED_STATUSES.has(s), `${s} 在 TERMINAL 里，却不算"已有结论"？`).toBe(true)
    }
    expect(CONCLUDED_STATUSES.has('uncertain'), '它比 TERMINAL 多的那一个').toBe(true)
    expect(TERMINAL.has('uncertain'), 'TERMINAL 里不许有它（v1 isStale 共用，动了会改旧行为）').toBe(false)
  })

  it('🔴 趋势条的判定与配色共用这张表：有结论的都有格子，没结论的一个都没有', () => {
    // 逐个状态跑一遍 workspaceStats：有结论 ⇒ 一定产出 1 格；没结论 ⇒ 一格都不产出。
    // 这条挡的是"判定用了 A 表、配色用了 B 表"这类分叉（两边各改一处就漂了）。
    for (const s of JOB_STATUSES) {
      const w = workspaceStats([{ id: 'x', status: s, startedAt: 1 } as Job])
      const shouldHaveCell = CONCLUDED_STATUSES.has(s)
      expect(w.trend.length, `${s} 的趋势格数`).toBe(shouldHaveCell ? 1 : 0)
      expect(w.successRate == null, `${s} 是否进成功率分母`).toBe(!shouldHaveCell)
    }
  })
})

describe('pickRerunSource 跳过前端乐观插入的行', () => {
  it('🔴 乐观行即使最新、且带 command，也不能被选为重跑源（它的 id 是本地临时的）', () => {
    const now = 1_000_000
    const jobs: Job[] = [
      { id: 'local_1', optimistic: true, command: ['./gradlew', 'assemble'], startedAt: now, lastEventAt: now },
      { id: 'job_real', command: ['./gradlew', 'assemble'], startedAt: now - 1000, lastEventAt: now - 1000 },
    ]
    expect(pickRerunSource(jobs)?.id, '要选真实的那条').toBe('job_real')
  })

  it('只有乐观行 ⇒ null（按钮走"不可用"分支，而不是点了 404）', () => {
    const j: Job = { id: 'local_1', optimistic: true, command: ['./gradlew', 'a'], startedAt: 5 }
    expect(pickRerunSource([j])).toBeNull()
  })
})
