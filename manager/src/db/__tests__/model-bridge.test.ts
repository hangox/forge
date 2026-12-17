// manager/src/db/__tests__/model-bridge.test.ts
//
// 验证 model-bridge.ts 的接线方案（见该文件头部大段注释）：
// 1. 写入→读取往返：reduce() 产生的状态，落盘后按同样的 selector 读回来，字段逐一相等。
// 2. 事务回滚：一次 transition 里如果有一行写失败，整个事务都不能落地（不能出现"job 改了
//    但 runner 没改"这种半成品）。
// 3. 重建等价性（最重要）：完整跑一段真实场景（含 waiting 提升），每步都持久化，
//    最后用 loadModelSlice(db, {kind:'all'}, undefined) 重建整个 Model，与内存里累积的 Model 做深度比较。
//    这是"manager 重启不丢状态"的直接证据。

import BetterSqlite3 from 'better-sqlite3'
import type Database from 'better-sqlite3'
import { migrate } from 'drizzle-orm/better-sqlite3/migrator'
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { afterEach, beforeEach, describe, expect, test } from 'vitest'
import { eq } from 'drizzle-orm'
import { MIGRATIONS_FOLDER, closeDb, openDb, type Db } from '../client.ts'
import { ensureProject, loadModelSlice, persistTransition, type NewJobContent, type NewRunnerContent } from '../model-bridge.ts'
import { jobs as jobsTable, runners as runnersTable } from '../schema.ts'
import { HEARTBEAT_OFFLINE_MS, createModel, createReducer } from '../../core/model/reducer.ts'
import { defaultPickRunner } from '../../core/model/picker.ts'
import type { Model, TransitionResult } from '../../core/model/types.ts'
import type { TelemetrySample } from '../../../schema/telemetry.ts'
import { TelemetrySampleStore } from '../../lib/telemetry-sample-store.ts'

let sqlite: Database.Database
let db: Db

beforeEach(() => {
  const opened = openDb(':memory:')
  sqlite = opened.sqlite
  db = opened.db
  // jobs.project_id 外键要求 projects 行存在。
  ensureProject(db, 'prj_1', 'p', 1000)
  ensureProject(db, 'prj_2', 'p2', 1000)
})

afterEach(() => {
  closeDb(sqlite)
})

const SAMPLE_JOB_CONTENT: NewJobContent = {
  command: ['./gradlew', ':main:assembleCommonDebug'],
  artifacts: ['**/*.apk'],
  imageTag: 'acme-build:abc123',
  config: {
    mounts: [],
    dockerArgs: {},
    env: {},
    sync: { exclude: ['.git/'] },
    image: { source: 'dockerfile', dockerfile: 'docker/Dockerfile' },
    relay: { enabled: false, role: 'client' },
    tags: [],
  },
  syncRulesHash: 'sha256:aaa',
  jobSecret: 'js_test',
}

const SAMPLE_RUNNER_CONTENT: NewRunnerContent = {
  name: 'runner-host-01',
  hostname: 'runner-host-01',
  httpUrl: 'http://192.168.3.4:7979',
  workspaceRoot: '/srv/forge',
}

function seedRunnerDirect(id: string, epoch = 1) {
  db.insert(runnersTable)
    .values({ id, name: id, hostname: id, httpUrl: `http://${id}`, workspaceRoot: '/srv', epoch, lastHeartbeatAt: 1000, createdAt: 1000 })
    .run()
}

function telemetrySample(instanceId: string, definitionId: string, value: number): TelemetrySample {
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

function seedCompleteTelemetry(store: TelemetrySampleStore, runnerId: string, receivedAt = 1_000): void {
  const values: Array<[string, string, number]> = [
    ['host-cpu', 'cpu.busy_ratio', 0.25],
    ['host-memory', 'memory.available_ratio', 0.75],
    ['system-logical-cores', 'system.logical_cores', 16],
    ['system-total-memory', 'system.total_memory_bytes', 64 * 1024 ** 3],
  ]
  for (const [instanceId, definitionId, value] of values) {
    store.ingest(runnerId, telemetrySample(instanceId, definitionId, value), { status: 'ok', value }, receivedAt)
  }
}

describe('写入→读取往返', () => {
  test('Submit 产生的新 job 落盘后，按 byJobId 读回来字段与内存 Model 一致', () => {
    seedRunnerDirect('run_1')
    const reduce = createReducer({ pickRunner: () => ({ id: 'run_1', sticky: false, coldStart: true, candidateCount: 1 }) })

    const before = loadModelSlice(db, { kind: 'byProject', projectId: 'prj_1', project: 'p' }, 1000, undefined)
    const r = reduce(before, { type: 'Submit', jobId: 'job_1', projectId: 'prj_1', project: 'p', })
    expect(r.kind).toBe('accepted')
    persistTransition(db, before, r, { newJobContent: new Map([[r.jobId!, SAMPLE_JOB_CONTENT]]) })

    const reloaded = loadModelSlice(db, { kind: 'byJobId', jobId: r.jobId! }, 1000, undefined)
    expect(reloaded.jobs.get(r.jobId!)).toEqual(r.model.jobs.get(r.jobId!))

    // 内容列也要能读到（虽然不进 Model，但要证明真的落对了，不是丢了）
    const row = db.select().from(jobsTable).all()[0]
    expect(row?.command).toEqual(SAMPLE_JOB_CONTENT.command)
    expect(row?.jobSecret).toBe('js_test')
  })

  test('状态迁移（RenewLease）落盘后，只有状态机拥有的列变了，内容列纹丝不动', () => {
    seedRunnerDirect('run_1')
    const reduce = createReducer({ pickRunner: () => ({ id: 'run_1', sticky: false, coldStart: true, candidateCount: 1 }) })

    const s0 = loadModelSlice(db, { kind: 'byProject', projectId: 'prj_1', project: 'p' }, 1000, undefined)
    const submitted = reduce(s0, { type: 'Submit', jobId: 'job_1', projectId: 'prj_1', project: 'p', })
    persistTransition(db, s0, submitted, { newJobContent: new Map([[submitted.jobId!, SAMPLE_JOB_CONTENT]]) })

    const s1 = loadModelSlice(db, { kind: 'byJobId', jobId: submitted.jobId! }, 1000, undefined)
    const renewed = reduce(s1, { type: 'RenewLease', jobId: submitted.jobId! })
    expect(renewed.kind).toBe('accepted')
    persistTransition(db, s1, renewed)

    const row = db.select().from(jobsTable).all()[0]!
    expect(row.status).toBe('syncing')
    expect(row.command).toEqual(SAMPLE_JOB_CONTENT.command) // 内容列没被碰
    expect(row.jobSecret).toBe('js_test')
  })

  test('RegisterRunner 新建的 runner 落盘时走 newRunnerContent（INSERT 路径）', () => {
    const reduce = createReducer({ pickRunner: () => null })
    const before = loadModelSlice(db, { kind: 'byRunnerId', runnerId: 'run_new' }, 1000, undefined) // 尚不存在，slice 为空
    const r = reduce(before, { type: 'RegisterRunner', runnerId: 'run_new', epoch: 1, maxConcurrent: 2 })
    expect(r.kind).toBe('accepted')
    persistTransition(db, before, r, { newRunnerContent: new Map([['run_new', SAMPLE_RUNNER_CONTENT]]) })

    const row = db.select().from(runnersTable).all()[0]!
    expect(row.id).toBe('run_new')
    expect(row.name).toBe(SAMPLE_RUNNER_CONTENT.name)
    expect(row.httpUrl).toBe(SAMPLE_RUNNER_CONTENT.httpUrl)
    expect(row.maxConcurrent).toBe(2)
    expect(row.epoch).toBe(1)
    expect(r.model.runners.get('run_new')?.diskFreePct).toBeNull()

    const reloaded = loadModelSlice(db, { kind: 'byRunnerId', runnerId: 'run_new' }, 1000, undefined)
    expect(reloaded.runners.get('run_new')).toEqual(r.model.runners.get('run_new'))
  })

  test('磁盘测量失败的 (0, 0) 在 Model 中保持未知，真实 0% 仍保留', () => {
    db.insert(runnersTable)
      .values({
        id: 'run_unknown',
        name: 'run_unknown',
        hostname: 'run_unknown',
        httpUrl: 'http://run_unknown',
        workspaceRoot: '/srv',
        epoch: 1,
        lastHeartbeatAt: 1000,
        createdAt: 1000,
        diskFreePct: 0,
        diskTotal: 0,
      })
      .run()
    db.insert(runnersTable)
      .values({
        id: 'run_empty',
        name: 'run_empty',
        hostname: 'run_empty',
        httpUrl: 'http://run_empty',
        workspaceRoot: '/srv',
        epoch: 1,
        lastHeartbeatAt: 1000,
        createdAt: 1000,
        diskFreePct: 0,
        diskTotal: 1,
      })
      .run()

    const model = loadModelSlice(db, { kind: 'byRunnerId', runnerId: 'run_unknown' }, 1000, undefined)
    const all = loadModelSlice(db, { kind: 'all' }, 1000, undefined)
    expect(model.runners.get('run_unknown')?.diskFreePct).toBeNull()
    expect(all.runners.get('run_empty')?.diskFreePct).toBe(0)
  })

  test('runner 更新只碰 epoch/lastHeartbeatAt，不覆盖 name/httpUrl 等注册信息', () => {
    seedRunnerDirect('run_1', 1)
    const reduce = createReducer({ pickRunner: () => null })
    const before = loadModelSlice(db, { kind: 'byRunnerId', runnerId: 'run_1' }, 1000, undefined)
    const hb = reduce(before, { type: 'Heartbeat', runnerId: 'run_1', epoch: 2, activeJobs: [] })
    expect(hb.kind).toBe('accepted')
    persistTransition(db, before, hb)

    const row = db.select().from(runnersTable).all()[0]!
    expect(row.epoch).toBe(2)
    expect(row.name).toBe('run_1') // 没被覆盖成空/默认值
    expect(row.httpUrl).toBe('http://run_1')
  })
})

describe('telemetry → Model.Runner 桥接（第三块）', () => {
  test('四条当前有效 ok 样本齐全时计算总量与空闲容量', () => {
    seedRunnerDirect('run_telemetry')
    const store = new TelemetrySampleStore()
    seedCompleteTelemetry(store, 'run_telemetry')
    const model = loadModelSlice(db, { kind: 'all' }, 1_000, store)
    const runner = model.runners.get('run_telemetry')!
    expect(runner.logicalCores).toBe(16)
    expect(runner.totalMemoryBytes).toBe(64 * 1024 ** 3)
    expect(runner.idleCpuCapacity).toBe(12)
    expect(runner.idleMemoryBytes).toBe(48 * 1024 ** 3)
  })

  test.each([
    ['缺一条', (store: TelemetrySampleStore) => {
      store.ingest('run_telemetry', telemetrySample('host-cpu', 'cpu.busy_ratio', 0.25), { status: 'ok', value: 0.25 }, 1_000)
      store.ingest('run_telemetry', telemetrySample('host-memory', 'memory.available_ratio', 0.75), { status: 'ok', value: 0.75 }, 1_000)
      store.ingest('run_telemetry', telemetrySample('system-logical-cores', 'system.logical_cores', 16), { status: 'ok', value: 16 }, 1_000)
    }],
    ['非 ok', (store: TelemetrySampleStore) => {
      seedCompleteTelemetry(store, 'run_telemetry')
      store.ingest(
        'run_telemetry',
        { ...telemetrySample('host-cpu', 'cpu.busy_ratio', 0), collectorEpoch: 'epoch-host-cpu-new', sampleSeq: 2, status: 'unsupported', value: undefined },
        { status: 'unsupported', errorCode: 'SCOPE_NOT_VERIFIED' },
        1_001,
      )
    }],
    ['过期', (store: TelemetrySampleStore) => seedCompleteTelemetry(store, 'run_telemetry', 1_000)],
  ])('%s 时四个派生字段全部为 null', (_label, seed) => {
    seedRunnerDirect('run_telemetry')
    const store = new TelemetrySampleStore()
    seed(store)
    const model = loadModelSlice(db, { kind: 'all' }, 1_000 + (_label === '过期' ? 900_001 : 0), store)
    const runner = model.runners.get('run_telemetry')!
    expect(runner.logicalCores).toBeNull()
    expect(runner.totalMemoryBytes).toBeNull()
    expect(runner.idleCpuCapacity).toBeNull()
    expect(runner.idleMemoryBytes).toBeNull()
  })

  test('加入 telemetry 投影不改变 defaultPickRunner 决策', () => {
    seedRunnerDirect('run_telemetry')
    const withoutTelemetry = loadModelSlice(db, { kind: 'all' }, 1_000, undefined)
    const store = new TelemetrySampleStore()
    seedCompleteTelemetry(store, 'run_telemetry')
    const withTelemetry = loadModelSlice(db, { kind: 'all' }, 1_000, store)
    expect(defaultPickRunner(withTelemetry, 'p', [])).toEqual(defaultPickRunner(withoutTelemetry, 'p', []))
  })
})

// T6（docs/design/32 §4.3）：磁盘四态 → Model.Runner.diskFreePct 的投影。
// 修复前这里是 `row.diskFreePct ?? 100`——非 Observed 被乐观地当成"100% 空闲"，而 picker 的
// 磁盘 tiebreak 是降序排列 ⇒ **没磁盘数据的机器排到最前**。下面每条分支都钉住"不编数字"。
describe('磁盘四态 → Model.Runner 投影（T6）', () => {
  function seedRunnerWithDisk(id: string, diskFreePct: number | null, diskTotal: number | null, lastHeartbeatAt: number | null): void {
    db.insert(runnersTable)
      .values({ id, name: id, hostname: id, httpUrl: `http://${id}`, workspaceRoot: '/srv', epoch: 1, diskFreePct, diskTotal, lastHeartbeatAt, createdAt: 1000 })
      .run()
  }

  function projectedDisk(id: string, now: number): number | null | undefined {
    return loadModelSlice(db, { kind: 'all' }, now, undefined).runners.get(id)!.diskFreePct
  }

  test('Observed：新鲜心跳 + 合法读数 ⇒ 原样进入 Model', () => {
    seedRunnerWithDisk('run_obs', 30, 1_000_000, 1_000)
    expect(projectedDisk('run_obs', 1_000)).toBe(30)
  })

  test('🔴 Observed 的 0%：真实满盘必须保留为 0，不能因为"是 0"就被当成缺失', () => {
    seedRunnerWithDisk('run_full', 0, 1_000_000, 1_000)
    expect(projectedDisk('run_full', 1_000)).toBe(0)
  })

  test('never-observed：注册后没有磁盘记录 ⇒ null（不是 100，也不是 0）', () => {
    seedRunnerWithDisk('run_never', null, null, 1_000)
    expect(projectedDisk('run_never', 1_000)).toBeNull()
  })

  test('🔴 旧失败哨兵（total=0）⇒ null，绝不投影成"0% 空闲"参与排序', () => {
    seedRunnerWithDisk('run_sentinel', 0, 0, 1_000)
    expect(projectedDisk('run_sentinel', 1_000)).toBeNull()
  })

  test('Stale：超过 3×心跳间隔 ⇒ null（历史值不冒充当前值）', () => {
    seedRunnerWithDisk('run_stale', 30, 1_000_000, 1_000)
    expect(projectedDisk('run_stale', 1_000 + HEARTBEAT_OFFLINE_MS)).toBe(30) // 边界仍算新鲜
    expect(projectedDisk('run_stale', 1_000 + HEARTBEAT_OFFLINE_MS + 1)).toBeNull()
  })
})

describe('事务回滚', () => {
  test('一次 transition 里缺 newRunnerContent 导致写入抛错时，同一事务内的 job 写入也必须回滚', () => {
    // 构造一个人为场景：模拟一次 persistTransition 调用里同时有"job 变更"和"新 runner 但没给
    // content"——用手写 before/after Model 直接驱动 persistTransition，不必真的凑一个
    // reducer 事件恰好同时产生这两种变化（那种事件在当前状态机里不存在，也没必要存在，
    // 这里只是压力测试 persistTransition 本身的原子性）。
    const before = createModel(1000)
    const after: Model = {
      ...before,
      jobs: new Map(before.jobs).set('job_x', {
        id: 'job_x',
        projectId: 'prj_1',
        project: 'p',
        runnerId: null,
        status: 'waiting',
        clientEndpointId: null,
        submittedByHostname: null,
        transport: null,
        createdAt: 1000,
        promotedAt: null,
        readyAt: null,
        assignedAt: null,
        startedAt: null,
        finishedAt: null,
        leaseExpiresAt: null,
        reservationId: null,
        reservedVersion: null,
        runnerEpoch: null,
        executionId: null,
        uncertainSince: null,
        cancelRequestedAt: null,
        canceledByKind: null,
        canceledBy: null,
        cancelAckAt: null,
        cancelFenced: false,
        error: null,
        errorCode: null,
        artifacts: [],
        resultFingerprint: null,
        allocationStats: null,
        syncStats: null,
        executionStats: null,
        requiredCapabilities: [],
        tags: [],
        workspaceTag: null,
      }),
      runners: new Map(before.runners).set('run_missing_content', {
        id: 'run_missing_content',
        epoch: 1,
        maxConcurrent: 1,
        online: true,
        protocolCompatible: false,
        // T6：seed 出来的 runner 从没上报过磁盘 ⇒ 规范状态是 never-observed ⇒ null（不是 100）。
        diskFreePct: null,
        logicalCores: null,
        totalMemoryBytes: null,
        idleCpuCapacity: null,
        idleMemoryBytes: null,
        lastHeartbeatAt: 1000,
        capabilities: [],
        executorKind: 'docker',
        tags: [],
      }),
    }

    expect(() =>
      persistTransition(
        db,
        before,
        { kind: 'accepted', accepted: true, model: after },
        { newJobContent: new Map([['job_x', SAMPLE_JOB_CONTENT]]) }, // 故意不给 newRunnerContent
      ),
    ).toThrow(/newRunnerContent/)

    // 核心断言：job_x 也不应该被写进去——即便它在 job 那部分是完整合法的，
    // 因为它和 runner 那部分共享同一个 db.transaction()。
    const jobRow = db.select().from(jobsTable).all()
    const runnerRow = db.select().from(runnersTable).all()
    expect(jobRow).toHaveLength(0)
    expect(runnerRow).toHaveLength(0)
  })

  test('postWrite 抛错时，同一事务内的 job 状态更新也必须回滚（jobSecretExpiresAt 走的正是这条路）', () => {
    // reviewer 的失败路径审计发现：routes/jobs.ts 原来在 persistTransition 之后单独跑一条
    // 事务外的 jobSecretExpiresAt UPDATE，没有原子性保证。修法是把它塞进 persistTransition
    // 的 postWrite 参数，在同一个事务里执行——这条测试直接验证"postWrite 失败 ⇒ job 行的
    // 状态更新也不落地"，不是只看代码相信它在同一个 db.transaction() 回调里就够了。

    const initial = createModel(1000)
    const leasedJob = {
      id: 'job_x', projectId: 'prj_1', project: 'p', runnerId: null, status: 'leased' as const,
      clientEndpointId: null, submittedByHostname: null, transport: null,
      createdAt: 1000, promotedAt: null, readyAt: null, assignedAt: null,
      startedAt: null, finishedAt: null, leaseExpiresAt: null, reservationId: null, reservedVersion: null,
      runnerEpoch: null, executionId: null, uncertainSince: null, cancelRequestedAt: null,
        canceledByKind: null,
        canceledBy: null, cancelAckAt: null,
      cancelFenced: false, error: null, errorCode: null, artifacts: [], resultFingerprint: null,
      allocationStats: null, syncStats: null, executionStats: null,
      requiredCapabilities: [], tags: [], workspaceTag: null,
    }
    persistTransition(
      db,
      initial,
      { kind: 'accepted', accepted: true, model: { ...initial, jobs: new Map(initial.jobs).set('job_x', leasedJob) } },
      { newJobContent: new Map([['job_x', SAMPLE_JOB_CONTENT]]) },
    )
    expect(db.select().from(jobsTable).where(eq(jobsTable.id, 'job_x')).get()?.status).toBe('leased')

    // 第二次 transition：job 状态改成 succeeded，同时 postWrite 故意抛错（模拟 jobSecretExpiresAt
    // 那条 UPDATE 失败）。
    const before2 = loadModelSlice(db, { kind: 'byJobId', jobId: 'job_x' }, 2000, undefined)
    const job2 = before2.jobs.get('job_x')!
    const after2: Model = {
      ...before2,
      jobs: new Map(before2.jobs).set('job_x', { ...job2, status: 'succeeded', finishedAt: 2000 }),
    }
    const result2: TransitionResult = { kind: 'accepted', accepted: true, model: after2, jobId: 'job_x' }

    expect(() =>
      persistTransition(db, before2, result2, {
        postWrite: () => {
          throw new Error('模拟 jobSecretExpiresAt 写入失败')
        },
      }),
    ).toThrow(/模拟 jobSecretExpiresAt 写入失败/)

    // 核心断言：job 的状态更新（leased → succeeded）也必须回滚——DB 里应该还是 leased，
    // 不能出现"postWrite 失败了，但 job 已经是 succeeded"这种半成品。
    const row = db.select().from(jobsTable).where(eq(jobsTable.id, 'job_x')).get()
    expect(row?.status).toBe('leased')
    expect(row?.jobSecretExpiresAt).toBeNull()
  })
})

describe('重建等价性：manager 重启后从 DB 重建的 Model 必须与重启前逐字段一致', () => {
  test('完整场景（含 waiting 提升）：每步持久化，最后从 DB 整体重建，深度比较', () => {
    seedRunnerDirect('run_1', 1)

    const reduce = createReducer({ pickRunner: defaultPickRunner })

    // 内存里维护一份"权威" Model，用来跟重建结果比较；每一步都同步持久化。
    let authoritative = createModel(1000)
    authoritative = { ...authoritative, runners: new Map(authoritative.runners).set('run_1', {
      id: 'run_1', epoch: 1, maxConcurrent: 1, online: true, protocolCompatible: false, diskFreePct: null, logicalCores: null, totalMemoryBytes: null, idleCpuCapacity: null, idleMemoryBytes: null, lastHeartbeatAt: 1000, capabilities: [], executorKind: 'docker', tags: [],
    }) }

    function step(selector: Parameters<typeof loadModelSlice>[1], event: Parameters<typeof reduce>[1], newJobContent?: Map<string, NewJobContent>) {
      const before = loadModelSlice(db, selector, authoritative.now, undefined)
      const r = reduce(before, event)
      persistTransition(db, before, r, { newJobContent })
      // 把这一步的效果同步进"权威" Model（同样用引用差分手法：直接采用 reduce 返回的 model，
      // 因为它已经是"before 基础上打了这一步的补丁"的完整新状态）。
      authoritative = { ...authoritative, jobs: new Map([...authoritative.jobs, ...r.model.jobs]), runners: new Map([...authoritative.runners, ...r.model.runners]) }
      return r
    }

    const jobA = step({ kind: 'byProject', projectId: 'prj_1', project: 'acme-app' }, { type: 'Submit', jobId: 'job_1', projectId: 'prj_1', project: 'acme-app', }, new Map([['job_1', SAMPLE_JOB_CONTENT]]))
    expect(jobA.model.jobs.get(jobA.jobId!)!.status).toBe('leased')

    // 第二条提交：同 device+project，前驱活跃 → waiting
    const jobB = step({ kind: 'byProject', projectId: 'prj_1', project: 'acme-app' }, { type: 'Submit', jobId: 'job_2', projectId: 'prj_1', project: 'acme-app', }, new Map([['job_2', SAMPLE_JOB_CONTENT]]))
    expect(jobB.model.jobs.get(jobB.jobId!)!.status).toBe('waiting')

    step({ kind: 'byJobId', jobId: jobA.jobId! }, { type: 'RegisterReservation', jobId: jobA.jobId!, runnerId: 'run_1', reservationId: 'rsv_1', manifestVersion: 1 })
    step({ kind: 'byJobId', jobId: jobA.jobId! }, {
      type: 'Ready', jobId: jobA.jobId!, reservationId: 'rsv_1', manifestVersion: 1,
      syncStats: { mode: 'incremental', bytes: 10, files: 1 },
    })
    step({ kind: 'byRunnerId', runnerId: 'run_1' }, { type: 'Assign', runnerId: 'run_1', executionId: 'exe_1' })
    step({ kind: 'byJobId', jobId: jobA.jobId! }, { type: 'RunnerStatus', jobId: jobA.jobId!, executionId: 'exe_1', status: 'running' })

    // A 成功终态 → 触发 onJobTerminal → B 从 waiting 提升为 leased，这一切必须在
    // *同一次* step()（同一个事务）里发生，因为 reduce() 本身就是这么处理的。
    const finishA = step({ kind: 'byJobId', jobId: jobA.jobId! }, {
      type: 'RunnerResult', jobId: jobA.jobId!, executionId: 'exe_1',
      result: { status: 'succeeded', artifacts: [{ index: 0, name: 'x.apk', relativePath: 'x.apk', size: 1, sha256: 'a'.repeat(64) }], error: null, errorCode: null, executionStats: { imageBuilt: true, durationMs: 1000 } },
    })
    expect(finishA.model.jobs.get(jobA.jobId!)!.status).toBe('succeeded')
    expect(finishA.model.jobs.get(jobB.jobId!)!.status).toBe('leased') // 同一事务内被提升

    // ── 重建：模拟 manager 重启，只从 DB 读，不带任何内存状态 ──
    const rebuilt = loadModelSlice(db, { kind: 'all' }, authoritative.now, undefined)

    expect(rebuilt.jobs.size).toBe(authoritative.jobs.size)
    for (const [id, job] of authoritative.jobs) {
      expect(rebuilt.jobs.get(id), `job ${id} 重建后不一致`).toEqual(job)
    }
    expect(rebuilt.runners.size).toBe(authoritative.runners.size)
    for (const [id, runner] of authoritative.runners) {
      expect(rebuilt.runners.get(id), `runner ${id} 重建后不一致`).toEqual(runner)
    }
  })
})

describe('persistTransition 真的用 BEGIN IMMEDIATE（不是默认的 deferred）', () => {
  test('两个连到同一文件的连接，一个持有写事务时，另一个的写操作必须被拒绝/阻塞', () => {
    // 这条不经过 drizzle，直接摆弄 better-sqlite3 的原生 API——目的是独立于 model-bridge.ts
    // 的实现细节，证明"immediate 事务确实生效"这条底层机制本身是成立的，而不是只看
    // db.transaction() 的调用参数长得对不对。
    const dir = mkdtempSync(join(tmpdir(), 'forge-manager-tx-test-'))
    const path = join(dir, 'forge.db')
    try {
      const { sqlite: connA } = openDb(path)
      const connB = new BetterSqlite3(path)
      connB.pragma('busy_timeout = 50') // 短超时，测试不必等 5s 默认值

      try {
        connA.prepare('BEGIN IMMEDIATE').run()
        connA
          .prepare("INSERT INTO devices (id, hostname, os, created_at) VALUES ('dev_a', 'h', 'macos', 1)")
          .run()

        // A 持有写锁未提交时，B 的写操作必须被拒绝——这正是 manager/03 要求的互斥机制。
        // better-sqlite3 的错误消息文案是 "database is locked"，机器可判的标识在 `.code`
        // 上（'SQLITE_BUSY'），断言 code 比断言文案更不容易因为库版本升级而碎。
        let caught: NodeJS.ErrnoException | undefined
        try {
          connB.prepare("INSERT INTO devices (id, hostname, os, created_at) VALUES ('dev_b', 'h', 'macos', 1)").run()
        } catch (e) {
          caught = e as NodeJS.ErrnoException
        }
        expect(caught?.code).toBe('SQLITE_BUSY')

        connA.prepare('COMMIT').run()

        // A 提交之后，B 才能正常写入——证明刚才是锁互斥，不是别的什么错误。
        expect(() =>
          connB.prepare("INSERT INTO devices (id, hostname, os, created_at) VALUES ('dev_b', 'h', 'macos', 1)").run(),
        ).not.toThrow()
      } finally {
        connB.close()
        closeDb(connA)
      }
    } finally {
      rmSync(dir, { recursive: true, force: true })
    }
  })
})

// 【BLOCKER 回归】Selector 隐含契约：见 model-bridge.ts 里 Selector 类型定义上方的大段注释。
// 下面按"每个 Selector × 会触发提升的事件"各补至少一条，用真实 :memory: DB + defaultPickRunner
// （不是 scripted/constant picker）驱动，因为按需子集加载的 bug 恰恰只在这个组合下才会现形——
// scripted picker 根本不读 model.runners，reducer 层单测的 Model 永远是手工全量拼好的，
// 两者都天然绕开了这类"slice 不完整"的 bug。
describe('Selector 隐含契约回归：加载不完整只会静默少做一件事，不会报错', () => {
  test('byDeviceProject：全新 (device,project) 首次提交，defaultPickRunner 必须看得到闲置 runner', () => {
    // 根因：runner 表原来按"job 引用到的 runnerId"这个按需子集加载——全新 (device,project)
    // 的 jobRows 是空的，按需子集是空集，defaultPickRunner 在空 runners 里必然返回 null，
    // 把明明有闲置 runner 的请求错判成 NO_RUNNER。
    seedRunnerDirect('run_1')

    const before = loadModelSlice(db, { kind: 'byProject', projectId: 'prj_1', project: 'p' }, 1000, undefined)
    expect(before.runners.size).toBe(1) // 核心断言：runner 表不再按 job 引用裁剪

    const reduce = createReducer({ pickRunner: defaultPickRunner })
    const r = reduce(before, { type: 'Submit', jobId: 'job_1', projectId: 'prj_1', project: 'p', })
    expect(r.kind).toBe('accepted')
    expect(r.model.jobs.get(r.jobId!)!.status).toBe('leased')
    expect(r.model.jobs.get(r.jobId!)!.runnerId).toBe('run_1')
  })

  test('byJobId：终态 job 触发提升时，defaultPickRunner 必须能在全量 runner 里挑到真正闲置的那台', () => {
    // A 之前占着 run_1（唯一被 job 引用到的 runner）；run_2 从未被任何 job 引用，只在 runner
    // 表里存在。旧版按需子集加载不会带上 run_2——即便 run_1 已经离线，B 也提升不到 run_2。
    seedRunnerDirect('run_1') // lastHeartbeatAt=1000，下面在 now=1000+40s 时已经离线
    db.insert(runnersTable)
      .values({ id: 'run_2', name: 'run_2', hostname: 'run_2', httpUrl: 'http://run_2', workspaceRoot: '/srv', epoch: 1, lastHeartbeatAt: 39_000, createdAt: 1000 })
      .run() // run_2 心跳新鲜，在线

    const reduce = createReducer({ pickRunner: defaultPickRunner })

    function step(selector: Parameters<typeof loadModelSlice>[1], event: Parameters<typeof reduce>[1]) {
      const before = loadModelSlice(db, selector, 1000, undefined)
      const r = reduce(before, event)
      persistTransition(db, before, r, { newJobContent: new Map([['job_a', SAMPLE_JOB_CONTENT], ['job_b', SAMPLE_JOB_CONTENT]]) })
      return r
    }

    // 把 A 一路推到 running（RunnerResult 要求 status ∈ {assigned,running}）。pick-first 下 B 提交时
    // run_1 已在跑 project p（busyWithProject 跳过），defaultPickRunner 直接派到闲置的 run_2——
    // 这本身就是「byJobId/byProject 加载全量 runner」才能做到的负载均衡（见下面 runners.size===2）。
    step({ kind: 'byProject', projectId: 'prj_1', project: 'p' }, { type: 'Submit', jobId: 'job_a', projectId: 'prj_1', project: 'p', })
    step({ kind: 'byJobId', jobId: 'job_a' }, { type: 'RegisterReservation', jobId: 'job_a', runnerId: 'run_1', reservationId: 'rsv_1', manifestVersion: 1 })
    step({ kind: 'byJobId', jobId: 'job_a' }, {
      type: 'Ready', jobId: 'job_a', reservationId: 'rsv_1', manifestVersion: 1,
      syncStats: { mode: 'incremental', bytes: 0, files: 0 },
    })
    step({ kind: 'byRunnerId', runnerId: 'run_1' }, { type: 'Assign', runnerId: 'run_1', executionId: 'exe_1' })
    step({ kind: 'byJobId', jobId: 'job_a' }, { type: 'RunnerStatus', jobId: 'job_a', executionId: 'exe_1', status: 'running' })
    const b = step({ kind: 'byProject', projectId: 'prj_1', project: 'p' }, { type: 'Submit', jobId: 'job_b', projectId: 'prj_1', project: 'p', })
    expect(b.model.jobs.get('job_b')!.status).toBe('leased')
    expect(b.model.jobs.get('job_b')!.runnerId).toBe('run_2') // run_1 已在跑 p，派到闲置 run_2
    expect(loadModelSlice(db, { kind: 'byJobId', jobId: 'job_a' }, 1000, undefined).jobs.get('job_a')!.status).toBe('running')

    const now = 1000 + 40_000 // run_1 心跳早已超过 30s 阈值，判定离线；run_2 仍在线
    const beforeTerm = loadModelSlice(db, { kind: 'byJobId', jobId: 'job_a' }, now, undefined)
    expect(beforeTerm.runners.size).toBe(2) // 核心断言：run_2 也在 slice 里，即便从没被任何 job 引用

    const reduceReal = createReducer({ pickRunner: defaultPickRunner })
    const finishA = reduceReal(beforeTerm, {
      type: 'RunnerResult', jobId: 'job_a', executionId: 'exe_1',
      result: { status: 'succeeded', artifacts: [], error: null, errorCode: null, executionStats: { imageBuilt: false, durationMs: 1 } },
    })
    persistTransition(db, beforeTerm, finishA)

    expect(finishA.model.jobs.get('job_a')!.status).toBe('succeeded')
    // job_b 是 leased（不是 waiting peer），不在 byJobId(job_a) 的 slice 里——单独从 DB 读回验证它
    // 仍在 run_2 上 leased（A 的终态不影响它）。提升路径（waiting→leased）由 byRunnerId 测试覆盖。
    const jobB = loadModelSlice(db, { kind: 'byJobId', jobId: 'job_b' }, now, undefined).jobs.get('job_b')
    expect(jobB!.status).toBe('leased')
    expect(jobB!.runnerId).toBe('run_2') // 离线的 run_1 不该被选中
  })

  test('byRunnerId：一台 runner 同时跑两个不同 (runnerId, project) 的活跃 job，Heartbeat 触发 RUNNER_RESTARTED 后两组各自的 waiting 都要被提升（不能假设只有一组）', () => {
    db.insert(runnersTable)
      .values({ id: 'run_1', name: 'run_1', hostname: 'run_1', httpUrl: 'http://run_1', workspaceRoot: '/srv', maxConcurrent: 2, epoch: 1, lastHeartbeatAt: 1000, createdAt: 1000 })
      .run()

    const reduce = createReducer({ pickRunner: defaultPickRunner })
    const content = new Map(
      ['job_a', 'job_aw', 'job_c', 'job_cw'].map((id) => [id, SAMPLE_JOB_CONTENT]),
    )
    function step(selector: Parameters<typeof loadModelSlice>[1], event: Parameters<typeof reduce>[1]) {
      const before = loadModelSlice(db, selector, 1000, undefined)
      const r = reduce(before, event)
      persistTransition(db, before, r, { newJobContent: content })
      return r
    }

    // 把 A/C 各自一路推到 running（Heartbeat 的 RUNNER_RESTARTED 分支只认 assigned/running），
    // 每组再各提交一条 waiting 同伴——两组都落在同一台 run_1 上（maxConcurrent=2 才装得下
    // 两组同时活跃；各自的 waiting 同伴因 busyWithProject 跳过 run_1 而落 waiting）。
    function driveToRunning(projectId: string, project: string, jobId: string, reservationId: string, executionId: string) {
      step({ kind: 'byProject', projectId, project }, { type: 'Submit', jobId, projectId, project, })
      step({ kind: 'byJobId', jobId }, { type: 'RegisterReservation', jobId, runnerId: 'run_1', reservationId, manifestVersion: 1 })
      step({ kind: 'byJobId', jobId }, { type: 'Ready', jobId, reservationId, manifestVersion: 1, syncStats: { mode: 'incremental', bytes: 0, files: 0 } })
      step({ kind: 'byRunnerId', runnerId: 'run_1' }, { type: 'Assign', runnerId: 'run_1', executionId })
      step({ kind: 'byJobId', jobId }, { type: 'RunnerStatus', jobId, executionId, status: 'running' })
    }

    driveToRunning('prj_1', 'p1', 'job_a', 'rsv_a', 'exe_a')
    step({ kind: 'byProject', projectId: 'prj_1', project: 'p1' }, { type: 'Submit', jobId: 'job_aw', projectId: 'prj_1', project: 'p1', })
    driveToRunning('prj_2', 'p2', 'job_c', 'rsv_c', 'exe_c')
    step({ kind: 'byProject', projectId: 'prj_2', project: 'p2' }, { type: 'Submit', jobId: 'job_cw', projectId: 'prj_2', project: 'p2', })

    expect(loadModelSlice(db, { kind: 'byJobId', jobId: 'job_a' }, 1000, undefined).jobs.get('job_a')!.status).toBe('running')
    expect(loadModelSlice(db, { kind: 'byJobId', jobId: 'job_aw' }, 1000, undefined).jobs.get('job_aw')!.status).toBe('waiting')
    expect(loadModelSlice(db, { kind: 'byJobId', jobId: 'job_c' }, 1000, undefined).jobs.get('job_c')!.status).toBe('running')
    expect(loadModelSlice(db, { kind: 'byJobId', jobId: 'job_cw' }, 1000, undefined).jobs.get('job_cw')!.status).toBe('waiting')

    const beforeHb = loadModelSlice(db, { kind: 'byRunnerId', runnerId: 'run_1' }, 1000, undefined)
    // 核心断言：一次加载就能看到两组各自的 waiting 同伴，不是只看到活跃 job 那两条。
    expect([...beforeHb.jobs.keys()].sort()).toEqual(['job_a', 'job_aw', 'job_c', 'job_cw'])

    const hb = reduce(beforeHb, { type: 'Heartbeat', runnerId: 'run_1', epoch: 2, activeJobs: [] })
    expect(hb.kind).toBe('accepted')
    persistTransition(db, beforeHb, hb)

    expect(hb.model.jobs.get('job_a')!.status).toBe('failed')
    expect(hb.model.jobs.get('job_a')!.errorCode).toBe('RUNNER_RESTARTED')
    expect(hb.model.jobs.get('job_c')!.status).toBe('failed')
    expect(hb.model.jobs.get('job_c')!.errorCode).toBe('RUNNER_RESTARTED')
    // 两组各自的 waiting 都要被提升——不是只提升其中一组。
    expect(hb.model.jobs.get('job_aw')!.status).toBe('leased')
    expect(hb.model.jobs.get('job_cw')!.status).toBe('leased')

    // 落盘之后重新按 all 读回来，确认不是只在内存 Model 里对、DB 里没写对。
    const reloaded = loadModelSlice(db, { kind: 'all' }, 1000, undefined)
    expect(reloaded.jobs.get('job_aw')!.status).toBe('leased')
    expect(reloaded.jobs.get('job_cw')!.status).toBe('leased')
  })

  test('byProject：别的 project 占满 run_1 后，新 project 的提交必须落到闲置的 run_2（负载均衡）', () => {
    // 【根因】jobs 表按 (projectId,project) 裁剪加载，而 defaultPickRunner 判断"这台 runner
    // 忙不忙"用的 activeJobCount() 是**遍历 model.jobs 数占槽 job 的条数**。别的 project 的 job
    // 根本不在这个 slice 里，于是每台 runner 在每个 project 眼里都是空闲的——多 project 并发时所有
    // 人都挤到同一台，其余 runner 全程闲置。
    //
    // 这正是本文件顶上那段注释说的失败形态："加载不完整只会静默少做一件事，不会报错"。
    // 少做的那件事就是负载均衡：功能上每个构建最后都能跑完（挤在一台上排队而已），所以
    // 不会有任何报错或告警，只有吞吐变成 1/N。
    //
    // 真实复现（#38，example-org 两台 runner）：两个 project 同时提交，两个 job 都被派给
    // runner-linux-1，串行跑了 65s + 124s，runner-linux-2 全程 0 负载。
    ensureProject(db, 'prj_A', 'pA', 1000)
    ensureProject(db, 'prj_B', 'pB', 1000)
    seedRunnerDirect('run_1')
    seedRunnerDirect('run_2')

    const reduce = createReducer({ pickRunner: defaultPickRunner })

    // project A 先提交，占住其中一台（两台都闲时 picker 取排序后的第一台）
    const beforeA = loadModelSlice(db, { kind: 'byProject', projectId: 'prj_A', project: 'pA' }, 1000, undefined)
    const rA = reduce(beforeA, { type: 'Submit', jobId: 'job_a', projectId: 'prj_A', project: 'pA', })
    expect(rA.kind).toBe('accepted')
    persistTransition(db, beforeA, rA, { newJobContent: new Map([['job_a', SAMPLE_JOB_CONTENT]]) })
    const runnerOfA = rA.model.jobs.get('job_a')!.runnerId!
    // leased 属于 SLOT_OCCUPYING_STATUSES，所以这一刻 runnerOfA 已经满了（maxConcurrent=1）
    expect(rA.model.jobs.get('job_a')!.status).toBe('leased')

    // project B 再提交：另一 project 已经把 runnerOfA 占满，必须换到闲置的那台
    const beforeB = loadModelSlice(db, { kind: 'byProject', projectId: 'prj_B', project: 'pB' }, 1000, undefined)
    // 核心断言①：foreign slot holder 不进 reducer jobs，但必须进入 picker-only 视图，否则
    // picker 无从判断忙闲。
    expect([...beforeB.jobs.values()].some((j) => j.runnerId === runnerOfA)).toBe(false)
    expect(beforeB.slotHolders?.some((j) => j.runnerId === runnerOfA)).toBe(true)

    const rB = reduce(beforeB, { type: 'Submit', jobId: 'job_b', projectId: 'prj_B', project: 'pB', })
    expect(rB.kind).toBe('accepted')
    // 核心断言②：两台 runner 各承一个，而不是都挤在同一台上
    expect(rB.model.jobs.get('job_b')!.runnerId).not.toBe(runnerOfA)
    expect(rB.model.jobs.get('job_b')!.status).toBe('leased')
  })
})

describe('#113 回归：旧 job 记录（config 缺 relay 字段）走真实读路径不崩溃', () => {
  test('loadModelSlice 读回一个 #36 之前落库的旧 job（config 无 relay），不抛 TypeError，能力视为空', () => {
    // 用裸 SQL 插入一条「旧形状」job——config JSON 里没有 relay 键，绕开 drizzle 的
    // $type<JobConfig>() 类型约束（TS 层面 relay 是必填，但 #36 之前的历史行运行时就是没有）。
    const oldConfig = JSON.stringify({
      mounts: [],
      dockerArgs: {},
      env: {},
      sync: { exclude: ['.git/'] },
      image: { source: 'dockerfile', dockerfile: 'docker/Dockerfile' },
      // 刻意没有 relay 键
    })
    sqlite
      .prepare(
        `INSERT INTO jobs (id, project_id, project, command, artifacts, image_tag, config, sync_rules_hash, status, job_secret, created_at)
         VALUES ('job_old', 'prj_1', 'p', '[]', '[]', 'img:tag', ?, 'sha256:aaa', 'succeeded', 'js_old', 1000)`,
      )
      .run(oldConfig)

    // 走真实读路径 rowToJob → requiredCapabilities(row.config)。#113 之前这里会抛
    // TypeError（config.relay undefined），把 POST /v1/builds 打成 500。
    const model = loadModelSlice(db, { kind: 'byJobId', jobId: 'job_old' }, 2000, undefined)
    const job = model.jobs.get('job_old')
    expect(job).toBeDefined()
    expect(job!.requiredCapabilities).toEqual([])
  })
})

/**
 * 建一份「只应用到某条迁移为止」的临时迁移目录——从真实 `drizzle/meta/_journal.json`
 * 截到指定 tag（含），把对应的 `.sql` 文件一并拷过去。drizzle-orm 的 `migrate()` 只按
 * `journal.entries[].when` 与库里最后一条已应用记录的 `created_at` 比较大小来决定"这条
 * 要不要跑"（`sqlite-core/dialect.js::migrate`，不是按文件名/hash 逐条比对是否存在）——
 * 所以先对着这份"截断到 N"的临时目录跑一次、再对着真实的完整目录跑第二次，第二次会
 * 精确地只应用真实目录里 `when` 更大的那些条目，等价于真实部署"迁移文件一条条落地"的
 * 时间顺序，不需要也不应该去猜 drizzle 内部记账表的私有格式。
 */
function buildMigrationsFolderFrozenAt(tag: string): string {
  const journal: { entries: { idx: number; tag: string; when: number; version: string; breakpoints: boolean }[] } =
    JSON.parse(readFileSync(join(MIGRATIONS_FOLDER, 'meta', '_journal.json'), 'utf-8'))
  const cutoff = journal.entries.findIndex((e) => e.tag === tag)
  if (cutoff === -1) {
    throw new Error(`journal 里找不到 tag=${tag}——测试固定住的迁移名跟仓库当前迁移链对不上了`)
  }
  const truncated = { version: '6', dialect: 'sqlite', entries: journal.entries.slice(0, cutoff + 1) }

  const dir = mkdtempSync(join(tmpdir(), 'forge-manager-migrations-frozen-'))
  mkdirSync(join(dir, 'meta'), { recursive: true })
  writeFileSync(join(dir, 'meta', '_journal.json'), JSON.stringify(truncated))
  for (const entry of truncated.entries) {
    writeFileSync(join(dir, `${entry.tag}.sql`), readFileSync(join(MIGRATIONS_FOLDER, `${entry.tag}.sql`)))
  }
  return dir
}

// 🔴 blocker 回归（2026-09-06，reviewer 复核 87dfb57 抓出）：`manager/src/lib/tags.ts::
// jobTagsFromConfig` 从 `config.tags ?? []` 改成直接 `return config.tags` 之后，
// "历史行没有 tags 键"这件事必须**真的被一次数据迁移修好**，不能只是文档/commit message
// 里的一句"部署时会执行"——那句话本身不构成任何保证，且这个仓库已经为同一类问题吃过一次
// 亏（`lib/capabilities.ts` 的 `config.relay?.enabled`，#36/#113，走的是"留着防御代码"这条
// 路，两条路径都合法，但这次团队选的是"改数据、删防御"，选了就要把数据那半真的做出来）。
//
// 这条测试不测"迁移 SQL 语句本身对不对"（那是纯 SQL，读 0025_job_tags_backfill.sql 就能
// 看懂），测的是**接线**：0024 这个文件真的在 journal 里、真的会被 `migrate()` 应用、
// 应用之后历史行真的能被 `loadModelSlice`（几乎所有请求路径都会走）正常读出，不抛
// TypeError。跟 `#113` 那条测试同源但方向相反——那条测的是"防御性代码让历史行不崩"，
// 这条测的是"迁移让历史行不再是历史行"。
describe('0024 迁移回归：历史 job（config 缺 tags 键）经迁移补齐后可被正常读出', () => {
  test('冻结在 0023 的库插入一条无 tags 键的历史行，跑完 0024 后 tags 变成 []，loadModelSlice 不抛错', () => {
    const frozenDir = buildMigrationsFolderFrozenAt('0024_runner_tags')
    const { sqlite: frozenSqlite, db: frozenDb } = openDb(':memory:', { skipMigrate: true })
    try {
      // 第一步：把库精确推进到"0023 应用完、0024 还没落地"的状态——这正是 438 条生产
      // 历史 job 部署 0024 之前的真实形状。
      migrate(frozenDb, { migrationsFolder: frozenDir })

      ensureProject(frozenDb, 'prj_tags_backfill', 'p', 1000)
      const oldConfig = JSON.stringify({
        mounts: [],
        dockerArgs: {},
        env: {},
        sync: { exclude: [] },
        image: { source: 'registry', image: 'img:latest' },
        relay: { enabled: false, role: 'client' },
        // 刻意没有 tags 键——0023 只加了列的 zod 默认值，不会给已经落库的历史行补字段。
      })
      frozenSqlite
        .prepare(
          `INSERT INTO jobs (id, project_id, project, command, artifacts, image_tag, config, sync_rules_hash, status, job_secret, created_at)
           VALUES ('job_pre0024', 'prj_tags_backfill', 'p', '[]', '[]', 'img:tag', ?, 'sha256:aaa', 'succeeded', 'js_pre0024', 1000)`,
        )
        .run(oldConfig)

      // 反证：0024 落地之前，这一行在数据库里确实没有 tags 键——不是测试摆设，是真实的
      // "迁移前"状态，下面断言的对比才有意义。
      const beforeRow = frozenSqlite.prepare('SELECT config FROM jobs WHERE id = ?').get('job_pre0024') as { config: string }
      expect(JSON.parse(beforeRow.config)).not.toHaveProperty('tags')

      // 第二步：对着真实的、包含 0024 的完整迁移目录再跑一次——等价于"这台机器现在
      // 部署了带 0024 的新版 manager"。0000～0023 已经记过账（when 不再更大），只有
      // 0024 会真正执行。
      migrate(frozenDb, { migrationsFolder: MIGRATIONS_FOLDER })

      const afterRow = frozenSqlite.prepare('SELECT config FROM jobs WHERE id = ?').get('job_pre0024') as { config: string }
      expect(JSON.parse(afterRow.config)).toHaveProperty('tags', [])

      // 走真实读路径——#113 那条测试验证的同一条路径，这里换成验证 tags 而不是 relay。
      const model = loadModelSlice(frozenDb, { kind: 'byJobId', jobId: 'job_pre0024' }, 2000, undefined)
      const job = model.jobs.get('job_pre0024')
      expect(job).toBeDefined()
      expect(job!.tags).toEqual([])
    } finally {
      closeDb(frozenSqlite)
      rmSync(frozenDir, { recursive: true, force: true })
    }
  })

  test('反证：0024 迁移可以在同一个库上安全重复执行（幂等）——不会覆盖已经有 tags 的行', () => {
    const frozenDir = buildMigrationsFolderFrozenAt('0024_runner_tags')
    const { sqlite: frozenSqlite, db: frozenDb } = openDb(':memory:', { skipMigrate: true })
    try {
      migrate(frozenDb, { migrationsFolder: frozenDir })
      ensureProject(frozenDb, 'prj_idempotent', 'p', 1000)
      frozenSqlite
        .prepare(
          `INSERT INTO jobs (id, project_id, project, command, artifacts, image_tag, config, sync_rules_hash, status, job_secret, created_at)
           VALUES ('job_has_tags', 'prj_idempotent', 'p', '[]', '[]', 'img:tag', ?, 'sha256:aaa', 'succeeded', 'js_has_tags', 1000)`,
        )
        .run(JSON.stringify({ mounts: [], dockerArgs: {}, env: {}, sync: { exclude: [] }, image: { source: 'registry', image: 'img:latest' }, relay: { enabled: false, role: 'client' }, tags: ['macos'] }))

      migrate(frozenDb, { migrationsFolder: MIGRATIONS_FOLDER })
      const row = frozenSqlite.prepare('SELECT config FROM jobs WHERE id = ?').get('job_has_tags') as { config: string }
      expect(JSON.parse(row.config).tags).toEqual(['macos'])
    } finally {
      closeDb(frozenSqlite)
      rmSync(frozenDir, { recursive: true, force: true })
    }
  })
})

// 2026-09-09（forge-deploy skill「部署 manager 之前检查迁移 when」的高危前置，用户点名要求
// runner tags 可编辑功能引入了当时的 0027 迁移）：0023/0024 那次真实事故是"when 撞了 ⇒
// 后加的那条被静默跳过 ⇒ 而 `__drizzle_migrations` 的 created_at 照样推进，事后查迁移表会
// 看到『一条不落全跑了』，而那个列根本不在"。
//
// 🔴 2026-09-18（docs/design/39 阶段 1，T1-14 的 0035）**重锚**：这对 A/B 原来锚在 0027
// （runners 新增 reported_tags/tags_managed_by_manager/tags_managed_at）上。0035 把那三列
// 删掉之后，0027 的产物在完整迁移链上**不再存在** ⇒ 原来那对结构上不可能再通过
// （实测失败信息就是 `no such column: "reported_tags"`）。
// ⚠️ 但它们测的**不是 0027 本身**，是「**`when` 严格递增**」这个**机制**——机制与锚在哪条
// 迁移上无关 ⇒ 原样搬到当前最新的 0035 上，守卫强度不变：
//   **A（反证）** when 撞车 ⇒ 0035 被静默跳过 ⇒ 三列【还在】；
//   **B′（正例）** when 正确 ⇒ 0035 执行 ⇒ 三列【被删】，且 `tags` 列的值原样保留。
// 🔴 **被删掉的两条（原 B/B2：0027 把 reported_tags 回填成迁移前的 tags 值）不是"被削弱"，
// 是它们守的产物已经不存在了**——`reported_tags` 这一列已随 0035 删除，测不了。
// 删除原因就写在这里，**别把它当成一次覆盖丢失**（§㊹：改最显眼的那份）。
// ⚠️ A 的"正例"原来是 B，但 B 的断言对象（reported_tags 列）已被删除 ⇒ 正例**重建**为 B′，
// 断言对象换成 0035 的产物（三列消失）+ `tags` 列不受影响（docs/design/39 §5.2 第 2 条红线：
// `job.tags ⊆ runner.tags`，把 tags 清空不是"更宽松"而是改变调度行为）。
describe('0035 迁移（runner tags 单一真相源）：`when` 严格递增才有效——A/B 对照', () => {
  // 🔴 断言必须落在**非默认值**上：`tags` 显式传一个非空值（不能让测试行"恰好"落在默认值 [] 上
  // ——那样即使 DROP 顺带把 tags 也重置了，断言也会因为"两边都是 []"而误判通过，属于 §㊸
  // 那种"更笨的实现也能过"的假阳性）。这条纪律是从原 B 的注释继承下来的。
  function insertRunnerWithTags(sqlite: Database.Database, id: string, tags: string[] = ['acme-app-android', 'linux']) {
    sqlite
      .prepare(
        `INSERT INTO runners (id, name, hostname, http_url, workspace_root, created_at, tags)
         VALUES (?, ?, 'h', 'http://127.0.0.1:7979', '/srv/forge', 1000, ?)`,
      )
      .run(id, id, JSON.stringify(tags))
  }

  test('B′（正例）：when 正确时，冻结在 0034 的库跑完 0035 后三列被删、`tags` 列的值原样保留', () => {
    const frozenDir = buildMigrationsFolderFrozenAt('0034_jobs_hidden_at')
    const { sqlite: frozenSqlite, db: frozenDb } = openDb(':memory:', { skipMigrate: true })
    try {
      migrate(frozenDb, { migrationsFolder: frozenDir })
      insertRunnerWithTags(frozenSqlite, 'run_pre0035', ['acme-app-android', 'linux'])

      // 反证前提：0035 落地之前，这三列在表结构里确实存在——不是测试摆设，下面"被删"的断言
      // 才有对比对象。（跟原 B 的 `not.toContain` 方向相反，因为锚从"加列"换成了"删列"。）
      const beforeCols = (frozenSqlite.prepare('PRAGMA table_info(runners)').all() as { name: string }[]).map((c) => c.name)
      expect(beforeCols).toContain('reported_tags')
      expect(beforeCols).toContain('tags_managed_by_manager')
      expect(beforeCols).toContain('tags_managed_at')

      // 对着真实的、包含 0035 的完整迁移目录再跑一次——等价于"这台机器现在部署了带 0035 的
      // 新版 manager"。0000～0034 已经记过账（when 不再更大），只有 0035 会真正执行。
      migrate(frozenDb, { migrationsFolder: MIGRATIONS_FOLDER })

      const afterCols = (frozenSqlite.prepare('PRAGMA table_info(runners)').all() as { name: string }[]).map((c) => c.name)
      expect(afterCols).not.toContain('reported_tags')
      expect(afterCols).not.toContain('tags_managed_by_manager')
      expect(afterCols).not.toContain('tags_managed_at')

      // 🔴 核心断言（docs/design/39 §5.2 第 2 条）：DROP 三列**不许顺带动 `tags`**。
      // `tags` 是调度真正读取的列，被清空不是"更宽松"而是"这台机器接不到任何声明了 tags 的
      // 构建"——一个"统一来源"顺手实现成"重置成空集合"的笨实现会在这条上变红。
      const row = frozenSqlite.prepare('SELECT tags FROM runners WHERE id = ?').get('run_pre0035') as { tags: string }
      expect(JSON.parse(row.tags)).toEqual(['acme-app-android', 'linux'])
    } finally {
      closeDb(frozenSqlite)
      rmSync(frozenDir, { recursive: true, force: true })
    }
  })

  test('A（反证）：when 冲突（等于上一条迁移的 when）时，0035 被静默跳过，三列仍在——证明 B′ 的通过不是巧合', () => {
    // 复刻 0023/0024 那次真实事故的构造方式：拿完整 journal，把 0035 的 when 改成
    // 不大于 0034 的值，其它全部原样保留（含 0035.sql 文件本身——脚本正确，只是 when 撞了）。
    const journal: { entries: { idx: number; tag: string; when: number; version: string; breakpoints: boolean }[] } = JSON.parse(
      readFileSync(join(MIGRATIONS_FOLDER, 'meta', '_journal.json'), 'utf-8'),
    )
    const idx0034 = journal.entries.findIndex((e) => e.tag === '0034_jobs_hidden_at')
    const idx0035 = journal.entries.findIndex((e) => e.tag === '0035_runner_tags_single_source')
    const entry0034 = journal.entries[idx0034]
    if (!entry0034) throw new Error('journal 里找不到 0034——测试固定住的迁移名跟仓库当前迁移链对不上了')
    expect(idx0034).toBeGreaterThanOrEqual(0)
    expect(idx0035).toBeGreaterThan(idx0034)
    const conflicting = {
      version: '6',
      dialect: 'sqlite',
      entries: journal.entries.map((e, i) => (i === idx0035 ? { ...e, when: entry0034.when } : e)),
    }

    const conflictDir = mkdtempSync(join(tmpdir(), 'forge-manager-migrations-conflict-'))
    mkdirSync(join(conflictDir, 'meta'), { recursive: true })
    writeFileSync(join(conflictDir, 'meta', '_journal.json'), JSON.stringify(conflicting))
    for (const entry of conflicting.entries) {
      writeFileSync(join(conflictDir, `${entry.tag}.sql`), readFileSync(join(MIGRATIONS_FOLDER, `${entry.tag}.sql`)))
    }

    const frozenDir = buildMigrationsFolderFrozenAt('0034_jobs_hidden_at')
    const { sqlite: frozenSqlite, db: frozenDb } = openDb(':memory:', { skipMigrate: true })
    try {
      migrate(frozenDb, { migrationsFolder: frozenDir })
      insertRunnerWithTags(frozenSqlite, 'run_conflict')

      // 用 when 被人为撞车的目录去跑——drizzle 只比 journal 的 when 跟库里已应用的
      // 最大 created_at，when 不严格更大就静默跳过，不报错、不留痕迹。
      migrate(frozenDb, { migrationsFolder: conflictDir })

      const afterCols = (frozenSqlite.prepare('PRAGMA table_info(runners)').all() as { name: string }[]).map((c) => c.name)
      expect(afterCols).toContain('reported_tags')
      expect(afterCols).toContain('tags_managed_by_manager')
      expect(afterCols).toContain('tags_managed_at')
    } finally {
      closeDb(frozenSqlite)
      rmSync(frozenDir, { recursive: true, force: true })
      rmSync(conflictDir, { recursive: true, force: true })
    }
  })
})

// 【BLOCKER 回归，457fc96 遗留的另一半】457fc96 把 selector 键从 (deviceId,project) 改成了
// (deviceId 删掉，只剩 project)，但调用方手里明明拿着权威的 projectId（鉴权已经解出来了）
// ——三处 loader 只拿 project 这个客户端自由字符串去查库，projectId 那一半没有传进来、
// 也没有参与 where 条件。`jobs.project` 没有唯一约束（schema.ts:127 裸 text().notNull()），
// 真正唯一的是 `projects.name`（schema.ts:34 的 uniqueIndex）——两者不是一回事，同名不同租户
// 完全合法（例如两个不同 project token 各自提交 project:"app" 的构建）。
//
// 【第三处，2026-09-04 补】team-lead 只点名了 byProject/byJobId 两处，第三处
// `loadRunnerJobsAndTheirWaitingPeers`（byRunnerId selector）是复核时摊开全部调用点才
// 发现的同类缺陷（§67：先 grep 出全部 N 处看它们一不一样，不要逐个审查）——它的发作方式
// 不太一样：分组用 `job.project` 当 Map key，两个不同 projectId、同名 project 的活跃 job
// 会折叠成一组，紧接着的 peers 查询又只按 project 名字过滤，可能把另一个租户的同名
// waiting job 提升到这台 runner 上执行。修法同样是换成 projectId 参与过滤（这里用嵌套
// Map 分组，理由见该函数上方注释）。
//
// 下面三条测试直接摆两个不同 projectId、相同 project 字符串的 job，证明"跨 project 隔离在
// 特定条件下失效"——按本仓库纪律，这三条测试在修复前必须先跑红，修复后再验证转绿。
describe('跨 project 隔离：projectId 不同、project 名字相同时，loader 不能互相泄漏', () => {
  function seedJobDirect(id: string, projectId: string, project: string, status: string) {
    sqlite
      .prepare(
        `INSERT INTO jobs (id, project_id, project, command, artifacts, image_tag, config, sync_rules_hash, status, job_secret, created_at)
         VALUES (?, ?, ?, '[]', '[]', 'img:tag', ?, 'sha256:aaa', ?, 'js_test', 1000)`,
      )
      .run(id, projectId, project, JSON.stringify(SAMPLE_JOB_CONTENT.config), status)
  }

  test('byProject selector：prj_2 提交同名 project 时，不能把 prj_1 名下的同名 waiting job 当成"自己的"加载进来', () => {
    // 两个不同租户（prj_1、prj_2，beforeEach 已建好），都用了 project 名字 "shared"——
    // 这在真实世界完全合法（client 自己起的名字，不同 token 互不知道对方叫什么）。
    seedJobDirect('job_tenant1', 'prj_1', 'shared', 'waiting')
    seedJobDirect('job_tenant2', 'prj_2', 'shared', 'waiting')

    // prj_2 提交/查询自己的 "shared" 分组，loader 必须只看到 job_tenant2，看不到 job_tenant1
    // ——两者状态都是 waiting（非占槽），不会被"foreign slot holders"那条全局查询捎带上。
    const slice = loadModelSlice(db, { kind: 'byProject', projectId: 'prj_2', project: 'shared' }, 1000, undefined)
    expect(slice.jobs.has('job_tenant2')).toBe(true)
    expect(slice.jobs.has('job_tenant1')).toBe(false) // 核心断言：跨租户不能互相看见
  })

  test('byJobId selector：目标 job 的 waiting 同伴按 project 提升时，不能捎带上另一个 projectId 下同名的 waiting job', () => {
    // job_target 是 prj_1 下 "shared" 分组里的目标 job；job_peer_same_tenant 是它的真实同伴
    // （同 projectId、同 project 名）；job_peer_other_tenant 同名但属于 prj_2——不该被当成同伴。
    seedJobDirect('job_target', 'prj_1', 'shared', 'leased')
    seedJobDirect('job_peer_same_tenant', 'prj_1', 'shared', 'waiting')
    seedJobDirect('job_peer_other_tenant', 'prj_2', 'shared', 'waiting')

    const slice = loadModelSlice(db, { kind: 'byJobId', jobId: 'job_target' }, 1000, undefined)
    expect(slice.jobs.has('job_target')).toBe(true)
    expect(slice.jobs.has('job_peer_same_tenant')).toBe(true)
    expect(slice.jobs.has('job_peer_other_tenant')).toBe(false) // 核心断言：不能跨租户捎带 waiting 同伴
  })

  test('byRunnerId selector：一台 runner 上活跃 job 终态提升时，不能捎带上另一个 projectId 下同名的 waiting job', () => {
    // run_1 上有一个 prj_1/"shared" 的活跃 job（running，会被 Heartbeat 的 RUNNER_RESTARTED
    // 分支判定终态）；prj_2 名下同名 "shared" 有一条完全无关的 waiting job（不在 run_1 上跑
    // 过任何东西，纯粹因为同名而可能被旧代码误捎带）。
    seedRunnerDirect('run_1')
    sqlite
      .prepare(
        `INSERT INTO jobs (id, project_id, project, runner_id, command, artifacts, image_tag, config, sync_rules_hash, status, job_secret, created_at)
         VALUES ('job_active_tenant1', 'prj_1', 'shared', 'run_1', '[]', '[]', 'img:tag', ?, 'sha256:aaa', 'running', 'js_test', 1000)`,
      )
      .run(JSON.stringify(SAMPLE_JOB_CONTENT.config))
    seedJobDirect('job_waiting_tenant1', 'prj_1', 'shared', 'waiting') // 真实同伴
    seedJobDirect('job_waiting_tenant2', 'prj_2', 'shared', 'waiting') // 另一租户，同名，不该被捎带

    const slice = loadModelSlice(db, { kind: 'byRunnerId', runnerId: 'run_1' }, 1000, undefined)
    expect(slice.jobs.has('job_active_tenant1')).toBe(true)
    expect(slice.jobs.has('job_waiting_tenant1')).toBe(true)
    expect(slice.jobs.has('job_waiting_tenant2')).toBe(false) // 核心断言：不能跨租户捎带 waiting 同伴
  })

  test('性能回归：byProject 加载 2,500 条历史终态 job 应呈线性耗时（无 O(N^2) Map 拷贝）', () => {
    const total = 2500
    const cfg = JSON.stringify(SAMPLE_JOB_CONTENT.config)
    const insert = sqlite.prepare(
      `INSERT INTO jobs (id, project_id, project, command, artifacts, image_tag, config, sync_rules_hash, status, job_secret, created_at)
       VALUES (?, 'prj_1', 'perf-project', '[]', '[]', 'img:tag', ?, 'sha256:aaa', 'succeeded', 'js_test', ?)`,
    )
    const seedMany = sqlite.transaction(() => {
      for (let i = 0; i < total; i++) {
        insert.run(`job_perf_${i}`, cfg, 1000 + i)
      }
    })
    seedMany()

    const startedAt = performance.now()
    const slice = loadModelSlice(db, { kind: 'byProject', projectId: 'prj_1', project: 'perf-project' }, 10_000, undefined)
    const elapsedMs = performance.now() - startedAt

    expect(slice.jobs.size).toBe(total)
    expect(slice.jobs.has('job_perf_0')).toBe(true)
    expect(slice.jobs.has(`job_perf_${total - 1}`)).toBe(true)
    expect(elapsedMs).toBeLessThan(1000)
  })
})

describe('0041 迁移回归：历史 runner 行经迁移补齐维护与优雅退出列后可正常读写', () => {
  test('冻结在 0040 的库插入一条历史 runner 行，跑完 0041 后新增 5 列默认为 null 且可正常调度', () => {
    const frozenDir = buildMigrationsFolderFrozenAt('0040_plugin_releases')
    const { sqlite: frozenSqlite, db: frozenDb } = openDb(':memory:', { skipMigrate: true })
    try {
      migrate(frozenDb, { migrationsFolder: frozenDir })

      frozenSqlite
        .prepare(
          `INSERT INTO runners (id, name, hostname, http_url, workspace_root, last_heartbeat_at, created_at)
           VALUES ('run_pre0041', 'runner-linux-1', 'gl1.local', 'http://127.0.0.1:7979', '/srv/forge', 1000, 1000)`,
        )
        .run()

      migrate(frozenDb, { migrationsFolder: MIGRATIONS_FOLDER })

      const row = frozenSqlite
        .prepare(
          `SELECT maintenance_until, maintenance_reason, maintenance_start_epoch, graceful_shutdown_until, graceful_shutdown_epoch
           FROM runners WHERE id = 'run_pre0041'`,
        )
        .get() as Record<string, unknown>
      expect(row).toEqual({
        maintenance_until: null,
        maintenance_reason: null,
        maintenance_start_epoch: null,
        graceful_shutdown_until: null,
        graceful_shutdown_epoch: null,
      })

      const model = loadModelSlice(frozenDb, { kind: 'byRunnerId', runnerId: 'run_pre0041' }, 5_000, undefined)
      const runner = model.runners.get('run_pre0041')
      expect(runner).toBeDefined()
      expect(runner!.online).toBe(true)
    } finally {
      closeDb(frozenSqlite)
      rmSync(frozenDir, { recursive: true, force: true })
    }
  })
})
