// manager/src/core/model/__tests__/races.test.ts
//
// docs/testing/02-状态机模型测试.md §5「并发与竞态测试」。
// manager 是单 Node 进程（docs/manager/03 的设计前提），"并发"落到这个纯 reducer 上
// 永远是"两个事件按某个顺序依次到达"——真正的不确定性只在于顺序，而不在于是否会同时执行。
// 所以每个场景都测两种到达顺序，断言两种顺序都收敛到"唯一、正确"的结果。

import { describe, expect, test } from 'vitest'
import { checkInvariants } from '../invariants.ts'
import { createModel } from '../reducer.ts'
import { makeReduce, makeRunner, seedJobInStatus, withRunners, TEST_ACTOR } from './helpers.ts'
import type { Job } from '../types.ts'

function expectNoInvariantViolation(model: ReturnType<typeof createModel>) {
  expect(checkInvariants(model)).toEqual([])
}

describe('5.1 两个终态同时触发提升', () => {
  test('active(A) + waiting(B,C)：A 的两个终态事件按顺序到达，只提升一次，只有一个 allocated', () => {
    const reduce = makeReduce()
    let model = withRunners(createModel(0), makeRunner('run_1'))

    const a = reduce(model, { type: 'Submit', jobId: 'job_1', projectId: 'prj_1', project: 'p', })
    model = a.model
    const b = reduce(model, { type: 'Submit', jobId: 'job_2', projectId: 'prj_1', project: 'p', })
    model = b.model
    const c = reduce(model, { type: 'Submit', jobId: 'job_3', projectId: 'prj_1', project: 'p', })
    model = c.model
    expect(model.jobs.get(a.jobId!)!.status).toBe('leased')
    expect(model.jobs.get(b.jobId!)!.status).toBe('waiting')
    expect(model.jobs.get(c.jobId!)!.status).toBe('waiting')

    // "并发提交两条等价的终态事件"落到串行 reducer 上就是：第一条真正终结 A 并提升 B；
    // 第二条必须被安全拒绝（A 已终态），不能把 C 也提升了。
    const first = reduce(model, { type: 'Cancel', jobId: a.jobId!, actor: TEST_ACTOR }) // 模拟 result
    expect(first.kind).toBe('accepted')
    model = first.model
    expect(model.jobs.get(a.jobId!)!.status).toBe('canceled')
    expect(model.jobs.get(b.jobId!)!.status).toBe('leased') // 只有 B 被提升
    expect(model.jobs.get(c.jobId!)!.status).toBe('waiting') // C 岿然不动

    const second = reduce(model, { type: 'Cancel', jobId: a.jobId!, actor: TEST_ACTOR }) // 模拟 cancel ack 迟到
    expect(second.kind).toBe('idempotent') // A 已经是 canceled，幂等接受
    model = second.model
    expect(model.jobs.get(b.jobId!)!.status).toBe('leased') // 没有被"再提升一次"
    expect(model.jobs.get(c.jobId!)!.status).toBe('waiting') // C 仍未被误提升

    // 只有一条 allocated 是给 B 的
    const allocatedEvents = model.emitted.filter((e) => e.type === 'allocated')
    expect(allocatedEvents).toHaveLength(1)
    expect(allocatedEvents[0]).toMatchObject({ jobId: b.jobId })

    // 活跃 job 数始终 ≤ 1（不变量 1）
    const activeCount = [...model.jobs.values()].filter((j) =>
      ['leased', 'syncing', 'ready', 'queued', 'assigned', 'running'].includes(j.status),
    ).length
    expect(activeCount).toBe(1)
    expectNoInvariantViolation(model)
  })
})

describe('5.2 reservation 与预同步竞争（manager 视角的裁剪版）', () => {
  // ⚠️ 范围说明：完整的"changeset 与 reserve 竞争"涉及 runner 本地的 manifest 版本号与
  // WORKSPACE_RESERVED/WORKSPACE_LOCKED 判定（docs/runner/02），那是 runner 的 workspace
  // 子系统状态机，不属于本任务（T4：job 状态机）范围。这里只测 manager 唯一持有的那部分：
  // job.reservationId/reservedVersion 由 RegisterReservation 写入、Ready 必须精确匹配。

  test('序列 1：先登记 V，Ready(V) 成功——版本从未移动，最简单的顺序', () => {
    const reduce = makeReduce()
    const { model, job } = seedJobInStatus(withRunners(createModel(0), makeRunner('run_1')), 'leased')
    const reg = reduce(model, {
      type: 'RegisterReservation',
      jobId: job.id,
      runnerId: 'run_1',
      reservationId: 'rsv_v5',
      manifestVersion: 5,
    })
    const ready = reduce(reg.model, {
      type: 'Ready',
      jobId: job.id,
      reservationId: 'rsv_v5',
      manifestVersion: 5,
      syncStats: { mode: 'incremental', bytes: 1, files: 1 },
    })
    expect(ready.kind).toBe('accepted')
    expect(ready.model.jobs.get(job.id)!.status).toBe('queued')
  })

  test('序列 2：登记 V 之后又登记 V+1（版本移动），旧 reservation 的 Ready 必须 RESERVATION_MISMATCH，新的成功', () => {
    const reduce = makeReduce()
    const { model, job } = seedJobInStatus(withRunners(createModel(0), makeRunner('run_1')), 'leased')
    const regV5 = reduce(model, {
      type: 'RegisterReservation',
      jobId: job.id,
      runnerId: 'run_1',
      reservationId: 'rsv_v5',
      manifestVersion: 5,
    })
    const regV6 = reduce(regV5.model, {
      type: 'RegisterReservation',
      jobId: job.id,
      runnerId: 'run_1',
      reservationId: 'rsv_v6',
      manifestVersion: 6,
    })

    // 旧 reservation 的 Ready（模拟"文件已经是 V+1 但代理还拿着旧凭据来 ready"）
    const staleReady = reduce(regV6.model, {
      type: 'Ready',
      jobId: job.id,
      reservationId: 'rsv_v5',
      manifestVersion: 5,
      syncStats: { mode: 'incremental', bytes: 1, files: 1 },
    })
    expect(staleReady.kind).toBe('rejected')
    expect(staleReady.code).toBe('RESERVATION_MISMATCH')
    expect(staleReady.model.jobs.get(job.id)!.status).toBe('leased') // 未被拖进 queued

    // 新 reservation 的 Ready 成功——"不存在 reserve V 成功但文件已经是 V+1 的中间态"
    // 在 manager 层面对应：queued 时刻的 reservedVersion 必须是最后一次登记的那个
    const freshReady = reduce(staleReady.model, {
      type: 'Ready',
      jobId: job.id,
      reservationId: 'rsv_v6',
      manifestVersion: 6,
      syncStats: { mode: 'incremental', bytes: 2, files: 2 },
    })
    expect(freshReady.kind).toBe('accepted')
    const j = freshReady.model.jobs.get(job.id)!
    expect(j.status).toBe('queued')
    expect(j.reservedVersion).toBe(6)
  })
})

describe('5.3 迟到 result 与 fence 竞争', () => {
  function setupUncertainRunning() {
    const reduce = makeReduce()
    const model = withRunners(createModel(0), makeRunner('run_1'))
    const { model: seeded, job } = seedJobInStatus(model, 'running')
    const uncertainJob: Job = { ...job, uncertainSince: seeded.now }
    const withUncertain = { ...seeded, jobs: new Map(seeded.jobs).set(job.id, uncertainJob) }
    return { reduce, model: withUncertain, job }
  }

  test('result 先到：succeeded 落地后 force-release 应被拒绝，不能改回/改成 canceled', () => {
    const { reduce, model, job } = setupUncertainRunning()
    const result = reduce(model, {
      type: 'RunnerResult',
      jobId: job.id,
      executionId: job.executionId!,
      result: { status: 'succeeded', artifacts: [], error: null, errorCode: null, executionStats: { imageBuilt: false, durationMs: 1 } },
    })
    expect(result.kind).toBe('accepted')
    expect(result.model.jobs.get(job.id)!.status).toBe('succeeded')
    expect(result.model.jobs.get(job.id)!.uncertainSince).toBeNull() // 正常收敛，不再"未知"

    const forceRelease = reduce(result.model, { type: 'ForceRelease', jobId: job.id, actor: TEST_ACTOR })
    expect(forceRelease.kind).toBe('rejected') // 已经不 uncertain 了，force-release 没有意义
    expect(forceRelease.model.jobs.get(job.id)!.status).toBe('succeeded') // 结果没被撕裂成别的东西
  })

  test('force-release 先到：迟到的 succeeded result 必须 stale，终态保持 canceled', () => {
    const { reduce, model, job } = setupUncertainRunning()
    const forceRelease = reduce(model, { type: 'ForceRelease', jobId: job.id, actor: TEST_ACTOR })
    expect(forceRelease.kind).toBe('accepted')
    expect(forceRelease.model.jobs.get(job.id)!.status).toBe('canceled')
    expect(forceRelease.model.jobs.get(job.id)!.cancelFenced).toBe(true)

    const lateResult = reduce(forceRelease.model, {
      type: 'RunnerResult',
      jobId: job.id,
      executionId: job.executionId!,
      result: { status: 'succeeded', artifacts: [], error: null, errorCode: null, executionStats: { imageBuilt: false, durationMs: 1 } },
    })
    expect(lateResult.kind).toBe('stale')
    // 不存在"状态是 canceled、artifacts 却来自 succeeded"的撕裂记录
    const j = lateResult.model.jobs.get(job.id)!
    expect(j.status).toBe('canceled')
    expect(j.artifacts).toEqual([])
  })
})

describe('5.4 epoch 首次心跳与 pending result', () => {
  test('pending result 先到，再发新 epoch heartbeat：结果被接受，不被 RUNNER_RESTARTED 覆盖', () => {
    const reduce = makeReduce()
    const model = withRunners(createModel(0), makeRunner('run_1', { epoch: 1 }))
    const { model: seeded, job } = seedJobInStatus(model, 'running')

    const result = reduce(seeded, {
      type: 'RunnerResult',
      jobId: job.id,
      executionId: job.executionId!,
      result: { status: 'succeeded', artifacts: [], error: null, errorCode: null, executionStats: { imageBuilt: false, durationMs: 1 } },
    })
    expect(result.model.jobs.get(job.id)!.status).toBe('succeeded')

    // 新 epoch 心跳随后到达：job 已经是终态，不在 jobsOnRunner(['assigned','running']) 范围内，
    // reconcile 不会碰它
    const heartbeat = reduce(result.model, { type: 'Heartbeat', runnerId: 'run_1', epoch: 2, activeJobs: [] })
    expect(heartbeat.kind).toBe('accepted')
    expect(heartbeat.model.jobs.get(job.id)!.status).toBe('succeeded') // 未被覆盖
    expect(heartbeat.model.jobs.get(job.id)!.errorCode).toBeNull()
  })

  test('新 epoch heartbeat 先到：旧执行 failed(RUNNER_RESTARTED)，之后旧 result 必须 stale', () => {
    const reduce = makeReduce()
    const model = withRunners(createModel(0), makeRunner('run_1', { epoch: 1 }))
    const { model: seeded, job } = seedJobInStatus(model, 'running')

    const heartbeat = reduce(seeded, { type: 'Heartbeat', runnerId: 'run_1', epoch: 2, activeJobs: [] })
    expect(heartbeat.kind).toBe('accepted')
    const afterHb = heartbeat.model.jobs.get(job.id)!
    expect(afterHb.status).toBe('failed')
    expect(afterHb.errorCode).toBe('RUNNER_RESTARTED')

    const lateResult = reduce(heartbeat.model, {
      type: 'RunnerResult',
      jobId: job.id,
      executionId: job.executionId!, // 旧 attempt 的 executionId，job 已经是别的终态
      result: { status: 'succeeded', artifacts: [], error: null, errorCode: null, executionStats: { imageBuilt: false, durationMs: 1 } },
    })
    // executionId 虽然还匹配，但 job.runnerEpoch 已经是被 RUNNER_RESTARTED 判死前的旧值，
    // 与 runner 当前 epoch（2）不符——manager/02「迟到 result 的处理规则」两条 fence 检查
    // （executionId + runnerEpoch）分开判定，这里命中的是 runnerEpoch 那条 → stale，
    // 不是 ALREADY_TERMINAL（后者的语义是"同一次执行的重复上报"，这里其实是旧进程）
    expect(lateResult.kind).toBe('stale')
    expect(lateResult.model.jobs.get(job.id)!.status).toBe('failed') // 没被 succeeded 覆盖
  })
})
