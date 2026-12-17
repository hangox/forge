// manager/src/__tests__/model-bridge-telemetry.test.ts
//
// 第三块的 createApp 级桥接集成测试：使用真实 AppDeps.telemetrySampleStore、SQLite runner 行和
// model-bridge，不经过 picker 改造，验证 telemetry 样本确实能进入 Model.runners；空仓库时
// 四个字段必须是 null，不能用 0 冒充“没有数据”。

import type Database from 'better-sqlite3'
import type { Hono } from 'hono'
import { eq } from 'drizzle-orm'
import { afterEach, beforeEach, describe, expect, test } from 'vitest'
import { createApp } from '../app.ts'
import { closeDb, openDb, type Db } from '../db/client.ts'
import { runners as runnersTable } from '../db/schema.ts'
import { loadModelSlice } from '../db/model-bridge.ts'
import { CURRENT_PLAN_INSTANCES, planRevision } from '../routes/runner-telemetry.ts'
import type { Config } from '../lib/config.ts'
import type { TelemetrySample } from '../../schema/telemetry.ts'
import type { NormalizedTelemetryObservation } from '../lib/telemetry-normalize.ts'
import type { AppDeps } from '../deps.ts'
import { now } from '../lib/time.ts'

const BOOTSTRAP_KEY = 'test-bootstrap-key'

let sqlite: Database.Database
let db: Db
let app: Hono
let deps: AppDeps

beforeEach(() => {
  const opened = openDb(':memory:')
  sqlite = opened.sqlite
  db = opened.db
  const config: Config = { port: 0, dbPath: ':memory:', bootstrapKey: BOOTSTRAP_KEY, protocolCompatibility: 'observe' }
  ;({ app, deps } = createApp(db, config))
  db.insert(runnersTable)
    .values({
      id: 'run_bridge',
      name: 'bridge-runner',
      hostname: 'bridge-runner',
      httpUrl: 'http://127.0.0.1:7979',
      workspaceRoot: '/srv/forge',
      epoch: 1,
      lastHeartbeatAt: 1_000,
      createdAt: 1_000,
    })
    .run()
})

afterEach(() => {
  closeDb(sqlite)
})

function sample(instanceId: string, definitionId: string, value: number): TelemetrySample {
  return {
    instanceId,
    definitionId,
    definitionRevision: 1,
    collectorEpoch: `epoch-${instanceId}`,
    sampleSeq: 1,
    ageMs: 0,
    windowMs: definitionId.startsWith('system.') ? 1 : 10_000,
    aggregation: definitionId.startsWith('system.') ? 'single-fresh' : definitionId === 'cpu.busy_ratio' ? 'delta-ratio' : 'min',
    scope: 'execution-host',
    status: 'ok',
    value,
  }
}

async function registerRunnerToken(name = 'http-bridge-runner'): Promise<{ runnerId: string; runnerToken: string }> {
  const response = await app.request('/v1/runners/register', {
    method: 'POST',
    headers: { Authorization: `Bearer ${BOOTSTRAP_KEY}`, 'Content-Type': 'application/json' },
    body: JSON.stringify({ name, hostname: name, httpUrl: `http://${name}:7979`, labels: [], maxConcurrent: 1, workspaceRoot: '/srv/forge' }),
  })
  expect(response.status).toBe(200)
  return (await response.json()) as { runnerId: string; runnerToken: string }
}

async function postSampleBatch(
  runnerToken: string,
  values: { busyRatio: number; availableRatio: number; logicalCores: number; totalMemoryBytes: number } = {
    busyRatio: 0.25,
    availableRatio: 0.75,
    logicalCores: 16,
    totalMemoryBytes: 64 * 1024 ** 3,
  },
): Promise<void> {
  const response = await app.request('/v1/runners/me/telemetry/samples', {
    method: 'POST',
    headers: { Authorization: `Bearer ${runnerToken}`, 'Content-Type': 'application/json' },
    body: JSON.stringify({
      version: 1,
      epoch: 0,
      collectionRevision: planRevision(CURRENT_PLAN_INSTANCES),
      collectors: { 'cpu.busy_ratio': 1, 'memory.available_ratio': 1, 'system-facts': 1 },
      samples: [
        sample('host-cpu', 'cpu.busy_ratio', values.busyRatio),
        sample('host-memory', 'memory.available_ratio', values.availableRatio),
        sample('system-logical-cores', 'system.logical_cores', values.logicalCores),
        sample('system-total-memory', 'system.total_memory_bytes', values.totalMemoryBytes),
      ],
    }),
  })
  expect(response.status).toBe(200)
  const body = (await response.json()) as { results: { outcome: string }[] }
  expect(body.results.map((result) => result.outcome)).toEqual(['accepted', 'accepted', 'accepted', 'accepted'])
}

function ingest(instanceId: string, definitionId: string, value: number, receivedAt = 1_000, runnerId = 'run_bridge'): void {
  const observation: NormalizedTelemetryObservation = { status: 'ok', value }
  deps.telemetrySampleStore.ingest(runnerId, sample(instanceId, definitionId, value), observation, receivedAt)
}

/**
 * 让 runner 走一次真实心跳（带磁盘读数）。
 *
 * 【T6 之后为什么这两个 T9 用例必须补它】磁盘现在严格二态：真实 Observed 才是一个数字，
 * 未观测一律 `null`；而 T9 的可比性契约（`33-负载感知调度实施指南.md` §一·补·补 ④）规定**任一字段 null ⇒ 该候选对
 * 不可比**（"不是把缺失压成一个数字"，原文点名 `equivalentDiff: 0` 是错的形态）。
 * ⇒ 只注册、从未心跳的 runner 磁盘是 null，整对不可比、永远不覆写。真实 runner 每次心跳都带
 * 磁盘，所以夹具必须补上这一步，否则测的是"一个真实系统里不存在的 runner 形状"。
 */
async function postHeartbeat(runnerToken: string, diskFreePct: number, diskTotalBytes: number): Promise<void> {
  const response = await app.request('/v1/runners/heartbeat', {
    method: 'POST',
    headers: { Authorization: `Bearer ${runnerToken}`, 'Content-Type': 'application/json' },
    body: JSON.stringify({ epoch: 0, activeJobs: [], diskFreePct, diskTotalBytes }),
  })
  expect(response.status).toBe(200)
}

/** 直接给 runner 行写一份磁盘读数（等价于"它上报过一次心跳"）——只给直接 insert 的夹具用。 */
function setRunnerDisk(runnerId: string, diskFreePct: number, diskTotalBytes: number): void {
  db.update(runnersTable).set({ diskFreePct, diskTotal: diskTotalBytes }).where(eq(runnersTable.id, runnerId)).run()
}

async function loginBootstrap(): Promise<string> {
  const response = await app.request('/api/session', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ token: BOOTSTRAP_KEY }),
  })
  expect(response.status).toBe(200)
  const cookie = response.headers.get('set-cookie')
  if (!cookie) throw new Error('登录响应缺少 Set-Cookie')
  return cookie.split(';')[0]!
}

describe('createApp → telemetrySampleStore → Model.runners 桥接', () => {
  test('四条有效样本进入 Model，得到总量与空闲容量', () => {
    ingest('host-cpu', 'cpu.busy_ratio', 0.25)
    ingest('host-memory', 'memory.available_ratio', 0.75)
    ingest('system-logical-cores', 'system.logical_cores', 16)
    ingest('system-total-memory', 'system.total_memory_bytes', 64 * 1024 ** 3)

    const model = loadModelSlice(db, { kind: 'all' }, 1_000, deps.telemetrySampleStore)
    const runner = model.runners.get('run_bridge')!
    expect(runner.logicalCores).toBe(16)
    expect(runner.totalMemoryBytes).toBe(64 * 1024 ** 3)
    expect(runner.idleCpuCapacity).toBe(12)
    expect(runner.idleMemoryBytes).toBe(48 * 1024 ** 3)
  })

  test('真实 POST /samples ack 后，Model.runners 读到四条 telemetry 派生字段', async () => {
    const registered = await registerRunnerToken()
    await postSampleBatch(registered.runnerToken)
    const model = loadModelSlice(db, { kind: 'all' }, now(), deps.telemetrySampleStore)
    const runner = model.runners.get(registered.runnerId)!
    expect(runner.logicalCores).toBe(16)
    expect(runner.totalMemoryBytes).toBe(64 * 1024 ** 3)
    expect(runner.idleCpuCapacity).toBe(12)
    expect(runner.idleMemoryBytes).toBe(48 * 1024 ** 3)
  })

  test('空 telemetry 仓库进入 Model 时四个字段都是 null，不是 0', () => {
    const model = loadModelSlice(db, { kind: 'all' }, 1_000, deps.telemetrySampleStore)
    const runner = model.runners.get('run_bridge')!
    expect(runner.logicalCores).toBeNull()
    expect(runner.totalMemoryBytes).toBeNull()
    expect(runner.idleCpuCapacity).toBeNull()
    expect(runner.idleMemoryBytes).toBeNull()
  })

  test('真实 POST /samples 后，job 数为 0 仍按资源覆写到更闲 runner', async () => {
    const busy = await registerRunnerToken('http-busy-runner')
    const idle = await registerRunnerToken('http-idle-runner')
    await postSampleBatch(busy.runnerToken, { busyRatio: 0.9, availableRatio: 0.1, logicalCores: 16, totalMemoryBytes: 16 })
    await postSampleBatch(idle.runnerToken, { busyRatio: 0, availableRatio: 1, logicalCores: 8, totalMemoryBytes: 8 })
    // 两台磁盘读数相同 ⇒ 磁盘项不参与决策，覆写完全由 CPU/内存的等效差（40+40=80 > 30）决定。
    await postHeartbeat(busy.runnerToken, 90, 1_000_000)
    await postHeartbeat(idle.runnerToken, 90, 1_000_000)

    const model = loadModelSlice(db, { kind: 'all' }, now(), deps.telemetrySampleStore)
    const result = deps.reduce(model, { type: 'Submit', jobId: 'job_http_override', projectId: 'prj_1', project: 'http-override' })
    expect(result.kind).toBe('accepted')
    expect(result.model.jobs.get('job_http_override')?.runnerId).toBe(idle.runnerId)
  })

  test('真实 settings PATCH 关闭后，同一个 reducer 立即恢复 baseline 选择', async () => {
    db.insert(runnersTable)
      .values({
        id: 'run_idle',
        name: 'idle-runner',
        hostname: 'idle-runner',
        httpUrl: 'http://127.0.0.1:7980',
        workspaceRoot: '/srv/forge',
        epoch: 1,
        // T6：两台都必须有真实 Observed 磁盘，否则候选对不可比、覆写根本不会发生，
        // 这个用例就会变成"因为不可比所以保持 baseline"——一个与 threshold 无关的假绿。
        diskFreePct: 10,
        diskTotal: 1_000_000,
        lastHeartbeatAt: 1_000,
        createdAt: 1_000,
      })
      .run()
    setRunnerDisk('run_bridge', 90, 1_000_000)
    const profile = [
      ['host-cpu', 'cpu.busy_ratio', 0.9],
      ['host-memory', 'memory.available_ratio', 0.1],
      ['system-logical-cores', 'system.logical_cores', 16],
      ['system-total-memory', 'system.total_memory_bytes', 16],
    ] as const
    for (const [instanceId, definitionId, value] of profile) ingest(instanceId, definitionId, value)
    for (const [instanceId, definitionId, value] of [
      ['host-cpu', 'cpu.busy_ratio', 0],
      ['host-memory', 'memory.available_ratio', 1],
      ['system-logical-cores', 'system.logical_cores', 8],
      ['system-total-memory', 'system.total_memory_bytes', 8],
    ] as const) ingest(instanceId, definitionId, value, 1_000, 'run_idle')

    const before = loadModelSlice(db, { kind: 'all' }, 1_000, deps.telemetrySampleStore)
    const withSwitch = deps.reduce(before, { type: 'Submit', jobId: 'job_on', projectId: 'prj_1', project: 'switch-test' })
    expect(withSwitch.kind).toBe('accepted')
    expect(withSwitch.model.jobs.get('job_on')?.runnerId).toBe('run_idle')

    const cookie = await loginBootstrap()
    const patch = await app.request('/api/settings/load-aware-scheduling', {
      method: 'PATCH',
      headers: { Cookie: cookie, 'Content-Type': 'application/json' },
      body: JSON.stringify({ enabled: false, threshold: 1000 }),
    })
    expect(patch.status).toBe(200)
    expect(await patch.json()).toEqual({ enabled: false, threshold: 1000 })

    const after = deps.reduce(before, { type: 'Submit', jobId: 'job_off', projectId: 'prj_1', project: 'switch-test' })
    expect(after.kind).toBe('accepted')
    expect(after.model.jobs.get('job_off')?.runnerId).toBe('run_bridge')
  })

  test('threshold PATCH=1000 立即让原本会覆写的场景恢复 baseline', async () => {
    db.insert(runnersTable)
      .values({
        id: 'run_threshold_idle',
        name: 'threshold-idle-runner',
        hostname: 'threshold-idle-runner',
        httpUrl: 'http://127.0.0.1:7981',
        workspaceRoot: '/srv/forge',
        epoch: 1,
        // 同上一个用例：必须两台都有 Observed 磁盘，否则测到的是"不可比"而不是 threshold。
        diskFreePct: 10,
        diskTotal: 1_000_000,
        lastHeartbeatAt: 1_000,
        createdAt: 1_000,
      })
      .run()
    setRunnerDisk('run_bridge', 90, 1_000_000)
    for (const [instanceId, definitionId, value] of [
      ['host-cpu', 'cpu.busy_ratio', 0.9],
      ['host-memory', 'memory.available_ratio', 0.1],
      ['system-logical-cores', 'system.logical_cores', 16],
      ['system-total-memory', 'system.total_memory_bytes', 16],
    ] as const) ingest(instanceId, definitionId, value)
    for (const [instanceId, definitionId, value] of [
      ['host-cpu', 'cpu.busy_ratio', 0],
      ['host-memory', 'memory.available_ratio', 1],
      ['system-logical-cores', 'system.logical_cores', 8],
      ['system-total-memory', 'system.total_memory_bytes', 8],
    ] as const) ingest(instanceId, definitionId, value, 1_000, 'run_threshold_idle')

    const cookie = await loginBootstrap()
    const patch = await app.request('/api/settings/load-aware-scheduling', {
      method: 'PATCH',
      headers: { Cookie: cookie, 'Content-Type': 'application/json' },
      body: JSON.stringify({ enabled: true, threshold: 1000 }),
    })
    expect(patch.status).toBe(200)

    const model = loadModelSlice(db, { kind: 'all' }, 1_000, deps.telemetrySampleStore)
    const result = deps.reduce(model, { type: 'Submit', jobId: 'job_threshold', projectId: 'prj_1', project: 'threshold-test' })
    expect(result.kind).toBe('accepted')
    expect(result.model.jobs.get('job_threshold')?.runnerId).toBe('run_bridge')
  })
})
