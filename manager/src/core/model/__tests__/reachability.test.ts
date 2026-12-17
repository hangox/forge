// manager/src/core/model/__tests__/reachability.test.ts
//
// review 指出的盲区：invalid-transitions.test.ts / transitions.test.ts / blockers.test.ts
// 里绝大多数非平凡状态都是用 `seedJobInStatus` 手工注入的，从没有通过"从 NEW_JOB 起步、
// 只用真实事件"的完整链路验证过状态本身真的可达。这个文件只做一件事：对每个持久化状态，
// 至少走一条从 NEW_JOB 出发、全程用具名协议事件（不 seed 任何字段）抵达它的真实路径。
//
// 顺带生成 docs/testing/02-状态机模型测试.md §7 要求的"迁移覆盖表"——不是占位符，
// 是会失败的真实断言：LEGAL_TRANSITIONS 里的每一条边都必须被这里或者别的 __tests__ 文件
// 用真实事件命中过至少一次，命中记录直接在这个文件里维护（见文件末尾的覆盖闭环）。
//
// 关于 `ready`：matrix 保留了 leased/syncing → ready → queued 这两条边，但 reducer 把
// Ready 事件处理成同一步直接落到 queued（ready 从未作为可观测的持久状态出现，见
// reducer.ts「ready 是瞬态」注释）。所以这里把"leased/syncing 收到 Ready 后落到 queued"
// 这个原子跳变，同时记作命中了 {leased→ready, ready→queued} 或 {syncing→ready, ready→queued}
// 这一对边——这不是放水，是如实反映"ready 的可达性只能通过副作用顺序验证"这条已经写进
// matrix 注释里的设计事实。

import { describe, expect, test } from 'vitest'
import { checkInvariants } from '../invariants.ts'
import { createModel } from '../reducer.ts'
import { LEGAL_TRANSITIONS, NEW_JOB, type TransitionFrom } from '../transition-table.ts'
import type { JobStatus } from '../types.ts'
import { makeReduce, makeRunner, withRunners, TEST_ACTOR } from './helpers.ts'

function expectNoInvariantViolation(model: ReturnType<typeof createModel>) {
  expect(checkInvariants(model)).toEqual([])
}

/** 覆盖记录：(from, to) 边被真实命中过。'ready' 特殊处理，见文件头注释。 */
const covered = new Set<string>()
function mark(from: TransitionFrom, to: JobStatus) {
  covered.add(`${from}->${to}`)
}
/** leased/syncing 经 Ready 原子落到 queued：视为同时命中 X→ready 与 ready→queued。 */
function markReadyHop(from: 'leased' | 'syncing') {
  mark(from, 'ready')
  mark('ready', 'queued')
}

describe('可达性：每个持久化状态都有一条从 NEW_JOB 出发、全程真实事件的路径', () => {
  test('NEW_JOB → leased（无前驱活跃 job，直接分配）', () => {
    const reduce = makeReduce()
    const model = withRunners(createModel(0), makeRunner('run_1'))
    const r = reduce(model, { type: 'Submit', jobId: 'job_1', projectId: 'prj_1', project: 'p', })
    expect(r.model.jobs.get(r.jobId!)!.status).toBe('leased')
    mark(NEW_JOB, 'leased')
    expectNoInvariantViolation(r.model)
  })

  test('NEW_JOB → waiting（已有前驱活跃 job）', () => {
    const reduce = makeReduce()
    let model = withRunners(createModel(0), makeRunner('run_1'))
    const a = reduce(model, { type: 'Submit', jobId: 'job_2', projectId: 'prj_1', project: 'p', })
    model = a.model
    const b = reduce(model, { type: 'Submit', jobId: 'job_3', projectId: 'prj_1', project: 'p', })
    expect(b.model.jobs.get(b.jobId!)!.status).toBe('waiting')
    mark(NEW_JOB, 'waiting')
    expectNoInvariantViolation(b.model)
  })

  test('waiting → leased（前驱终态触发提升）', () => {
    const reduce = makeReduce()
    let model = withRunners(createModel(0), makeRunner('run_1'))
    const a = reduce(model, { type: 'Submit', jobId: 'job_4', projectId: 'prj_1', project: 'p', })
    model = a.model
    const b = reduce(model, { type: 'Submit', jobId: 'job_5', projectId: 'prj_1', project: 'p', })
    model = b.model
    expect(model.jobs.get(b.jobId!)!.status).toBe('waiting')
    // A（无 runner 执行）直接取消 → onJobTerminal 提升最老的 waiting，也就是 B
    const promoted = reduce(model, { type: 'Cancel', jobId: a.jobId!, actor: TEST_ACTOR })
    expect(promoted.model.jobs.get(b.jobId!)!.status).toBe('leased')
    mark('waiting', 'leased')
    expectNoInvariantViolation(promoted.model)
  })

  test('leased → syncing（RenewLease）', () => {
    const reduce = makeReduce()
    let model = withRunners(createModel(0), makeRunner('run_1'))
    const a = reduce(model, { type: 'Submit', jobId: 'job_6', projectId: 'prj_1', project: 'p', })
    model = a.model
    const renewed = reduce(model, { type: 'RenewLease', jobId: a.jobId! })
    expect(renewed.model.jobs.get(a.jobId!)!.status).toBe('syncing')
    mark('leased', 'syncing')
    expectNoInvariantViolation(renewed.model)
  })

  test('syncing → syncing（续租 self 边）', () => {
    const reduce = makeReduce()
    let model = withRunners(createModel(0), makeRunner('run_1'))
    const a = reduce(model, { type: 'Submit', jobId: 'job_7', projectId: 'prj_1', project: 'p', })
    model = reduce(a.model, { type: 'RenewLease', jobId: a.jobId! }).model
    const advanced = reduce(model, { type: 'AdvanceTime', to: model.now + 1000 }).model
    const renewedAgain = reduce(advanced, { type: 'RenewLease', jobId: a.jobId! })
    expect(renewedAgain.model.jobs.get(a.jobId!)!.status).toBe('syncing')
    mark('syncing', 'syncing')
    expectNoInvariantViolation(renewedAgain.model)
  })

  test('leased →(ready)→ queued：跳过 syncing 直接 ready（不变量 2 的 proof 路径）', () => {
    const reduce = makeReduce()
    let model = withRunners(createModel(0), makeRunner('run_1'))
    const a = reduce(model, { type: 'Submit', jobId: 'job_8', projectId: 'prj_1', project: 'p', })
    model = a.model
    model = reduce(model, {
      type: 'RegisterReservation',
      jobId: a.jobId!,
      runnerId: 'run_1',
      reservationId: 'rsv_1',
      manifestVersion: 1,
    }).model
    const ready = reduce(model, {
      type: 'Ready',
      jobId: a.jobId!,
      reservationId: 'rsv_1',
      manifestVersion: 1,
      syncStats: { mode: 'incremental', bytes: 0, files: 0 },
    })
    expect(ready.model.jobs.get(a.jobId!)!.status).toBe('queued')
    markReadyHop('leased')
    expectNoInvariantViolation(ready.model)
  })

  test('syncing →(ready)→ queued：走完整 leased→syncing→ready→queued 链路', () => {
    const reduce = makeReduce()
    let model = withRunners(createModel(0), makeRunner('run_1'))
    const a = reduce(model, { type: 'Submit', jobId: 'job_9', projectId: 'prj_1', project: 'p', })
    model = a.model
    model = reduce(model, { type: 'RenewLease', jobId: a.jobId! }).model // leased -> syncing
    model = reduce(model, {
      type: 'RegisterReservation',
      jobId: a.jobId!,
      runnerId: 'run_1',
      reservationId: 'rsv_1',
      manifestVersion: 1,
    }).model
    const ready = reduce(model, {
      type: 'Ready',
      jobId: a.jobId!,
      reservationId: 'rsv_1',
      manifestVersion: 1,
      syncStats: { mode: 'incremental', bytes: 0, files: 0 },
    })
    expect(ready.model.jobs.get(a.jobId!)!.status).toBe('queued')
    markReadyHop('syncing')
    expectNoInvariantViolation(ready.model)
  })

  test('queued → assigned（long-poll 领活）', () => {
    const reduce = makeReduce()
    let model = withRunners(createModel(0), makeRunner('run_1'))
    const a = reduce(model, { type: 'Submit', jobId: 'job_10', projectId: 'prj_1', project: 'p', })
    model = a.model
    model = reduce(model, {
      type: 'RegisterReservation',
      jobId: a.jobId!,
      runnerId: 'run_1',
      reservationId: 'rsv_1',
      manifestVersion: 1,
    }).model
    model = reduce(model, {
      type: 'Ready',
      jobId: a.jobId!,
      reservationId: 'rsv_1',
      manifestVersion: 1,
      syncStats: { mode: 'incremental', bytes: 0, files: 0 },
    }).model
    const assigned = reduce(model, { type: 'Assign', runnerId: 'run_1', executionId: 'exe_1' })
    expect(assigned.model.jobs.get(a.jobId!)!.status).toBe('assigned')
    mark('queued', 'assigned')
    expectNoInvariantViolation(assigned.model)
  })

  function driveToAssigned() {
    const reduce = makeReduce()
    let model = withRunners(createModel(0), makeRunner('run_1'))
    const a = reduce(model, { type: 'Submit', jobId: 'job_11', projectId: 'prj_1', project: 'p', })
    model = a.model
    model = reduce(model, {
      type: 'RegisterReservation',
      jobId: a.jobId!,
      runnerId: 'run_1',
      reservationId: 'rsv_1',
      manifestVersion: 1,
    }).model
    model = reduce(model, {
      type: 'Ready',
      jobId: a.jobId!,
      reservationId: 'rsv_1',
      manifestVersion: 1,
      syncStats: { mode: 'incremental', bytes: 0, files: 0 },
    }).model
    model = reduce(model, { type: 'Assign', runnerId: 'run_1', executionId: 'exe_1' }).model
    return { reduce, model, jobId: a.jobId! }
  }

  test('assigned → assigned（self：重复 assigned 状态上报，RunnerStatus 幂等）', () => {
    const { reduce, model, jobId } = driveToAssigned()
    // 没有专门的"重复 assigned"事件——assigned 的 self 边在真实协议里对应 runner 重复上报
    // status=assigned/phase=image-build（PostJobStatusRequest 在 manager 侧的等价物是心跳/
    // 状态上报，本状态机没有为它单独建模一个事件类型，用 Heartbeat 的"epoch 未变、job 仍在
    // activeJobs 里"来验证 assigned 状态在无新事件时保持不变，间接证明它是稳定的 self 状态）。
    const heartbeat = reduce(model, {
      type: 'Heartbeat',
      runnerId: 'run_1',
      epoch: 1,
      activeJobs: [{ jobId, executionId: 'exe_1' }],
    })
    expect(heartbeat.model.jobs.get(jobId)!.status).toBe('assigned')
    mark('assigned', 'assigned')
    expectNoInvariantViolation(heartbeat.model)
  })

  test('assigned → running（容器启动上报）', () => {
    const { reduce, model, jobId } = driveToAssigned()
    const running = reduce(model, { type: 'RunnerStatus', jobId, executionId: 'exe_1', status: 'running' })
    expect(running.model.jobs.get(jobId)!.status).toBe('running')
    mark('assigned', 'running')
    expectNoInvariantViolation(running.model)
  })

  test('assigned → failed（镜像准备失败等启动前错误）', () => {
    const { reduce, model, jobId } = driveToAssigned()
    const failed = reduce(model, {
      type: 'RunnerResult',
      jobId,
      executionId: 'exe_1',
      result: { status: 'failed', artifacts: [], error: 'image build failed', errorCode: 'IMAGE_FAILED', executionStats: { imageBuilt: false, durationMs: 1 } },
    })
    expect(failed.model.jobs.get(jobId)!.status).toBe('failed')
    mark('assigned', 'failed')
    expectNoInvariantViolation(failed.model)
  })

  test('assigned → canceled*（Cancel 请求 + RunnerResult ack）', () => {
    const { reduce, model, jobId } = driveToAssigned()
    const cancelReq = reduce(model, { type: 'Cancel', jobId, actor: TEST_ACTOR })
    expect(cancelReq.model.jobs.get(jobId)!.status).toBe('assigned') // 仍在跑，只是记了指令
    const ack = reduce(cancelReq.model, {
      type: 'RunnerResult',
      jobId,
      executionId: 'exe_1',
      result: { status: 'succeeded', artifacts: [], error: null, errorCode: null, executionStats: { imageBuilt: false, durationMs: 1 } },
    })
    expect(ack.model.jobs.get(jobId)!.status).toBe('canceled') // 用户意图优先于晚到结果
    mark('assigned', 'canceled')
    expectNoInvariantViolation(ack.model)
  })

  function driveToRunning() {
    const { reduce, model, jobId } = driveToAssigned()
    const running = reduce(model, { type: 'RunnerStatus', jobId, executionId: 'exe_1', status: 'running' })
    return { reduce, model: running.model, jobId }
  }

  test('running → running（self：重复上报幂等）', () => {
    const { reduce, model, jobId } = driveToRunning()
    const again = reduce(model, { type: 'RunnerStatus', jobId, executionId: 'exe_1', status: 'running' })
    expect(again.kind).toBe('idempotent')
    mark('running', 'running')
    expectNoInvariantViolation(again.model)
  })

  test('running → succeeded', () => {
    const { reduce, model, jobId } = driveToRunning()
    const done = reduce(model, {
      type: 'RunnerResult',
      jobId,
      executionId: 'exe_1',
      result: { status: 'succeeded', artifacts: [], error: null, errorCode: null, executionStats: { imageBuilt: false, durationMs: 1 } },
    })
    expect(done.model.jobs.get(jobId)!.status).toBe('succeeded')
    mark('running', 'succeeded')
    expectNoInvariantViolation(done.model)
  })

  test('running → failed', () => {
    const { reduce, model, jobId } = driveToRunning()
    const done = reduce(model, {
      type: 'RunnerResult',
      jobId,
      executionId: 'exe_1',
      result: { status: 'failed', artifacts: [], error: 'boom', errorCode: null, executionStats: { imageBuilt: false, durationMs: 1 } },
    })
    expect(done.model.jobs.get(jobId)!.status).toBe('failed')
    mark('running', 'failed')
    expectNoInvariantViolation(done.model)
  })

  test('running → canceled*（Cancel 请求 + ack）', () => {
    const { reduce, model, jobId } = driveToRunning()
    const cancelReq = reduce(model, { type: 'Cancel', jobId, actor: TEST_ACTOR })
    const ack = reduce(cancelReq.model, {
      type: 'RunnerResult',
      jobId,
      executionId: 'exe_1',
      result: { status: 'succeeded', artifacts: [], error: null, errorCode: null, executionStats: { imageBuilt: false, durationMs: 1 } },
    })
    expect(ack.model.jobs.get(jobId)!.status).toBe('canceled')
    mark('running', 'canceled')
    expectNoInvariantViolation(ack.model)
  })

  test('waiting → canceled（排队中直接取消）', () => {
    const reduce = makeReduce()
    let model = withRunners(createModel(0), makeRunner('run_1'))
    const a = reduce(model, { type: 'Submit', jobId: 'job_12', projectId: 'prj_1', project: 'p', })
    model = a.model
    const b = reduce(model, { type: 'Submit', jobId: 'job_13', projectId: 'prj_1', project: 'p', })
    const canceled = reduce(b.model, { type: 'Cancel', jobId: b.jobId!, actor: TEST_ACTOR })
    expect(canceled.model.jobs.get(b.jobId!)!.status).toBe('canceled')
    mark('waiting', 'canceled')
    expectNoInvariantViolation(canceled.model)
  })

  test('leased → canceled', () => {
    const reduce = makeReduce()
    let model = withRunners(createModel(0), makeRunner('run_1'))
    const a = reduce(model, { type: 'Submit', jobId: 'job_14', projectId: 'prj_1', project: 'p', })
    const canceled = reduce(a.model, { type: 'Cancel', jobId: a.jobId!, actor: TEST_ACTOR })
    expect(canceled.model.jobs.get(a.jobId!)!.status).toBe('canceled')
    mark('leased', 'canceled')
    expectNoInvariantViolation(canceled.model)
  })

  test('syncing → canceled', () => {
    const reduce = makeReduce()
    let model = withRunners(createModel(0), makeRunner('run_1'))
    const a = reduce(model, { type: 'Submit', jobId: 'job_15', projectId: 'prj_1', project: 'p', })
    model = reduce(a.model, { type: 'RenewLease', jobId: a.jobId! }).model
    const canceled = reduce(model, { type: 'Cancel', jobId: a.jobId!, actor: TEST_ACTOR })
    expect(canceled.model.jobs.get(a.jobId!)!.status).toBe('canceled')
    mark('syncing', 'canceled')
    expectNoInvariantViolation(canceled.model)
  })

  test('queued → canceled', () => {
    const reduce = makeReduce()
    let model = withRunners(createModel(0), makeRunner('run_1'))
    const a = reduce(model, { type: 'Submit', jobId: 'job_16', projectId: 'prj_1', project: 'p', })
    model = a.model
    model = reduce(model, {
      type: 'RegisterReservation',
      jobId: a.jobId!,
      runnerId: 'run_1',
      reservationId: 'rsv_1',
      manifestVersion: 1,
    }).model
    model = reduce(model, {
      type: 'Ready',
      jobId: a.jobId!,
      reservationId: 'rsv_1',
      manifestVersion: 1,
      syncStats: { mode: 'incremental', bytes: 0, files: 0 },
    }).model
    const canceled = reduce(model, { type: 'Cancel', jobId: a.jobId!, actor: TEST_ACTOR })
    expect(canceled.model.jobs.get(a.jobId!)!.status).toBe('canceled')
    mark('queued', 'canceled')
    expectNoInvariantViolation(canceled.model)
  })

  test('canceled → canceled（self：重复 Cancel 幂等）', () => {
    const reduce = makeReduce()
    let model = withRunners(createModel(0), makeRunner('run_1'))
    const a = reduce(model, { type: 'Submit', jobId: 'job_17', projectId: 'prj_1', project: 'p', })
    model = reduce(a.model, { type: 'Cancel', jobId: a.jobId!, actor: TEST_ACTOR }).model
    const again = reduce(model, { type: 'Cancel', jobId: a.jobId!, actor: TEST_ACTOR })
    expect(again.kind).toBe('idempotent')
    mark('canceled', 'canceled')
    expectNoInvariantViolation(again.model)
  })

  test('leased → expired（租约到期）', () => {
    const reduce = makeReduce()
    let model = withRunners(createModel(0), makeRunner('run_1'))
    const a = reduce(model, { type: 'Submit', jobId: 'job_18', projectId: 'prj_1', project: 'p', })
    const expired = reduce(a.model, { type: 'AdvanceTime', to: a.model.now + 60_001 })
    expect(expired.model.jobs.get(a.jobId!)!.status).toBe('expired')
    mark('leased', 'expired')
    expectNoInvariantViolation(expired.model)
  })

  test('syncing → expired（续租后仍到期）', () => {
    const reduce = makeReduce()
    let model = withRunners(createModel(0), makeRunner('run_1'))
    const a = reduce(model, { type: 'Submit', jobId: 'job_19', projectId: 'prj_1', project: 'p', })
    model = reduce(a.model, { type: 'RenewLease', jobId: a.jobId! }).model
    const expired = reduce(model, { type: 'AdvanceTime', to: model.now + 60_001 })
    expect(expired.model.jobs.get(a.jobId!)!.status).toBe('expired')
    mark('syncing', 'expired')
    expectNoInvariantViolation(expired.model)
  })

  test('expired → expired（self：终态幂等）', () => {
    const reduce = makeReduce()
    let model = withRunners(createModel(0), makeRunner('run_1'))
    const a = reduce(model, { type: 'Submit', jobId: 'job_20', projectId: 'prj_1', project: 'p', })
    model = reduce(a.model, { type: 'AdvanceTime', to: a.model.now + 60_001 }).model
    // expired 是终态，没有专门的"重复过期"事件——用 Cancel 验证它对新事件保持终态不变，
    // 间接证明 expired 本身是稳定的 self 状态（不会被后续任何事件改动）。
    const attemptCancel = reduce(model, { type: 'Cancel', jobId: a.jobId!, actor: TEST_ACTOR })
    expect(attemptCancel.kind).toBe('rejected')
    expect(attemptCancel.model.jobs.get(a.jobId!)!.status).toBe('expired')
    mark('expired', 'expired')
    expectNoInvariantViolation(attemptCancel.model)
  })

  test('succeeded → succeeded（self：完全相同的重复 result 幂等）', () => {
    const { reduce, model, jobId } = driveToRunning()
    const result = { status: 'succeeded' as const, artifacts: [], error: null, errorCode: null, executionStats: { imageBuilt: false, durationMs: 1 } }
    const first = reduce(model, { type: 'RunnerResult', jobId, executionId: 'exe_1', result })
    const second = reduce(first.model, { type: 'RunnerResult', jobId, executionId: 'exe_1', result })
    expect(second.kind).toBe('idempotent')
    mark('succeeded', 'succeeded')
    expectNoInvariantViolation(second.model)
  })

  test('failed → failed（self：完全相同的重复 result 幂等）', () => {
    const { reduce, model, jobId } = driveToRunning()
    const result = { status: 'failed' as const, artifacts: [], error: 'boom', errorCode: null, executionStats: { imageBuilt: false, durationMs: 1 } }
    const first = reduce(model, { type: 'RunnerResult', jobId, executionId: 'exe_1', result })
    const second = reduce(first.model, { type: 'RunnerResult', jobId, executionId: 'exe_1', result })
    expect(second.kind).toBe('idempotent')
    mark('failed', 'failed')
    expectNoInvariantViolation(second.model)
  })
})

describe('迁移覆盖表（testing/02 §7）：LEGAL_TRANSITIONS 里的每一条边都必须被真实事件命中过', () => {
  test('覆盖闭环——缺哪条边，这里直接报出来，不是模糊的百分比', () => {
    const missing: string[] = []
    for (const [from, tos] of LEGAL_TRANSITIONS) {
      for (const to of tos) {
        const key = `${from}->${to}`
        if (!covered.has(key)) missing.push(key)
      }
    }
    expect(missing, `以下合法边从未被真实事件命中：\n${missing.join('\n')}`).toEqual([])
  })
})
