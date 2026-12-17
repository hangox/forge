// manager/src/core/model/__tests__/transitions.test.ts
//
// 合法迁移矩阵的正例覆盖（docs/testing/02-状态机模型测试.md §2）：证明每一条文档写定的合法边
// reducer 真的会走到，并且 §2.1「迁移附带副作用」表里点名的副作用真的发生了。

import { describe, expect, test } from 'vitest'
import { checkInvariants } from '../invariants.ts'
import { createModel } from '../reducer.ts'
import { makeReduce, makeReduceWithScript, seedJobInStatus, withRunners, TEST_ACTOR } from './helpers.ts'
import { makeRunner } from './helpers.ts'
import { LEGAL_TRANSITIONS, NEW_JOB } from '../transition-table.ts'

function expectNoInvariantViolation(model: ReturnType<typeof createModel>) {
  expect(checkInvariants(model)).toEqual([])
}

describe('新建 job', () => {
  test('无前驱活跃 job → leased（直接分配）', () => {
    const reduce = makeReduce()
    const model = withRunners(createModel(0), makeRunner('run_1'))
    const r = reduce(model, { type: 'Submit', jobId: 'job_1', projectId: 'prj_1', project: 'p', })
    expect(r.kind).toBe('accepted')
    const job = r.model.jobs.get(r.jobId!)!
    expect(job.status).toBe('leased')
    expect(job.runnerId).toBe('run_1')
    expect(job.leaseExpiresAt).toBe(60_000)
    expectNoInvariantViolation(r.model)
  })

  test('已有前驱活跃 job（默认 queue 策略）→ waiting，不占槽、不发 lease', () => {
    const reduce = makeReduce()
    let model = withRunners(createModel(0), makeRunner('run_1'))
    const first = reduce(model, { type: 'Submit', jobId: 'job_2', projectId: 'prj_1', project: 'p', })
    model = first.model
    const second = reduce(model, { type: 'Submit', jobId: 'job_3', projectId: 'prj_1', project: 'p', })
    expect(second.kind).toBe('accepted')
    const job = second.model.jobs.get(second.jobId!)!
    expect(job.status).toBe('waiting')
    expect(job.runnerId).toBeNull()
    expect(job.leaseExpiresAt).toBeNull()
    expectNoInvariantViolation(second.model)
  })

  test('无可用 runner → waiting 排队（不再 NO_RUNNER 拒绝，picker 返回 null 就排队）', () => {
    const reduce = makeReduceWithScript(null)
    const model = createModel(0) // 没有任何 runner
    const r = reduce(model, { type: 'Submit', jobId: 'job_4', projectId: 'prj_1', project: 'p', })
    expect(r.kind).toBe('accepted')
    expect(r.model.jobs.get('job_4')!.status).toBe('waiting')
    expect(r.model.jobs.get('job_4')!.runnerId).toBeNull()
    expectNoInvariantViolation(r.model)
  })
})

describe('waiting → leased：提升', () => {
  test('前驱终态触发提升，携带 allocated + status 事件', () => {
    const reduce = makeReduce()
    let model = withRunners(createModel(0), makeRunner('run_1'))
    const a = reduce(model, { type: 'Submit', jobId: 'job_5', projectId: 'prj_1', project: 'p', })
    model = a.model
    const b = reduce(model, { type: 'Submit', jobId: 'job_6', projectId: 'prj_1', project: 'p', })
    model = b.model
    expect(model.jobs.get(b.jobId!)!.status).toBe('waiting')

    // 让 a 直接取消（无 runner 执行，立即终态）触发 onJobTerminal → 提升 b
    const cancelA = reduce(model, { type: 'Cancel', jobId: a.jobId!, actor: TEST_ACTOR })
    model = cancelA.model
    const promoted = model.jobs.get(b.jobId!)!
    expect(promoted.status).toBe('leased')
    expect(promoted.promotedAt).toBe(model.now)
    expect(model.emitted.some((e) => e.type === 'allocated' && e.jobId === b.jobId)).toBe(true)
    expect(model.emitted.some((e) => e.type === 'status' && e.jobId === b.jobId && e.status === 'leased')).toBe(
      true,
    )
    expectNoInvariantViolation(model)
  })

  test('提升时无可用 runner：保持 waiting，不报错', () => {
    const reduce = makeReduceWithScript({ id: 'run_1', sticky: true, coldStart: false, candidateCount: 1 }, null)
    let model = withRunners(createModel(0), makeRunner('run_1'))
    const a = reduce(model, { type: 'Submit', jobId: 'job_7', projectId: 'prj_1', project: 'p', })
    model = a.model
    const b = reduce(model, { type: 'Submit', jobId: 'job_8', projectId: 'prj_1', project: 'p', })
    model = b.model

    const cancelA = reduce(model, { type: 'Cancel', jobId: a.jobId!, actor: TEST_ACTOR })
    model = cancelA.model
    expect(model.jobs.get(b.jobId!)!.status).toBe('waiting') // picker 第二次返回 null
    expectNoInvariantViolation(model)
  })
})

describe('leased → syncing → ready(瞬态) → queued', () => {
  test('首次续租进入 syncing，再续租保持 syncing 并刷新租约', () => {
    const reduce = makeReduce()
    const { model: seeded, job } = seedJobInStatus(withRunners(createModel(0), makeRunner('run_1')), 'leased')
    const r1 = reduce(seeded, { type: 'RenewLease', jobId: job.id })
    expect(r1.kind).toBe('accepted')
    expect(r1.model.jobs.get(job.id)!.status).toBe('syncing')

    const advanced = reduce(r1.model, { type: 'AdvanceTime', to: 10_000 })
    const r2 = reduce(advanced.model, { type: 'RenewLease', jobId: job.id })
    expect(r2.kind).toBe('accepted')
    const j2 = r2.model.jobs.get(job.id)!
    expect(j2.status).toBe('syncing')
    expect(j2.leaseExpiresAt).toBe(10_000 + 60_000)
  })

  test('leased 直接 ready（跳过 syncing）：必须带匹配的 reservation proof，落地即为 queued', () => {
    const reduce = makeReduce()
    const { model: seeded, job } = seedJobInStatus(withRunners(createModel(0), makeRunner('run_1')), 'leased')
    const reg = reduce(seeded, {
      type: 'RegisterReservation',
      jobId: job.id,
      runnerId: 'run_1',
      reservationId: 'rsv_1',
      manifestVersion: 5,
    })
    expect(reg.kind).toBe('accepted')

    const ready = reduce(reg.model, {
      type: 'Ready',
      jobId: job.id,
      reservationId: 'rsv_1',
      manifestVersion: 5,
      syncStats: { mode: 'incremental', bytes: 100, files: 1 },
    })
    expect(ready.kind).toBe('accepted')
    const j = ready.model.jobs.get(job.id)!
    expect(j.status).toBe('queued') // ready 从未作为持久状态出现，同一步落到 queued
    expect(j.readyAt).toBe(ready.model.now)
    expect(ready.model.emitted.some((e) => e.type === 'queue' && e.jobId === job.id)).toBe(true)
    expectNoInvariantViolation(ready.model)
  })
})

describe('queued → assigned → running', () => {
  function setupQueued() {
    const reduce = makeReduce()
    const { model: seeded, job } = seedJobInStatus(withRunners(createModel(0), makeRunner('run_1')), 'queued')
    return { reduce, model: seeded, job }
  }

  test('long-poll 领活：queued → assigned，落 runnerEpoch + executionId', () => {
    const { reduce, model, job } = setupQueued()
    const r = reduce(model, { type: 'Assign', runnerId: 'run_1', executionId: 'exe_1' })
    expect(r.kind).toBe('accepted')
    const j = r.model.jobs.get(job.id)!
    expect(j.status).toBe('assigned')
    expect(j.executionId).toBe('exe_1')
    expect(j.runnerEpoch).toBe(1)
    expectNoInvariantViolation(r.model)
  })

  test('assigned → running：容器启动上报', () => {
    const { reduce, model, job } = setupQueued()
    const assigned = reduce(model, { type: 'Assign', runnerId: 'run_1', executionId: 'exe_1' })
    const r = reduce(assigned.model, {
      type: 'RunnerStatus',
      jobId: job.id,
      executionId: 'exe_1',
      status: 'running',
    })
    expect(r.kind).toBe('accepted')
    const j = r.model.jobs.get(job.id)!
    expect(j.status).toBe('running')
    expect(j.startedAt).toBe(r.model.now)
    expectNoInvariantViolation(r.model)
  })

  test('无 queued job 时 Assign 是合法的空转（204 语义），不是错误', () => {
    const reduce = makeReduce()
    const model = withRunners(createModel(0), makeRunner('run_1'))
    const r = reduce(model, { type: 'Assign', runnerId: 'run_1', executionId: 'exe_1' })
    expect(r.kind).toBe('empty')
    expect(r.accepted).toBe(true)
  })
})

describe('running → succeeded/failed，assigned → failed', () => {
  test('running → succeeded：终态副作用（finishedAt/释放槽/发 done）齐全', () => {
    const reduce = makeReduce()
    const { model, job } = seedJobInStatus(withRunners(createModel(0), makeRunner('run_1')), 'running')
    const r = reduce(model, {
      type: 'RunnerResult',
      jobId: job.id,
      executionId: 'exe_seed',
      result: { status: 'succeeded', artifacts: [], error: null, errorCode: null, executionStats: { imageBuilt: false, durationMs: 1000 } },
    })
    expect(r.kind).toBe('accepted')
    const j = r.model.jobs.get(job.id)!
    expect(j.status).toBe('succeeded')
    expect(j.finishedAt).toBe(r.model.now)
    expect(r.model.emitted.some((e) => e.type === 'done' && e.jobId === job.id && e.status === 'succeeded')).toBe(
      true,
    )
    expectNoInvariantViolation(r.model)
  })

  test('assigned → failed：镜像准备失败等启动前错误', () => {
    const reduce = makeReduce()
    const { model, job } = seedJobInStatus(withRunners(createModel(0), makeRunner('run_1')), 'assigned')
    const r = reduce(model, {
      type: 'RunnerResult',
      jobId: job.id,
      executionId: 'exe_seed',
      result: { status: 'failed', artifacts: [], error: 'image build failed', errorCode: 'IMAGE_FAILED', executionStats: { imageBuilt: false, durationMs: 500 } },
    })
    expect(r.kind).toBe('accepted')
    expect(r.model.jobs.get(job.id)!.status).toBe('failed')
    expectNoInvariantViolation(r.model)
  })
})

describe('租约超时 → expired', () => {
  test('leased 租约到期，惰性检查在下一次 reduce 时发现并终结', () => {
    const reduce = makeReduce()
    const { model, job } = seedJobInStatus(withRunners(createModel(0), makeRunner('run_1')), 'leased')
    const advanced = reduce(model, { type: 'AdvanceTime', to: 60_001 })
    const j = advanced.model.jobs.get(job.id)!
    expect(j.status).toBe('expired')
    expect(j.errorCode).toBe('LEASE_EXPIRED')
    expect(advanced.model.emitted.some((e) => e.type === 'done' && e.jobId === job.id)).toBe(true)
    expectNoInvariantViolation(advanced.model)
  })
})

describe('取消：不同阶段的分支', () => {
  test('queued（无 runner 执行）→ 立即 canceled', () => {
    const reduce = makeReduce()
    const { model, job } = seedJobInStatus(withRunners(createModel(0), makeRunner('run_1')), 'queued')
    const r = reduce(model, { type: 'Cancel', jobId: job.id, actor: TEST_ACTOR })
    expect(r.kind).toBe('accepted')
    expect(r.model.jobs.get(job.id)!.status).toBe('canceled')
  })

  test('running（有 runner 执行）→ 只写 cancelRequestedAt，状态不变；ack 后才终态', () => {
    const reduce = makeReduce()
    const { model, job } = seedJobInStatus(withRunners(createModel(0), makeRunner('run_1')), 'running')
    const r = reduce(model, { type: 'Cancel', jobId: job.id, actor: TEST_ACTOR })
    expect(r.kind).toBe('accepted')
    const j = r.model.jobs.get(job.id)!
    expect(j.status).toBe('running') // 状态不变
    expect(j.cancelRequestedAt).toBe(r.model.now)

    const ack = reduce(r.model, {
      type: 'RunnerResult',
      jobId: job.id,
      executionId: 'exe_seed',
      result: { status: 'succeeded', artifacts: [], error: null, errorCode: null, executionStats: { imageBuilt: false, durationMs: 1 } },
    })
    // 用户取消意图优先于晚到的执行结果：即使 runner 报 succeeded 也落 canceled
    expect(ack.model.jobs.get(job.id)!.status).toBe('canceled')
    expect(ack.model.jobs.get(job.id)!.cancelAckAt).toBe(ack.model.now)
  })
})

describe('迁移覆盖率：合法矩阵里的每条边都被本文件命中过至少一次', () => {
  test('meta：这条测试本身只是占位，真正的覆盖率核对见 invalid-transitions.test.ts 的 coverage 用例', () => {
    expect(LEGAL_TRANSITIONS.get(NEW_JOB)).toBeDefined()
  })
})
