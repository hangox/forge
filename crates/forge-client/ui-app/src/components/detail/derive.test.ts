import { describe, expect, it } from 'vitest'
import { fmtStageDuration, jobStatusOf, latestJobStatus, mergeArtifacts, staleOf, syncModeLabel, syncOpVisual } from './derive'
import type { Envelope, Job, JobDetail as JobDetailData } from '@/lib/types'

/**
 * 详情页派生函数的单测。
 *
 * 🔴 **这个文件是 2026-09-12 补的，起因是两个 blocker 都住在这层**：`jobStatusOf` 被
 * 三个组件依赖（JobDetail / DetailHeader / LogPane），却在 visual-qa 之前**一条测试都没有**
 * ——它是前一天刚加的收口函数，而"收口"这件事的价值恰恰在于所有调用点共享同一个判据，
 * 没有测试就等于没有判据。同目录另外两个文件（JobDetail/StageBar）都是**注入固定 prop**
 * 的组件测试，看不见"这个值该不该随事件流变"。
 */

let seq = 0
function env(event: Envelope['event']): Envelope {
  seq += 1
  return { localSeq: seq, recvAtMs: 1_000_000 + seq, invocationId: 'sess_t', event }
}

function detailOf(meta: Partial<Job>): JobDetailData {
  return { meta: { id: 'job_a', ...meta }, artifacts: [], eventsCount: 0, buildLogBytes: 0, buildLogPath: '/ws/build.log', lastEventAt: null }
}

describe('latestJobStatus：事件流里最后一条带状态的事件', () => {
  it('取最后一条（流是从头回放的）', () => {
    const envs = [
      env({ event: 'status', jobStatus: 'queued' }),
      env({ event: 'status', jobStatus: 'running' }),
      env({ event: 'log', line: 'x' }),
    ]
    expect(latestJobStatus(envs)).toBe('running')
  })

  it('`completed` 也算（它的 jobStatus 是终态）', () => {
    expect(latestJobStatus([env({ event: 'status', jobStatus: 'running' }), env({ event: 'completed', jobStatus: 'succeeded' })])).toBe(
      'succeeded',
    )
  })

  it('什么都没有 ⇒ null', () => {
    expect(latestJobStatus([])).toBeNull()
    expect(latestJobStatus([env({ event: 'log', line: 'x' })])).toBeNull()
  })
})

describe('🔴 jobStatusOf：meta 里「有结论」的状态优先（B2 回归钉）', () => {
  it('🔴 meta=failed + 事件流最后一条 status=syncing ⇒ 必须返回 failed', () => {
    // 实测 job_8_Fel_KN1CRn：同步之后的阶段失败**不发终态 status 事件**，结论只写进
    // meta 与 error 事件。纯"事件流优先"会让头部显示过时的「同步中」并在脉冲、
    // 还给出「取消构建」入口，而同一屏的失败卡正确写着「失败在 infra」。
    const detail = detailOf({ status: 'failed', exitCode: 3, errorCode: 'INFRA' })
    const envs = [env({ event: 'status', jobStatus: 'syncing' }), env({ event: 'error', stage: 'infra', code: 'INFRA', message: 'x', retryable: false })]
    expect(jobStatusOf(detail, envs)).toBe('failed')
  })

  it('meta=uncertain（结果未知）同样算结论，不被事件流覆盖', () => {
    expect(jobStatusOf(detailOf({ status: 'uncertain' }), [env({ event: 'status', jobStatus: 'running' })])).toBe('uncertain')
  })

  it('🔴 `childState` 里有结论也优先（uncertain 事件只写 childState、不写 status）', () => {
    // reviewer-web 2026-09-12 的观察：`file_sink` 的 uncertain 事件只写 childState，
    // 所以"先 running 后 uncertain"的记录里 status 还停在中途态 ⇒ 先 `status ?? childState`
    // 合并就把结论遮住了。今天全量 meta 里这种记录是 0 条，但规则要一致（与 B2 同一条）。
    const detail = detailOf({ status: 'running', childState: 'uncertain' })
    const envs = [env({ event: 'status', jobStatus: 'running' })]
    expect(jobStatusOf(detail, envs)).toBe('uncertain')
  })

  it('meta 还在中间态时**让事件流说话**（事件流比快照新）', () => {
    // 这是收口函数的**原始目的**：useJobDetail 不轮询，meta 是选中那一刻的快照。
    expect(jobStatusOf(detailOf({ status: 'queued' }), [env({ event: 'status', jobStatus: 'running' })])).toBe('running')
  })

  it('事件流还没到（首包未落地）⇒ 退回 meta', () => {
    expect(jobStatusOf(detailOf({ status: 'running' }), [])).toBe('running')
  })

  it('meta 只有 childState 时也认；两者都没有且没有事件 ⇒ null', () => {
    expect(jobStatusOf(detailOf({ childState: 'running' }), [])).toBe('running')
    expect(jobStatusOf(detailOf({}), [])).toBeNull()
    expect(jobStatusOf(null, [])).toBeNull()
  })

  it('乐观插入的 pending 记录：没有状态、事件也还没来 ⇒ null（不是 unknown 字符串）', () => {
    expect(jobStatusOf(detailOf({ pending: true }), [])).toBeNull()
  })
})

describe('staleOf：判定走 isStale，但状态取事件流', () => {
  const now = 1_000_000_000_000

  it('🔴 一条**已成功**的构建，页面开久了不许长出「疑似中断」', () => {
    // 传 meta 快照（选中时是 running）会让它在 10 分钟后满足"非终态 + 很久没事件"。
    const detail = detailOf({ status: 'running', lastEventAtMs: now - 11 * 60_000 })
    const envs = [env({ event: 'completed', jobStatus: 'succeeded' })]
    expect(staleOf(detail, envs, now)).toBe(false)
  })

  it('真的很久没事件的进行中构建 ⇒ true（B1：meta 只有 lastEventAtMs 也要判得出来）', () => {
    const detail = detailOf({ status: 'running', lastEventAtMs: now - 12 * 3600_000 })
    expect(staleOf(detail, [], now)).toBe(true)
  })

  it('detail 为空 ⇒ false（没有可判的对象）', () => {
    expect(staleOf(null, [], now)).toBe(false)
  })
})

describe('fmtStageDuration：设计稿那套时长文案（中文单位、不带小数）', () => {
  it('秒 / 分 / 小时三档，且**同一行里不再混两种格式**（m5）', () => {
    expect(fmtStageDuration(1000)).toBe('1 秒')
    expect(fmtStageDuration(28_400)).toBe('28 秒')
    expect(fmtStageDuration(59_400)).toBe('59 秒')
    expect(fmtStageDuration(248_000)).toBe('4 分 08 秒')
    expect(fmtStageDuration(120_000)).toBe('2 分')
    expect(fmtStageDuration(3_600_000 * 1.5)).toBe('1 小时 30 分')
  })

  it('拿不到时长（null / 负数 / NaN）⇒ 「—」，不编造 0 秒', () => {
    expect(fmtStageDuration(null)).toBe('—')
    expect(fmtStageDuration(undefined)).toBe('—')
    expect(fmtStageDuration(-1)).toBe('—')
    expect(fmtStageDuration(Number.NaN)).toBe('—')
  })

  it('⚠️ 它与全站通用的 `fmtDuration` 是**两个口径**（<60s 的写法不同），这是刻意的', () => {
    // 设计稿给阶段条/耗时卡的写法是「1 秒 / 28 秒 / 4 分 08 秒」；
    // 而 `fmtDuration`（侧栏/总览在用）对 <59.95s 走 `3.1s`。改后者要动别人的屏幕。
    expect(fmtStageDuration(3100)).toBe('3 秒')
    expect(fmtStageDuration(3100)).not.toBe('3.1s')
  })
})

describe('syncOpVisual / syncModeLabel：同步清单的展示口径', () => {
  it('A/M/D 三种变更各有自己的颜色', () => {
    expect(syncOpVisual('A').className).toContain('text-ok')
    expect(syncOpVisual('M').className).toContain('text-primary')
    expect(syncOpVisual('D').className).toContain('text-destructive')
  })

  it('🔴 表外的 op 原样显示 + 中性色（不兜底成"修改"那种已知样式）', () => {
    const v = syncOpVisual('R')
    expect(v.label).toBe('R')
    expect(v.className).toBe('text-muted-foreground')
  })

  it('空 op 不崩（显示 ?）', () => {
    expect(syncOpVisual('').label).toBe('?')
  })

  it('模式名译成中文（设计稿：增量 / 全量 / Git 基线），表外的原样显示', () => {
    expect(syncModeLabel('incremental')).toBe('增量')
    expect(syncModeLabel('full')).toBe('全量')
    expect(syncModeLabel('git-base')).toBe('Git 基线')
    expect(syncModeLabel('something-new')).toBe('something-new')
  })
})

describe('mergeArtifacts：快照 ∪ 事件流，同一 index 以事件为准', () => {
  it('只有快照 ⇒ 原样返回', () => {
    const snap = [{ event: 'artifact_completed' as const, index: 0, name: 'a.apk' }]
    expect(mergeArtifacts(snap, []).map((a) => a.name)).toEqual(['a.apk'])
  })

  it('只有事件 ⇒ 从事件流推出（选中之后才拉完的产物必须出现）', () => {
    const envs = [env({ event: 'artifact_completed', index: 0, name: 'late.apk' })]
    expect(mergeArtifacts([], envs).map((a) => a.name)).toEqual(['late.apk'])
  })

  it('两边都有同 index ⇒ 以事件那条为准，不重复', () => {
    const snap = [{ event: 'artifact_completed' as const, index: 0, name: 'old.apk' }]
    const envs = [env({ event: 'artifact_completed', index: 0, name: 'new.apk' })]
    expect(mergeArtifacts(snap, envs).map((a) => a.name)).toEqual(['new.apk'])
  })

  it('按 index 排序；快照独有的（事件流截头后丢了）仍然保留', () => {
    const snap = [
      { event: 'artifact_completed' as const, index: 2, name: 'two.apk' },
      { event: 'artifact_completed' as const, index: 0, name: 'zero.apk' },
    ]
    const envs = [env({ event: 'artifact_completed', index: 1, name: 'one.apk' })]
    expect(mergeArtifacts(snap, envs).map((a) => a.name)).toEqual(['zero.apk', 'one.apk', 'two.apk'])
  })
})
