// manager/src/core/model/__tests__/helpers.ts —— 测试专用构造器，不是产品代码。

import { createModel, createReducer, LEASE_MS, type ReduceDeps } from '../reducer.ts'
import { constantPicker, defaultPickRunner, scriptedPicker, type PickRunnerFn } from '../picker.ts'
import type { Job, JobStatus, Model, Runner } from '../types.ts'

export function makeRunner(id: string, overrides: Partial<Runner> = {}): Runner {
  return {
    id,
    epoch: 1,
    maxConcurrent: 1,
    online: true,
    protocolCompatible: true,
    diskFreePct: 80,
    logicalCores: null,
    totalMemoryBytes: null,
    idleCpuCapacity: null,
    idleMemoryBytes: null,
    lastHeartbeatAt: 0,
    capabilities: [],
    executorKind: 'docker',
    tags: [],
    ...overrides,
  }
}

export function withRunners(model: Model, ...runners: Runner[]): Model {
  const m = { ...model, runners: new Map(model.runners) }
  for (const r of runners) m.runners.set(r.id, r)
  return m
}

/** 造一个 reducer，默认用真实 picker（defaultPickRunner）——身份模型改造后「同 runner 同
 *  project 只排一个活跃 job」的排队/跳过语义实现在 picker 里（busyWithProject），用 constantPicker
 *  会绕开这条语义，导致「第二个同 project 提交本应 waiting 却仍被派给同一台 runner」。仍需要
 *  「永远选同一台 runner、无视 busy」的测试显式传 constantPicker。 */
export function makeReduce(pickRunner: PickRunnerFn = defaultPickRunner) {
  return createReducer({ pickRunner })
}

export function makeReduceWithScript(...sequence: Parameters<typeof scriptedPicker>[0]) {
  return createReducer({ pickRunner: scriptedPicker(sequence) })
}

let seedCounter = 0
export function resetSeedCounter() {
  seedCounter = 0
}

/** 直接构造一个"当前处于某状态"的 job，绕过 reducer——专门给 invalid-transitions 矩阵测试用：
 *  我们想验证"处于状态 X 时收到非法事件必须拒绝"，不关心 X 是怎么到达的。
 *  各状态补齐该状态在真实系统里必然持有的字段，使 checkInvariants() 对种子模型本身不报违规。 */
export function seedJobInStatus(
  model: Model,
  status: Exclude<JobStatus, 'ready'>,
  overrides: Partial<Job> = {},
): { model: Model; job: Job } {
  seedCounter += 1
  const id = `seed_${seedCounter}`
  const base: Job = {
    id,
    projectId: 'prj_1',
    project: 'proj',
    workspaceTag: null,
    runnerId: null,
    status,
    clientEndpointId: null,
    submittedByHostname: null,
    transport: null,
    createdAt: model.now,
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
  }

  const withStatusFields: Job = (() => {
    switch (status) {
      case 'waiting':
        return base
      case 'leased':
        return { ...base, runnerId: 'run_1', leaseExpiresAt: model.now + LEASE_MS, allocationStats: { sticky: true, coldStart: false, candidateCount: 1 } }
      case 'syncing':
        return {
          ...base,
          runnerId: 'run_1',
          leaseExpiresAt: model.now + LEASE_MS,
          allocationStats: { sticky: true, coldStart: false, candidateCount: 1 },
        }
      case 'queued':
        return {
          ...base,
          runnerId: 'run_1',
          readyAt: model.now,
          reservationId: 'rsv_seed',
          reservedVersion: 1,
          allocationStats: { sticky: true, coldStart: false, candidateCount: 1 },
          syncStats: { mode: 'incremental', bytes: 0, files: 0 },
        }
      case 'assigned':
        return {
          ...base,
          runnerId: 'run_1',
          readyAt: model.now,
          assignedAt: model.now,
          reservationId: 'rsv_seed',
          reservedVersion: 1,
          runnerEpoch: 1,
          executionId: 'exe_seed',
          allocationStats: { sticky: true, coldStart: false, candidateCount: 1 },
          syncStats: { mode: 'incremental', bytes: 0, files: 0 },
        }
      case 'running':
        return {
          ...base,
          runnerId: 'run_1',
          readyAt: model.now,
          assignedAt: model.now,
          startedAt: model.now,
          reservationId: 'rsv_seed',
          reservedVersion: 1,
          runnerEpoch: 1,
          executionId: 'exe_seed',
          allocationStats: { sticky: true, coldStart: false, candidateCount: 1 },
          syncStats: { mode: 'incremental', bytes: 0, files: 0 },
        }
      case 'succeeded':
      case 'failed':
      case 'expired':
      case 'canceled':
        return {
          ...base,
          runnerId: 'run_1',
          finishedAt: model.now,
          errorCode: status === 'expired' ? 'LEASE_EXPIRED' : null,
          error: status === 'failed' || status === 'expired' ? 'seeded failure' : null,
        }
      default: {
        const _exhaustive: never = status
        throw new Error(`unhandled status ${_exhaustive}`)
      }
    }
  })()

  const job: Job = { ...withStatusFields, ...overrides, id, status }
  const m = { ...model, jobs: new Map(model.jobs) }
  m.jobs.set(id, job)
  return { model: m, job }
}

export { createModel }

/**
 * 状态机测试用的取消发起方。**事件上的 `actor` 是必填的**——设成可选会让"忘了传"和
 * "确实没有发起方"同形，而后者不存在：每一次取消都有人发起（迁移 0017）。
 * 这些测试关心的是状态迁移本身，不是发起方是谁，所以统一用这一个常量。
 */
export const TEST_ACTOR = { kind: 'project-token', id: 'tok_test' } as const
