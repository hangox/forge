import { describe, expect, it } from 'vitest'
import {
  JOB_STATUS_STAGE,
  JOB_STATUS_VALUES,
  STAGE_ORDER,
  STAGE_SEGMENT_LABEL,
  STAGE_TERMINAL,
  stageBar,
  stageBoundaries,
  stageMembershipOf,
  stageTimings,
  type JobStatusValue,
} from './stages'
import { TERMINAL } from './status'
import type { Envelope } from './types'

/**
 * 阶段切分的单测。判据分三类，缺一类都不成立：
 * ① **枚举完整性**：12 个状态一个不少、表外字符串走显式「未知」；
 * ② **边界推导**：每个段的起止都指得回一条具体事件（含"取不到就是 null"）；
 * ③ **反例**：§117 那类"表外的第三类值不许被静默归进某一段"。
 */

let seq = 0
function env(recvAtMs: number, event: Envelope['event']): Envelope {
  seq += 1
  return { localSeq: seq, recvAtMs, invocationId: 'sess_test', event }
}

/** 一条走完全流程的记录：提交 → 同步 → 排队 → 构建 → 产物。 */
function happyPath(): Envelope[] {
  return [
    env(1000, { event: 'session_started' }),
    env(1010, { event: 'context', project: 'demo' }),
    env(1020, { event: 'job_submitted', jobId: 'job_x', status: 'waiting' }),
    env(1100, { event: 'status', jobId: 'job_x', jobStatus: 'syncing' }),
    env(1500, { event: 'sync_progress', phase: 'transferring', bytesSent: 1, bytesTotal: 2 }),
    env(3000, { event: 'sync_completed', mode: 'incremental', files: 4, bytes: 100, durationMs: 1900 }),
    env(3050, { event: 'status', jobId: 'job_x', jobStatus: 'queued' }),
    env(4000, { event: 'status', jobId: 'job_x', jobStatus: 'running' }),
    env(20000, { event: 'artifact_started', index: 0, name: 'a.apk', size: 10 }),
    env(22000, { event: 'artifact_completed', index: 0, name: 'a.apk', bytesTransferred: 10 }),
    env(22100, { event: 'completed', jobId: 'job_x', jobStatus: 'succeeded', exitCode: 0 }),
    env(22200, { event: 'status', jobId: 'job_x', jobStatus: 'succeeded' }),
  ]
}

describe('状态 → 段的映射：穷尽 + 显式未知', () => {
  it('12 个状态逐个列举，一个不少', () => {
    expect(Object.keys(JOB_STATUS_STAGE).sort()).toEqual([...JOB_STATUS_VALUES].sort())
    expect(JOB_STATUS_VALUES).toHaveLength(12)
  })

  it('🔴 每个状态都能查到归属，且归属是五段之一或 terminal', () => {
    for (const s of JOB_STATUS_VALUES) {
      const at = stageMembershipOf(s)
      expect(at, `${s} 应当有归属`).not.toBeNull()
      expect(STAGE_ORDER.includes(at as never) || at === 'terminal').toBe(true)
    }
  })

  it('归属默认值照 13 号 §5.1：Waiting/Leased→提交、Syncing→同步、Ready/Queued/Assigned→排队、Running→构建', () => {
    expect(stageMembershipOf('waiting')).toBe('submit')
    expect(stageMembershipOf('leased')).toBe('submit')
    expect(stageMembershipOf('syncing')).toBe('sync')
    expect(stageMembershipOf('ready')).toBe('queue')
    expect(stageMembershipOf('queued')).toBe('queue')
    expect(stageMembershipOf('assigned')).toBe('queue')
    expect(stageMembershipOf('running')).toBe('build')
    for (const s of ['succeeded', 'failed', 'expired', 'canceled', 'uncertain']) {
      expect(stageMembershipOf(s)).toBe('terminal')
    }
  })

  it('🔴 表外字符串 → null（不是某一段，也不是 terminal）；null/undefined 同样 null', () => {
    expect(stageMembershipOf('zombie')).toBeNull()
    expect(stageMembershipOf('')).toBeNull()
    expect(stageMembershipOf(null)).toBeNull()
    expect(stageMembershipOf(undefined)).toBeNull()
    // 形态相近但不是合法值：大小写、驼峰（协议是 snake_case）
    expect(stageMembershipOf('Running')).toBeNull()
    expect(stageMembershipOf('image-build')).toBeNull()
  })

  it('⚠️ STAGE_TERMINAL 与 lib/status.ts 的 TERMINAL 不是同一个集合：uncertain 只在前者里', () => {
    // 前者回答"这段经历结束了吗"（含 uncertain）；后者回答"还能不能推断它卡住了"（不含）。
    // 合并成一个会让其中一边回答错——这条断言就是防止有人"顺手去重"。
    //
    // 🔴 **必须真的导入 `./status` 再断**（reviewer F1）：只拿 STAGE_TERMINAL 跟自己比
    // （比如断言它的成员列表）**没有任何跨文件判别力**——有人把 status.ts 的 TERMINAL 改成
    // 含 uncertain 时，那种写法照样全绿，而两个口径已经打架了。
    expect(TERMINAL.has('uncertain'), 'status.ts 的 TERMINAL 不该含 uncertain（分界线就在这一个值）').toBe(false)
    expect(STAGE_TERMINAL.has('uncertain')).toBe(true)
    // 除 uncertain 之外必须**逐值一致**：否则两处会各自漂移，而"差一个值"看起来总是像笔误。
    expect([...STAGE_TERMINAL].filter((s) => !TERMINAL.has(s))).toEqual(['uncertain'])
    // `TERMINAL` 是 `Set<string>`（它不认 `JobStatusValue` 这个类型），这里显式收窄。
    expect([...TERMINAL].filter((s) => !STAGE_TERMINAL.has(s as JobStatusValue))).toEqual([])
    expect([...STAGE_TERMINAL].sort()).toEqual(['canceled', 'expired', 'failed', 'succeeded', 'uncertain'])
  })

  it('耗时条文案从步骤条文案派生（只有产物段不同）', () => {
    expect(STAGE_SEGMENT_LABEL.artifact).toBe('拉产物')
    expect(STAGE_SEGMENT_LABEL.submit).toBe('提交')
    expect(STAGE_SEGMENT_LABEL.build).toBe('构建')
  })
})

describe('边界推导：每个数字都指得回一条事件', () => {
  it('完整流程：六个边界各自落在预期的那条事件上', () => {
    const b = stageBoundaries(happyPath())
    expect(b.submitStart).toBe(1020) // job_submitted
    expect(b.syncStart).toBe(1100) // status syncing（早于第一条 sync_progress）
    expect(b.syncEnd).toBe(3000) // sync_completed
    expect(b.buildStart).toBe(4000) // status running
    expect(b.buildEnd).toBe(20000) // 流里最先出现的 artifact_started
    expect(b.artifactStart).toBe(20000)
    expect(b.artifactEnd).toBe(22000)
    expect(b.streamEnd).toBe(22200)
  })

  it('🔴 「拉产物」段耗时 = artifact_started → artifact_completed 的 recvAtMs 差', () => {
    const t = stageTimings(happyPath(), { nowMs: 99999, terminal: true })
    const artifact = t.find((x) => x.key === 'artifact')!
    expect(artifact.startMs).toBe(20000)
    expect(artifact.endMs).toBe(22000)
    expect(artifact.durationMs).toBe(2000)
  })

  it('五段耗时逐条正确；各段相加不超过首尾时刻之差（缺口是"哪一段都不属于"的时间）', () => {
    const t = stageTimings(happyPath(), { nowMs: 99999, terminal: true })
    expect(t.map((x) => x.durationMs)).toEqual([80, 1900, 1000, 16000, 2000])
    const sum = t.reduce((a, x) => a + (x.durationMs ?? 0), 0)
    expect(sum).toBeLessThanOrEqual(22200 - 1020)
    // 🔴 产物段**不许**吃到流末：它必须停在最后一条 artifact_completed（22000），
    // 把 completed/末尾 status 那 200ms 算进"拉产物"是错的。
    expect(t.find((x) => x.key === 'artifact')!.endMs).toBe(22000)
  })

  it('没有 job_submitted 时退到 session_started；一条信封都没有时全部为 null', () => {
    const b = stageBoundaries([env(500, { event: 'session_started' }), env(600, { event: 'context' })])
    expect(b.submitStart).toBe(500)
    const empty = stageBoundaries([])
    expect(empty.submitStart).toBeNull()
    expect(empty.streamEnd).toBeNull()
  })

  it('没有 sync_completed 时，同步结束退到 syncing 之后第一条已知状态', () => {
    const envs = [
      env(100, { event: 'job_submitted', jobId: 'j' }),
      env(200, { event: 'status', jobStatus: 'syncing' }),
      env(900, { event: 'status', jobStatus: 'assigned' }),
    ]
    expect(stageBoundaries(envs).syncEnd).toBe(900)
  })

  it('🔴 构建结束取「流里最先出现」的那条：completed 早于 artifact_started 时，构建段停在 completed', () => {
    // 真实记录（163 次）里全是 artifact_started 在前，但协议不保证顺序 ⇒ 两种都要有覆盖。
    // 若实现写成"按固定优先级挑 artifact_started"，这条会算出构建段被拉长到 artifact 之后。
    const envs = [
      env(100, { event: 'job_submitted', jobId: 'j' }),
      env(200, { event: 'status', jobStatus: 'running' }),
      env(5000, { event: 'completed', jobStatus: 'succeeded', exitCode: 0 }),
      env(5300, { event: 'artifact_started', index: 0 }),
      env(5500, { event: 'artifact_completed', index: 0 }),
    ]
    const b = stageBoundaries(envs)
    expect(b.buildEnd, '构建段的终点必须是流里最先出现的那个').toBe(5000)
    const t = stageTimings(envs, { nowMs: 9999, terminal: true })
    expect(t.find((x) => x.key === 'build')!.durationMs).toBe(4800)
    expect(t.find((x) => x.key === 'artifact')!.durationMs).toBe(200)
  })

  it('没有 artifact_started 时，产物段起点退到最后一条 artifact_completed（时长为 0，不是 null）', () => {
    const envs = [env(100, { event: 'job_submitted', jobId: 'j' }), env(3000, { event: 'artifact_completed', index: 0 })]
    const t = stageTimings(envs, { nowMs: 5000, terminal: false })
    const artifact = t.find((x) => x.key === 'artifact')!
    expect(artifact.startMs).toBe(3000)
    expect(artifact.durationMs).toBe(0)
  })

  it('一段都没发生过的段 ⇒ durationMs 为 null（不用 0 冒充「没发生」）', () => {
    const envs = [env(100, { event: 'job_submitted', jobId: 'j' }), env(200, { event: 'error', stage: 'submit', code: 'BAD_TOKEN' })]
    const t = stageTimings(envs, { nowMs: 5000, terminal: true })
    expect(t.find((x) => x.key === 'sync')!.durationMs).toBeNull()
    expect(t.find((x) => x.key === 'queue')!.durationMs).toBeNull()
    expect(t.find((x) => x.key === 'build')!.durationMs).toBeNull()
    expect(t.find((x) => x.key === 'artifact')!.durationMs).toBeNull()
    // 提交段仍然是可得的：从 job_submitted 到流末
    expect(t.find((x) => x.key === 'submit')!.durationMs).toBe(100)
  })

  it('未终态时最后一段以 nowMs 收尾（进行中的段每秒走字）', () => {
    // 截到 status running 为止：构建段是最后一段、还没有终点事件 ⇒ 只能以 now 收尾。
    const live = happyPath().slice(0, 8)
    const at10s = stageTimings(live, { nowMs: 30000, terminal: false }).find((x) => x.key === 'build')!
    const at12s = stageTimings(live, { nowMs: 32000, terminal: false }).find((x) => x.key === 'build')!
    expect(at10s.durationMs).toBe(26000)
    expect(at12s.durationMs).toBe(28000)
  })

  it('终态时最后一段以流末收尾，不受 nowMs 影响（刷新页面不会越看越长）', () => {
    const a = stageTimings(happyPath(), { nowMs: 99999, terminal: true }).find((x) => x.key === 'artifact')!
    const b = stageTimings(happyPath(), { nowMs: 888888, terminal: true }).find((x) => x.key === 'artifact')!
    expect(a.durationMs).toBe(2000)
    expect(b.durationMs).toBe(2000)
  })
})

describe('阶段条：停在哪一段、什么状态', () => {
  it('成功：五段全 done，无 failedAt、无 current', () => {
    const bar = stageBar({ envelopes: happyPath(), status: 'succeeded', nowMs: 99999 })
    expect(bar.steps.map((s) => s.state)).toEqual(['done', 'done', 'done', 'done', 'done'])
    expect(bar.failedAt).toBeNull()
    expect(bar.current).toBeNull()
    expect(bar.unknownStatus).toBe(false)
  })

  it('进行中（running）：前三段 done、构建段 current、产物段 pending', () => {
    const bar = stageBar({ envelopes: happyPath(), status: 'running', nowMs: 25000 })
    expect(bar.steps.map((s) => s.state)).toEqual(['done', 'done', 'done', 'current', 'pending'])
    expect(bar.current).toBe('build')
  })

  it('排队中：current 是排队段（同步已完成、构建未开始）', () => {
    const bar = stageBar({ envelopes: happyPath(), status: 'queued', nowMs: 3500 })
    expect(bar.steps.map((s) => s.state)).toEqual(['done', 'done', 'current', 'pending', 'pending'])
    expect(bar.current).toBe('queue')
  })

  it('🔴 失败：停在「最后一段已经开始」的那一段，不是最后一段也不是第一段', () => {
    const envs = [
      env(100, { event: 'job_submitted', jobId: 'j' }),
      env(200, { event: 'status', jobStatus: 'syncing' }),
      env(900, { event: 'sync_completed', mode: 'incremental' }),
      env(1000, { event: 'status', jobStatus: 'running' }),
      env(5000, { event: 'error', stage: 'build', code: 'GRADLE_TASK_FAILED' }),
      env(5100, { event: 'completed', jobStatus: 'failed', exitCode: 1 }),
      env(5200, { event: 'status', jobStatus: 'failed' }),
    ]
    const bar = stageBar({ envelopes: envs, status: 'failed', nowMs: 99999 })
    expect(bar.failedAt).toBe('build')
    expect(bar.steps.map((s) => s.state)).toEqual(['done', 'done', 'done', 'failed', 'pending'])
  })

  it('提交阶段就失败：failedAt = 提交（一段都没走完）', () => {
    const envs = [env(100, { event: 'job_submitted', jobId: 'j' }), env(200, { event: 'error', stage: 'config', code: 'PROJECT_TOKEN_MISSING' })]
    const bar = stageBar({ envelopes: envs, status: 'failed', nowMs: 99999 })
    expect(bar.failedAt).toBe('submit')
    expect(bar.steps[0].state).toBe('failed')
  })

  it('🔴 已取消：**被打断的那一段**单独一档（warn 系），之前完成的段保持 done（M3 / C5 裁定）', () => {
    // 改之前这里断言的是"五段全 done"——那正是 visual-qa 的 M3：一次在 running 时被取消的构建，
    // 构建段还是「完成」的绿点 + 耗时副行，用户看不出它是被打断的。
    // C5 裁定：**只改被打断的那一段**，之前真正完成的段保持完成样式，之后的段是未到。
    const bar = stageBar({ envelopes: happyPath(), status: 'canceled', nowMs: 99999 })
    expect(bar.canceled).toBe(true)
    expect(bar.failedAt).toBeNull()
    // happyPath 里最后一段已经开始的是「产物」⇒ 被打断的就是它。
    expect(bar.steps.map((s) => s.state)).toEqual(['done', 'done', 'done', 'done', 'canceled'])
  })

  it('在 running 时被取消 ⇒ 构建段是 canceled、提交/同步/排队仍是 done、产物仍是 pending', () => {
    const envs = happyPath().slice(0, 8) // 到 status=running 为止
    const bar = stageBar({ envelopes: envs, status: 'canceled', nowMs: 99999 })
    expect(bar.steps.map((s) => s.state)).toEqual(['done', 'done', 'done', 'canceled', 'pending'])
  })

  it('疑似中断：stale 落在进行中的那段（由调用方用 isStale 判好传进来）', () => {
    const bar = stageBar({ envelopes: happyPath(), status: 'running', nowMs: 99999, stale: true })
    expect(bar.steps[3].state).toBe('stale')
    expect(bar.current).toBe('build')
  })

  it('终态 + stale 同时为真时，终态胜（已经结束的构建不该再说"疑似中断"）', () => {
    const bar = stageBar({ envelopes: happyPath(), status: 'succeeded', nowMs: 99999, stale: true })
    expect(bar.steps.every((s) => s.state === 'done')).toBe(true)
  })

  it('一条信封都没有、状态也为 null ⇒ 停在提交段（新提交的 pending 记录）', () => {
    const bar = stageBar({ envelopes: [], status: null, nowMs: 1000 })
    expect(bar.steps.map((s) => s.state)).toEqual(['current', 'pending', 'pending', 'pending', 'pending'])
    expect(bar.unknownStatus).toBe(false)
    expect(bar.steps.every((s) => s.durationMs === null)).toBe(true)
  })

  it('uncertain（runner 失联）：算「结束了」，停在最后一段已经开始的地方', () => {
    const bar = stageBar({ envelopes: happyPath(), status: 'uncertain', nowMs: 99999 })
    expect(bar.unknownStatus).toBe(false)
    expect(bar.failedAt).toBeNull()
    expect(bar.steps.map((s) => s.state)).toEqual(['done', 'done', 'done', 'done', 'done'])
  })
})

describe('🔴 反例：表外的第三类值不许被静默归进某一段（CLAUDE.md §117）', () => {
  it('未知状态串 ⇒ unknownStatus=true，五段全部 pending，而不是"当成第一段"或"当成终态"', () => {
    const bar = stageBar({ envelopes: happyPath(), status: 'zombie', nowMs: 99999 })
    expect(bar.unknownStatus).toBe(true)
    expect(bar.steps.map((s) => s.state)).toEqual(['pending', 'pending', 'pending', 'pending', 'pending'])
    expect(bar.failedAt).toBeNull()
    expect(bar.current).toBeNull()
  })

  it('事件流里混入表外 jobStatus ⇒ 它不构成"离开同步段"的边界', () => {
    // 若实现写成 `jobStatus !== 'syncing'` 这类否定式判定，2000 那条会被当成边界，
    // 同步段被截短到 900ms。正确实现只认**表内且不再是 sync 段**的状态 ⇒ 边界是 3500。
    const envs = [
      env(100, { event: 'job_submitted', jobId: 'j' }),
      env(200, { event: 'status', jobStatus: 'syncing' }),
      env(2000, { event: 'status', jobStatus: 'zombie' }),
      env(3500, { event: 'status', jobStatus: 'queued' }),
    ]
    expect(stageBoundaries(envs).syncEnd).toBe(3500)
    const t = stageTimings(envs, { nowMs: 4000, terminal: false })
    expect(t.find((x) => x.key === 'sync')!.durationMs).toBe(3300)
  })

  it('🔴 表外的 jobStatus **不构成构建段的终点**（写成"任何非 running 状态都算结束"就会中招）', () => {
    // 若实现用 `ev.jobStatus !== 'running'` 这类否定式收尾，300 那条会提前结束构建段，
    // 构建耗时被截成 100ms。正确实现只认 artifact_started / completed / 表内终态 ⇒ 终点是 5000。
    const envs = [
      env(100, { event: 'job_submitted', jobId: 'j' }),
      env(200, { event: 'status', jobStatus: 'running' }),
      env(300, { event: 'status', jobStatus: 'nonsense' }),
      env(5000, { event: 'artifact_started', index: 0 }),
      env(5200, { event: 'artifact_completed', index: 0 }),
    ]
    expect(stageBoundaries(envs).buildEnd).toBe(5000)
    const t = stageTimings(envs, { nowMs: 9999, terminal: true })
    expect(t.find((x) => x.key === 'build')!.durationMs).toBe(4800)
    expect(t.find((x) => x.key === 'artifact')!.durationMs).toBe(200)
  })
})
