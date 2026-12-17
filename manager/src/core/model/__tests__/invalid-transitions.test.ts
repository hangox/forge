// manager/src/core/model/__tests__/invalid-transitions.test.ts
//
// docs/testing/02-状态机模型测试.md §3「非法迁移的统一测试」。
//
// 文档给的伪代码是"对每个 (from,to) 直接尝试跃迁"。这里改成**对每个状态 × 每个适用的事件类型**
// 都发一次真实具名事件，用 transition-table.ts 里的合法矩阵核对结果——凡矩阵里没有的边，必须被
// 拒绝且不产生副作用；矩阵里有的边，必须被接受。
//
// ⚠️ 之前这里的理由写错了（review 指出）：不是"反向赋值在事件驱动系统里做不到"——
// `seedJobInStatus`（helpers.ts）技术上就是直接把 job 摆到任意状态，本文件全程在用它构造
// 前置条件，"做不到"这个说法与代码自相矛盾。真正的理由是**这更贴近生产环境的真实攻击面**：
// 无论 job 通过什么路径到达某个状态，manager 在生产里永远只会通过具名协议事件
// （RenewLease/Ready/RunnerStatus/…）收到外部输入，从没有"把 job.status 直接设成 X"这种
// 入口——所以"给定一个状态，某个真实事件是否被正确接受/拒绝"才是需要保证正确的那件事。
// `seedJobInStatus` 只是用来**摆好前置条件**（相当于测试夹具），不是被测的对象；被测的
// 是"事件到达后 reducer 怎么处理"，这与状态本身是怎么摆上去的无关。
// 这样"每条非法组合被拒绝"与"每条合法边被覆盖"在同一张表里一起验证，比只测反例更强。
//
// 但 seedJobInStatus 也带来一个盲区：它只证明"处于状态 X 时事件 Y 的行为对不对"，不证明
// "状态 X 本身能不能被真实事件链走到"——万一某条边的前置条件永远无法同时满足，这里发现不了。
// 那部分交给 __tests__/reachability.test.ts：只用 NEW_JOB 起步的真实事件序列，逐一验证
// 11 个状态（除瞬态 ready）都至少有一条可达路径。

import { describe, expect, test } from 'vitest'
import type { Job, JobStatus } from '../types.ts'
import { JOB_STATUSES } from '../types.ts'
import { isLegalTransition } from '../transition-table.ts'
import { createModel } from '../reducer.ts'
import { makeReduce, makeRunner, seedJobInStatus, withRunners, TEST_ACTOR } from './helpers.ts'

const PERSISTABLE_STATUSES = JOB_STATUSES.filter((s): s is Exclude<JobStatus, 'ready'> => s !== 'ready')

function setup(status: Exclude<JobStatus, 'ready'>) {
  const reduce = makeReduce()
  const base = withRunners(createModel(1_000), makeRunner('run_1'))
  const { model, job } = seedJobInStatus(base, status)
  return { reduce, model, job }
}

describe('RenewLease：只有 leased/syncing 接受，其余状态一律 WRONG_STATE 且模型不变', () => {
  for (const status of PERSISTABLE_STATUSES) {
    const legal = status === 'leased' || status === 'syncing'
    test(`${status} 收 RenewLease → ${legal ? '接受' : '拒绝'}`, () => {
      const { reduce, model, job } = setup(status)
      const r = reduce(model, { type: 'RenewLease', jobId: job.id })
      if (legal) {
        expect(r.kind).toBe('accepted')
        expect(isLegalTransition(status, r.model.jobs.get(job.id)!.status)).toBe(true)
      } else {
        expect(r.kind).toBe('rejected')
        expect(r.code).toBe('WRONG_STATE')
        expect(r.model).toBe(model) // 无副作用：同一个 model 引用
      }
    })
  }
})

describe('RegisterReservation：只有 leased/syncing 接受', () => {
  for (const status of PERSISTABLE_STATUSES) {
    const legal = status === 'leased' || status === 'syncing'
    test(`${status} 收 RegisterReservation → ${legal ? '接受' : '拒绝 WRONG_STATE'}`, () => {
      const { reduce, model, job } = setup(status)
      const r = reduce(model, {
        type: 'RegisterReservation',
        jobId: job.id,
        runnerId: 'run_1',
        reservationId: 'rsv_x',
        manifestVersion: 9,
      })
      if (legal) {
        expect(r.kind).toBe('accepted')
        expect(r.model.jobs.get(job.id)!.status).toBe(status) // 只写字段，不改状态
      } else {
        expect(r.kind).toBe('rejected')
        expect(r.code).toBe('WRONG_STATE')
        expect(r.model).toBe(model)
      }
    })
  }

  test('runnerId 不符 → WRONG_RUNNER，不落库', () => {
    const { reduce, model, job } = setup('leased')
    const r = reduce(model, {
      type: 'RegisterReservation',
      jobId: job.id,
      runnerId: 'run_someone_else',
      reservationId: 'rsv_x',
      manifestVersion: 9,
    })
    expect(r.kind).toBe('rejected')
    expect(r.code).toBe('WRONG_RUNNER')
    expect(r.model).toBe(model)
  })
})

describe('Ready：只有 leased/syncing 且携带匹配 reservation proof 才接受', () => {
  for (const status of PERSISTABLE_STATUSES) {
    const rightState = status === 'leased' || status === 'syncing'
    test(`${status} 收 Ready（未登记 reservation）→ ${rightState ? 'RESERVATION_MISMATCH' : 'WRONG_STATE'}`, () => {
      const { reduce, model, job } = setup(status)
      const r = reduce(model, {
        type: 'Ready',
        jobId: job.id,
        reservationId: 'rsv_never_registered',
        manifestVersion: 1,
        syncStats: { mode: 'incremental', bytes: 0, files: 0 },
      })
      expect(r.kind).toBe('rejected')
      expect(r.code).toBe(rightState ? 'RESERVATION_MISMATCH' : 'WRONG_STATE')
      expect(r.model).toBe(model)
    })
  }

  test('缺 reservationId/manifestVersion → RESERVATION_REQUIRED', () => {
    const { reduce, model, job } = setup('leased')
    const r = reduce(model, {
      type: 'Ready',
      jobId: job.id,
      reservationId: '',
      manifestVersion: undefined as unknown as number,
      syncStats: { mode: 'incremental', bytes: 0, files: 0 },
    })
    expect(r.kind).toBe('rejected')
    expect(r.code).toBe('RESERVATION_REQUIRED')
  })

  test('reservation 存在但版本不符 → RESERVATION_MISMATCH，reservation 不释放', () => {
    const { reduce, model, job } = setup('leased')
    const reg = reduce(model, {
      type: 'RegisterReservation',
      jobId: job.id,
      runnerId: 'run_1',
      reservationId: 'rsv_1',
      manifestVersion: 5,
    })
    const r = reduce(reg.model, {
      type: 'Ready',
      jobId: job.id,
      reservationId: 'rsv_1',
      manifestVersion: 6, // 版本对不上（模拟 reserve 后版本又动了）
      syncStats: { mode: 'incremental', bytes: 0, files: 0 },
    })
    expect(r.kind).toBe('rejected')
    expect(r.code).toBe('RESERVATION_MISMATCH')
    const j = r.model.jobs.get(job.id)!
    expect(j.reservationId).toBe('rsv_1') // 未被清空/覆盖
    expect(j.reservedVersion).toBe(5)
  })
})

describe('RunnerStatus：executionId 不符一律 stale，不改 startedAt', () => {
  for (const status of PERSISTABLE_STATUSES) {
    test(`${status} 收错误 executionId 的 RunnerStatus → stale`, () => {
      const { reduce, model, job } = setup(status)
      const before = job.startedAt
      const r = reduce(model, {
        type: 'RunnerStatus',
        jobId: job.id,
        executionId: 'exe_definitely_not_it',
        status: 'running',
      })
      expect(r.kind).toBe('stale')
      expect(r.model).toBe(model)
      expect(model.jobs.get(job.id)!.startedAt).toBe(before)
    })
  }

  test('assigned 收正确 executionId → running（唯一合法边）', () => {
    const { reduce, model, job } = setup('assigned')
    const r = reduce(model, { type: 'RunnerStatus', jobId: job.id, executionId: job.executionId!, status: 'running' })
    expect(r.kind).toBe('accepted')
    expect(r.model.jobs.get(job.id)!.status).toBe('running')
  })

  test('running 收正确 executionId 的重复 running → idempotent（self 边）', () => {
    const { reduce, model, job } = setup('running')
    const r = reduce(model, { type: 'RunnerStatus', jobId: job.id, executionId: job.executionId!, status: 'running' })
    expect(r.kind).toBe('idempotent')
    expect(r.model.jobs.get(job.id)!.status).toBe('running')
  })

  test('job.executionId 尚为 null 时，即便传入 null 也不算"匹配"——一律 stale', () => {
    const { reduce, model, job } = setup('queued')
    expect(job.executionId).toBeNull()
    const r = reduce(model, {
      type: 'RunnerStatus',
      jobId: job.id,
      executionId: null as unknown as string,
      status: 'running',
    })
    expect(r.kind).toBe('stale')
  })
})

describe('RunnerResult：非 assigned/running 一律 WRONG_STATE；assigned 不能直接 succeeded', () => {
  for (const status of PERSISTABLE_STATUSES) {
    if (status === 'assigned' || status === 'running') continue
    if (['succeeded', 'failed', 'expired', 'canceled'].includes(status)) continue // 终态另有专门测试
    test(`${status} 收 RunnerResult → WRONG_STATE`, () => {
      const { reduce, model, job } = setup(status)
      const r = reduce(model, {
        type: 'RunnerResult',
        jobId: job.id,
        executionId: job.executionId ?? 'exe_x',
        result: { status: 'succeeded', artifacts: [], error: null, errorCode: null, executionStats: { imageBuilt: false, durationMs: 1 } },
      })
      expect(r.kind).toBe('rejected')
      expect(r.code).toBe('WRONG_STATE')
      expect(r.model).toBe(model)
    })
  }

  test('assigned 收 succeeded 结果 → 拒绝（矩阵里 assigned 行没有 succeeded 这条边）', () => {
    const { reduce, model, job } = setup('assigned')
    const r = reduce(model, {
      type: 'RunnerResult',
      jobId: job.id,
      executionId: job.executionId!,
      result: { status: 'succeeded', artifacts: [], error: null, errorCode: null, executionStats: { imageBuilt: false, durationMs: 1 } },
    })
    expect(r.kind).toBe('rejected')
    expect(r.code).toBe('WRONG_STATE')
  })

  test('assigned 收 failed 结果 → 接受（镜像准备失败等启动前错误，矩阵里的合法边）', () => {
    const { reduce, model, job } = setup('assigned')
    const r = reduce(model, {
      type: 'RunnerResult',
      jobId: job.id,
      executionId: job.executionId!,
      result: { status: 'failed', artifacts: [], error: 'boom', errorCode: 'IMAGE_FAILED', executionStats: { imageBuilt: false, durationMs: 1 } },
    })
    expect(r.kind).toBe('accepted')
    expect(r.model.jobs.get(job.id)!.status).toBe('failed')
  })

  test('running 收旧 epoch/executionId 的 result → stale，不改终态', () => {
    const { reduce, model, job } = setup('running')
    const r = reduce(model, {
      type: 'RunnerResult',
      jobId: job.id,
      executionId: 'exe_old_attempt',
      result: { status: 'succeeded', artifacts: [], error: null, errorCode: null, executionStats: { imageBuilt: false, durationMs: 1 } },
    })
    expect(r.kind).toBe('stale')
    expect(r.model).toBe(model)
  })
})

describe('终态自环：完全相同的重复 result 幂等；不同内容/不同终态 ALREADY_TERMINAL；fenced 一律 stale', () => {
  const terminalStatuses: Exclude<JobStatus, 'ready'>[] = ['succeeded', 'failed', 'expired', 'canceled']

  for (const status of terminalStatuses) {
    test(`${status} 收「同 executionId、内容不同」的重复 result → ALREADY_TERMINAL，原有结果不被覆盖`, () => {
      const { model, job } = setup(status)
      const withExec: Job = { ...job, executionId: 'exe_seed', resultFingerprint: 'original-fingerprint' }
      const seeded = { ...model, jobs: new Map(model.jobs).set(job.id, withExec) }
      const reduce = makeReduce()
      const r = reduce(seeded, {
        type: 'RunnerResult',
        jobId: job.id,
        executionId: 'exe_seed',
        result: {
          status: 'succeeded',
          artifacts: [{ index: 0, name: 'different.apk', relativePath: 'x', size: 1, sha256: 'a'.repeat(64) }],
          error: null,
          errorCode: null,
          executionStats: { imageBuilt: false, durationMs: 999 },
        },
      })
      expect(r.kind).toBe('rejected')
      expect(r.code).toBe('ALREADY_TERMINAL')
      expect(r.model).toBe(seeded) // 不落地任何改动
      expect(r.model.jobs.get(job.id)!.artifacts).toEqual(withExec.artifacts)
    })

    test(`${status} 收「不同 executionId」的迟到 result → stale`, () => {
      const { model, job } = setup(status)
      const withExec: Job = { ...job, executionId: 'exe_seed' }
      const seeded = { ...model, jobs: new Map(model.jobs).set(job.id, withExec) }
      const reduce = makeReduce()
      const r = reduce(seeded, {
        type: 'RunnerResult',
        jobId: job.id,
        executionId: 'exe_some_other_attempt',
        result: { status: 'succeeded', artifacts: [], error: null, errorCode: null, executionStats: { imageBuilt: false, durationMs: 1 } },
      })
      expect(r.kind).toBe('stale')
      expect(r.model).toBe(seeded)
    })
  }

  test('相同 executionId + 完全相同内容的重复 succeeded → idempotent，模型语义不变', () => {
    const reduce = makeReduce()
    const model = withRunners(createModel(1_000), makeRunner('run_1'))
    const { model: seeded, job } = seedJobInStatus(model, 'running')
    const result = { status: 'succeeded' as const, artifacts: [], error: null, errorCode: null, executionStats: { imageBuilt: false, durationMs: 1 } }
    const first = reduce(seeded, { type: 'RunnerResult', jobId: job.id, executionId: job.executionId!, result })
    expect(first.kind).toBe('accepted')
    const second = reduce(first.model, { type: 'RunnerResult', jobId: job.id, executionId: job.executionId!, result })
    expect(second.kind).toBe('idempotent')
    expect(second.model.jobs.get(job.id)).toEqual(first.model.jobs.get(job.id))
  })

  test('cancelFenced=true 之后任何该 executionId 的迟到 result 一律 stale，绝不把 canceled 改回 succeeded', () => {
    const reduce = makeReduce()
    const model = withRunners(createModel(1_000), makeRunner('run_1'))
    const { model: seeded, job } = seedJobInStatus(model, 'running')
    // ForceRelease 前提是 uncertainSince 非空——先手动种一个 uncertain 状态
    const uncertainJob: Job = { ...job, uncertainSince: seeded.now }
    const withUncertain = { ...seeded, jobs: new Map(seeded.jobs).set(job.id, uncertainJob) }
    const forced = reduce(withUncertain, { type: 'ForceRelease', jobId: job.id, actor: TEST_ACTOR })
    expect(forced.kind).toBe('accepted')
    expect(forced.model.jobs.get(job.id)!.status).toBe('canceled')
    expect(forced.model.jobs.get(job.id)!.cancelFenced).toBe(true)

    const lateResult = reduce(forced.model, {
      type: 'RunnerResult',
      jobId: job.id,
      executionId: job.executionId!,
      result: { status: 'succeeded', artifacts: [], error: null, errorCode: null, executionStats: { imageBuilt: false, durationMs: 1 } },
    })
    expect(lateResult.kind).toBe('stale')
    expect(lateResult.model.jobs.get(job.id)!.status).toBe('canceled') // 绝不被改回 succeeded
  })
})

describe('Cancel：三种去处（立即终态 / 记指令 / 幂等 / ALREADY_TERMINAL）', () => {
  const noRunnerExecuting: Exclude<JobStatus, 'ready'>[] = ['waiting', 'leased', 'syncing', 'queued']
  const runnerExecuting: Exclude<JobStatus, 'ready'>[] = ['assigned', 'running']
  const alreadyTerminalButNotCanceled: Exclude<JobStatus, 'ready'>[] = ['succeeded', 'failed', 'expired']

  for (const status of noRunnerExecuting) {
    test(`${status} 收 Cancel → 立即 canceled`, () => {
      const { reduce, model, job } = setup(status)
      const r = reduce(model, { type: 'Cancel', jobId: job.id, actor: TEST_ACTOR })
      expect(r.kind).toBe('accepted')
      expect(r.model.jobs.get(job.id)!.status).toBe('canceled')
    })
  }

  for (const status of runnerExecuting) {
    test(`${status} 收 Cancel → 状态不变，只记 cancelRequestedAt`, () => {
      const { reduce, model, job } = setup(status)
      const r = reduce(model, { type: 'Cancel', jobId: job.id, actor: TEST_ACTOR })
      expect(r.kind).toBe('accepted')
      expect(r.model.jobs.get(job.id)!.status).toBe(status)
      expect(r.model.jobs.get(job.id)!.cancelRequestedAt).toBe(r.model.now)
    })
  }

  for (const status of alreadyTerminalButNotCanceled) {
    test(`${status} 收 Cancel → ALREADY_TERMINAL`, () => {
      const { reduce, model, job } = setup(status)
      const r = reduce(model, { type: 'Cancel', jobId: job.id, actor: TEST_ACTOR })
      expect(r.kind).toBe('rejected')
      expect(r.code).toBe('ALREADY_TERMINAL')
      expect(r.model).toBe(model)
    })
  }

  test('canceled 收重复 Cancel → 幂等接受', () => {
    const { reduce, model, job } = setup('canceled')
    const r = reduce(model, { type: 'Cancel', jobId: job.id, actor: TEST_ACTOR })
    expect(r.kind).toBe('idempotent')
  })
})

describe('ForceRelease：只对 uncertainSince 非空的 job 生效', () => {
  for (const status of PERSISTABLE_STATUSES) {
    test(`${status}（未 uncertain）收 ForceRelease → 拒绝 NOT_UNCERTAIN`, () => {
      const { reduce, model, job } = setup(status)
      const r = reduce(model, { type: 'ForceRelease', jobId: job.id, actor: TEST_ACTOR })
      expect(r.kind).toBe('rejected')
      expect(r.code).toBe('NOT_UNCERTAIN')
      expect(r.model).toBe(model)
    })
  }

  test('uncertain 的 running job 收 ForceRelease → canceled + cancelFenced', () => {
    const { reduce, model, job } = setup('running')
    const uncertainJob: Job = { ...job, uncertainSince: model.now }
    const withUncertain = { ...model, jobs: new Map(model.jobs).set(job.id, uncertainJob) }
    const r = reduce(withUncertain, { type: 'ForceRelease', jobId: job.id, actor: TEST_ACTOR })
    expect(r.kind).toBe('accepted')
    const j = r.model.jobs.get(job.id)!
    expect(j.status).toBe('canceled')
    expect(j.cancelFenced).toBe(true)
  })
})

// 之前这里有一个"覆盖率闭环"占位测试，注释指向一个不存在的 coverage.ts——
// review 指出"要么实现它，要么删掉注释"。真正的迁移覆盖表（testing/02 §7 要求的那张）
// 现在在 __tests__/reachability.test.ts 里如实生成：从 NEW_JOB 起步、只用真实事件走一遍
// 每个状态，顺带统计每条合法边有没有被命中——不是占位，是会失败的真实断言。
