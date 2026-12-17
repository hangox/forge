import { expect, test } from 'vitest'
import { schemas } from '../index.ts'
import { readFileSync } from 'node:fs'
import { stageBar } from '../../../crates/forge-client/ui-app/src/lib/stages.ts'
import { activeSyncProgress } from '../../../crates/forge-client/ui-app/src/lib/sync-progress.ts'
import type { Envelope } from '../../../crates/forge-client/ui-app/src/lib/types.ts'

const job = {
  runId: 'run_fixture', jobId: null, pending: true, status: null, project: null, command: [], runner: null,
  startedAtMs: null, lastEventAtMs: null, lifecycle: 'observing', stage: 'submit',
  steps: ['submit', 'sync', 'queue', 'build', 'artifact'].map((key, i) => ({ key, state: i === 0 ? 'current' : 'pending', durationMs: null })),
  sync: null, syncFinal: null, pull: null, lastLog: null, lastLogs: null, queue: null, terminal: null, availability: 'ok', reason: null, stale: false, unknownStatus: false,
}
const response = { apiVersion: 1, asOfMs: 100, jobs: [job] }

// 产物拉取进度与最新日志行（2026-10-09）：两格都是**必填但可空**（`required` + `null`），
// 与 sync/queue/terminal 同一形状——消费方不用区分"字段缺失"和"这次没有"。
const pullFull = {
  index: 0, mode: 'full', bytesReceived: 250, bytesTotal: 1000,
  throughputBytesPerSecond: 125, etaMs: 6000, elapsedMs: 50,
}
const lastLog = { line: '> Task :app:assembleDebug', atMs: 320, seq: 1, source: 'runner', stream: 'stdout' }

// 现有 manager CI 指纹覆盖 fixtures/**；只改 oracle 也必须重跑 TS，而不是复用旧 UI 回执。
// UI 源码变化由 client-ui 的同一套测试覆盖；Rust CI 则覆盖 crates/** + fixtures/**。
// 三路组合保证双侧门禁，不扩大 manager/runner 的运行逻辑或 CI 文件改动范围。
type Check = { prefix: number; nowMs: number; status: string | null; workflow: 'observing' | 'completed' | 'failed' | 'stopped'; expected: { states: string[]; durations: (number | null)[]; syncPhase: string | null; syncFinal?: unknown; pull?: unknown; lastLog?: unknown; lastLogs: unknown } };
type Case = { name: string; events: Envelope[]; checks: Check[] };
const cases: Case[] = readFileSync(`${process.cwd()}/../fixtures/protocol/client-progress-prefixes.ndjson`, 'utf8').trim().split('\n').map((line) => JSON.parse(line) as Case);

test('共享手写逐前缀 oracle 在 manager 契约 CI 中真实执行', () => {
  expect(cases.length).toBeGreaterThanOrEqual(7);
  for (const c of cases) {
    const prefixes = new Set(c.checks.map((check) => check.prefix));
    for (let prefix = 0; prefix <= c.events.length; prefix++) expect(prefixes.has(prefix), `${c.name}: ${prefix}`).toBe(true);
    for (const check of c.checks) {
      const envelopes = c.events.slice(0, check.prefix);
      const bar = stageBar({ envelopes, status: check.status, nowMs: check.nowMs, workflow: check.workflow });
      expect(bar.steps.map((step) => step.state), `${c.name}: ${check.prefix}`).toEqual(check.expected.states);
      expect(bar.steps.map((step) => step.durationMs), `${c.name}: ${check.prefix}`).toEqual(check.expected.durations);
      expect(activeSyncProgress(envelopes, check.nowMs)?.phase ?? null).toEqual(check.expected.syncPhase);
    }
  }
});

test('runner 优先前缀的两种日志来源均满足契约，后到 client 不改手写 runner 预期', () => {
  const c = cases.find((c) => c.name.startsWith('构建日志runner优先'));
  expect(c, '必须有来源优先级的独立前缀用例').toBeDefined();
  const logs = c!.checks.map((check) => schemas.ClientProgressResponse.parse({ ...response, jobs: [{ ...job, lastLog: check.expected.lastLog ?? null }] }).jobs[0]!.lastLog);
  expect(logs.map((log) => log?.source ?? null)).toEqual([null, null, 'client', 'client', 'runner', 'runner', 'runner', null]);
  expect(logs.map((log) => log?.line ?? null)).toEqual([null, null, '提交中', '同步中', '编译第一行', '编译第一行', '编译警告', null]);
});

test('最近三条展示行：前缀顺序固定、client 不插队、契约限制最多三条且整格必填', () => {
  const c = cases.find((c) => c.name.startsWith('构建日志runner优先'))!;
  const logs = c.checks.map((check) => schemas.ClientProgressResponse.parse({ ...response, jobs: [{ ...job, lastLogs: check.expected.lastLogs }] }).jobs[0]!.lastLogs);
  expect(logs.map((rows) => rows?.map((row) => row.line) ?? null)).toEqual([
    null, null, ['提交中'], ['提交中', '同步中'], ['提交中', '同步中', '编译第一行'],
    ['提交中', '同步中', '编译第一行'], ['同步中', '编译第一行', '编译警告'], null,
  ]);
  const row = { line: '构建输出', atMs: 100, source: 'runner', stream: 'stdout' };
  expect(schemas.ClientProgressResponse.safeParse({ ...response, jobs: [{ ...job, lastLogs: [row, row, row, row] }] }).success).toBe(false);
  const { lastLogs: _omitted, ...withoutLogs } = job;
  expect(schemas.ClientProgressResponse.safeParse({ ...response, jobs: [withoutLogs] }).success).toBe(false);
});

test('pending 空状态可表达，根契约版本与快照版本独立', () => {
  expect(schemas.ClientProgressResponse.parse(response).jobs[0]!.status).toBeNull()
  expect(schemas.ClientProgressResponse.safeParse({ ...response, apiVersion: 2 }).success).toBe(false)
})

test('五段 cardinality 和 nullable 耗时不能退化成任意数组或假零', () => {
  expect(schemas.ClientProgressResponse.safeParse({ ...response, jobs: [{ ...job, steps: job.steps.slice(1) }] }).success).toBe(false)
  expect(schemas.ClientProgressResponse.safeParse({ ...response, jobs: [{ ...job, steps: job.steps.map((step) => ({ ...step, durationMs: -1 })) }] }).success).toBe(false)
})

test('表外状态与缺损投影必须能显式透传，新字段兼容', () => {
  const payload = { ...response, futureField: true, jobs: [{ ...job, status: 'future-status', stage: null, availability: 'unsupported', unknownStatus: true, lifecycle: 'unknown', futureJobField: true }] }
  const parsed = schemas.ClientProgressResponse.parse(payload)
  expect(parsed.jobs[0]!.status).toBe('future-status')
  expect(parsed.jobs[0]!.availability).toBe('unsupported')
  expect(parsed.jobs[0]!.stage).toBeNull()
})

test('同步最终统计：bytesSent == bytesTotal、etaMs 恒 null；与 sync 是两格不同时非空', () => {
  const syncFinal = { bytesSent: 2560, bytesTotal: 2560, throughputBytesPerSecond: 1227.9, etaMs: null, elapsedMs: 2085 }
  const parsed = schemas.ClientProgressResponse.parse({ ...response, jobs: [{ ...job, stage: 'build', syncFinal }] })
  expect(parsed.jobs[0]!.syncFinal?.bytesSent).toBe(2560)
  expect(parsed.jobs[0]!.syncFinal?.etaMs).toBeNull()
  // 与 `sync` 并存的形状**schema 不拦**（那是 client 的透出纪律，由 Rust 的 fixture 用例钉），
  // 但两格都必须能被解析——消费端不该因为服务端同时给了两格就整条丢。
  const both = { ...job, stage: 'sync', sync: { phase: 'transferring', bytesSent: 1, bytesTotal: 2, throughputBytesPerSecond: 1, etaMs: 1, elapsedMs: 1 }, syncFinal }
  expect(schemas.ClientProgressResponse.parse({ ...response, jobs: [both] }).jobs[0]!.syncFinal?.bytesTotal).toBe(2560)
  // 省掉整格（不是 null）必须被拒。
  const { etaMs: _omitted, ...withoutEta } = syncFinal
  expect(schemas.ClientProgressResponse.safeParse({ ...response, jobs: [{ ...job, syncFinal: withoutEta }] }).success).toBe(false)
})

test('拉取进度与最新日志行：差量的 bytesTotal 必须是 null 而不是"字段缺失"，表外 mode 拒绝', () => {
  // 全量：有总数 ⇒ 有百分比与 ETA。
  const full = schemas.ClientProgressResponse.parse({ ...response, jobs: [{ ...job, stage: 'artifact', status: 'succeeded', pull: pullFull, lastLog }] })
  expect(full.jobs[0]!.pull?.bytesTotal).toBe(1000)
  expect(full.jobs[0]!.pull?.mode).toBe('full')
  expect(full.jobs[0]!.lastLog?.line).toBe('> Task :app:assembleDebug')
  // 差量：`bytesTotal` 为 null 而不是被省掉——这一格的 null 就是"没有百分比可显示"的信号
  // （差量传的是 EOCD 尾窗 + 中央目录 + 变更条目 + 间隙，与产物大小不可比）。
  const delta = { ...pullFull, mode: 'delta', bytesTotal: null, etaMs: null }
  const parsedDelta = schemas.ClientProgressResponse.parse({ ...response, jobs: [{ ...job, stage: 'artifact', pull: delta }] })
  expect(parsedDelta.jobs[0]!.pull?.bytesTotal).toBeNull()
  // 省掉整格（不是 null）必须被拒：那会让消费方分不清"这次没有"和"字段名写错了"。
  const { bytesTotal: _omitted, ...withoutTotal } = delta
  expect(schemas.ClientProgressResponse.safeParse({ ...response, jobs: [{ ...job, pull: withoutTotal }] }).success).toBe(false)
  // 表外 mode 拒绝：比例/百分比全靠它决定，多一个值必须由 schema 拦住而不是猜。
  expect(schemas.ClientProgressResponse.safeParse({ ...response, jobs: [{ ...job, pull: { ...pullFull, mode: 'fallback-full' } }] }).success).toBe(false)
  // 最新日志行的来源/流向是闭集。
  expect(schemas.ClientProgressResponse.safeParse({ ...response, jobs: [{ ...job, lastLog: { ...lastLog, source: 'build' } }] }).success).toBe(false)
})
