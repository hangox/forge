/// <reference types="node" />
import { readFileSync } from 'node:fs'
import { describe, expect, test } from 'vitest'
import { activeSyncProgress } from './network'
import { stageBar } from './stages'
import type { Envelope } from './types'

interface Check {
  prefix: number
  nowMs: number
  status: string | null
  workflow: 'observing' | 'completed' | 'failed' | 'stopped'
  expected: {
    states: string[]
    durations: (number | null)[]
    syncPhase: string | null
    // 同步最终统计（2026-10-09）。与下面两格同理：**不在本模块断言**——阶段条不推导它，
    // 它由 client 侧归约（`ide/progress.rs`）产出，Rust 消费者逐字段比对。「小同步不发
    // sync_progress 采样」那条动机（`MIN_PROGRESS_BYTES`）也因此只能在 Rust 侧钉。
    syncFinal?: unknown
    // 产物拉取进度 / 最新日志行（2026-10-09）。**这两格刻意不在这里断言**：它们是 client 侧
    // 归约（`ide/progress.rs`）的产物，本模块（阶段条）不推导它们。TS 侧在这条用例里的预期
    // 是"新信封不改阶段条"（见下面那条成对断言），Rust 侧那个消费者才逐字段比对这两格——
    // 两边各自手写、互不从对方推导（设计 41 §6.1）。
    pull?: unknown
    lastLog?: unknown
    lastLogs: { line: string; atMs: number; source: 'client' | 'runner'; stream: 'stdout' | 'stderr' }[] | null
  }
}
interface Case { name: string; events: Envelope[]; checks: Check[] }
// .ndjson 是带输入+手写 oracle 的专用时间序列，不混进普通 HTTP DTO 的 manifest。
const cases: Case[] = readFileSync(`${process.cwd()}/../../../fixtures/protocol/client-progress-prefixes.ndjson`, 'utf8')
  .trim().split('\n').map((line) => JSON.parse(line) as Case)

test('已知历史结束时刻优先于缺失的Completed留存，不重开产物阶段', () => {
  const bar = stageBar({ envelopes: [], status: 'succeeded', nowMs: 9999, finishedAtMs: 100 });
  expect(bar.current).toBeNull();
  expect(bar.steps[0].state).toBe('done');
  expect(bar.steps[4].state).toBe('pending');
});

describe('共享进度逐前缀 oracle（Rust 与 TS 不互为预期）', () => {
  for (const c of cases) {
    for (const check of c.checks) {
      test(`${c.name} / prefix=${check.prefix} / now=${check.nowMs} / ${check.workflow}`, () => {
        const envelopes = c.events.slice(0, check.prefix)
        const bar = stageBar({ envelopes, status: check.status, nowMs: check.nowMs, workflow: check.workflow })
        expect(bar.steps.map((s) => s.state)).toEqual(check.expected.states)
        expect(bar.steps.map((s) => s.durationMs)).toEqual(check.expected.durations)
        expect(activeSyncProgress(envelopes, check.nowMs)?.phase ?? null).toEqual(check.expected.syncPhase)
        if (check.status === 'future-status') expect(bar.unknownStatus).toBe(true)
      })
    }
  }
  test('每个输入前缀均有独立预期，不能只测最终收敛', () => {
    expect(cases.length).toBeGreaterThanOrEqual(7)
    for (const c of cases) {
      const covered = new Set(c.checks.map((check) => check.prefix))
      for (let prefix = 0; prefix <= c.events.length; prefix++) expect(covered.has(prefix), `${c.name}: ${prefix}`).toBe(true)
    }
  })

  test('最近三条展示行的手写顺序保留实际展示历史，后到 client 不插入', () => {
    const c = cases.find((c) => c.name.startsWith('构建日志runner优先'))!
    expect(c.checks.map((check) => check.expected.lastLogs?.map((row) => row.line) ?? null)).toEqual([
      null, null, ['提交中'], ['提交中', '同步中'], ['提交中', '同步中', '编译第一行'],
      ['提交中', '同步中', '编译第一行'], ['同步中', '编译第一行', '编译警告'], null,
    ])
    expect(c.checks[6].expected.lastLogs?.map((row) => row.source)).toEqual(['client', 'runner', 'runner'])
  })

  test('runner 优先与 client 回退的日志前缀不改变阶段条，来源预期逐段固定', () => {
    const c = cases.find((c) => c.name.startsWith('构建日志runner优先'))
    expect(c, '必须有来源优先级的独立前缀用例').toBeDefined()
    const sources = c!.checks.map((check) => (check.expected.lastLog as { source: string } | undefined)?.source ?? null)
    expect(sources).toEqual([null, null, 'client', 'client', 'runner', 'runner', 'runner', null])
    // 阶段条不推导日志优先级；在同一时刻移除全部 log，分段状态与计时仍须一致。
    const withLogs = c!.events.slice(0, 6)
    const a = stageBar({ envelopes: withLogs, status: null, nowMs: 170, workflow: 'observing' })
    const b = stageBar({ envelopes: withLogs.filter((envelope) => envelope.event.event !== 'log'), status: null, nowMs: 170, workflow: 'observing' })
    expect(a.steps).toEqual(b.steps)
  })

  test('log 与 artifact_progress 信封不改阶段条：同一 nowMs 的前后前缀逐字相等，且确实多出了信息', () => {
    const c = cases.find((x) => x.name.includes('产物拉取进度'))
    expect(c, '夹具里必须有「产物拉取进度」这条用例').toBeDefined()
    // 两对对照，nowMs 都取 400ms（同一条构建、同一时刻，**只差一条信封**）：
    //   prefix 3→4：多一条 `log`（320ms 那条）
    //   prefix 4→5：多一条 `artifact_progress`（400ms 那条）
    const pairs: [number, number][] = [[3, 4], [4, 5]]
    for (const [before, after] of pairs) {
      const a = c!.checks.find((k) => k.prefix === before && k.nowMs === 400)
      const b = c!.checks.find((k) => k.prefix === after && k.nowMs === 400)
      expect(a, `prefix=${before} @400ms 要有预期`).toBeDefined()
      expect(b, `prefix=${after} @400ms 要有预期`).toBeDefined()
      expect(b!.expected.states, `第 ${after} 条信封不该改变阶段条`).toEqual(a!.expected.states)
      expect(b!.expected.durations, `第 ${after} 条信封不该改变耗时分段`).toEqual(a!.expected.durations)
    }
    // 反向对照：这两条信封**不是空信封**——它们各自往 expected 里加了一格。
    // 少了这半条，上面的"前后相等"用两条一样的输入也能过。
    const logAdded = c!.checks.find((k) => k.prefix === 4 && k.nowMs === 400)
    expect(logAdded!.expected.lastLog, 'log 信封必须带来最新日志行').toBeTruthy()
    const progressAdded = c!.checks.find((k) => k.prefix === 5 && k.nowMs === 400)
    expect(progressAdded!.expected.pull, 'artifact_progress 信封必须带来拉取进度').toBeTruthy()
  })
})
