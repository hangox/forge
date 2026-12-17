// manager/src/core/model/invariants.ts
//
// docs/testing/02-状态机模型测试.md §4「全局不变量」的可执行版本。
// 每次 reduce() 之后都应该能拿 assertInvariants(model) 跑一遍——不变量测试与性质测试共用这一份检查。

import type { Job, JobStatus, Model } from './types.ts'
import { ACTIVE_JOB_STATUSES, isTerminal, SLOT_OCCUPYING_STATUSES } from './types.ts'

export class InvariantViolation extends Error {
  constructor(
    public readonly invariant: number,
    message: string,
  ) {
    super(`不变量 ${invariant} 被违反: ${message}`)
  }
}

function byRunnerProject(jobs: Job[]) {
  const map = new Map<string, Job[]>()
  for (const j of jobs) {
    // runnerId 为 null 的 waiting job 不会进 ACTIVE_JOB_STATUSES，分组键 "null::project" 无害。
    const key = `${j.runnerId}::${j.project}`
    const arr = map.get(key) ?? []
    arr.push(j)
    map.set(key, arr)
  }
  return map
}

export function checkInvariants(model: Model): string[] {
  const violations: string[] = []
  const jobs = [...model.jobs.values()]

  // 1. 同 (runnerId, project) 最多一个 leased..running 活跃 job；可有多个 waiting。
  //    （身份模型改造 决策 2）：共享 workspace 是每台 runner 各一份（workspaces PK 是
  //    (runnerId, projectId)），冲突只发生在同一台 runner 内部——所以按 runner 维度串行，
  //    不按 project 全局串行（后者会把整个 project 锁成单管道、多台 runner 只能用一台）。
  for (const [key, group] of byRunnerProject(jobs)) {
    const activeCount = group.filter((j) => ACTIVE_JOB_STATUSES.has(j.status)).length
    if (activeCount > 1) {
      violations.push(`[1] ${key} 同时有 ${activeCount} 个活跃 job（应 ≤ 1）`)
    }
  }

  for (const job of jobs) {
    // 2. waiting 的 runnerId/leaseExpiresAt/reservationId/executionId 全为空，且不占 runner 槽。
    if (job.status === 'waiting') {
      if (
        job.runnerId !== null ||
        job.leaseExpiresAt !== null ||
        job.reservationId !== null ||
        job.executionId !== null
      ) {
        violations.push(`[2] job ${job.id} 处于 waiting 但携带了 runner/lease/reservation/execution 字段`)
      }
    }

    // 3. queued/assigned/running 必有 reservation；assigned/running 必有 runnerEpoch+executionId。
    if (job.status === 'queued' || job.status === 'assigned' || job.status === 'running') {
      if (job.reservationId === null || job.reservedVersion === null) {
        violations.push(`[3] job ${job.id} 处于 ${job.status} 但没有 reservation`)
      }
    }
    if (job.status === 'assigned' || job.status === 'running') {
      if (job.runnerEpoch === null || job.executionId === null) {
        violations.push(`[3] job ${job.id} 处于 ${job.status} 但缺 runnerEpoch/executionId`)
      }
    }

    // 5. terminal job 必有 finishedAt，不占 slot。
    if (isTerminal(job.status)) {
      if (job.finishedAt === null) {
        violations.push(`[5] 终态 job ${job.id}(${job.status}) 缺 finishedAt`)
      }
      if (SLOT_OCCUPYING_STATUSES.has(job.status)) {
        // SLOT_OCCUPYING_STATUSES 本身不含终态值，这行只是防御性冗余检查，正常不会命中
        violations.push(`[5] 终态 job ${job.id} 不应出现在占槽状态集合`)
      }
    }

    // 6. cancelFenced=true 的 execution 永远不能再改变 job 状态或结果——
    //    这条主要靠 reducer 的行为保证（迟到 result 必须 stale），这里做一条静态校验：
    //    fenced 的 job 必须已经是终态。
    if (job.cancelFenced && !isTerminal(job.status)) {
      violations.push(`[6] job ${job.id} 已 cancelFenced 但状态 ${job.status} 不是终态`)
    }

    // 7. uncertainSince != null 不等于 failed；其 slot 仍被占用，不得重派。
    if (job.uncertainSince !== null) {
      if (job.status === 'failed') {
        violations.push(`[7] job ${job.id} 同时有 uncertainSince 与 failed（应互斥）`)
      }
      if (!SLOT_OCCUPYING_STATUSES.has(job.status)) {
        violations.push(`[7] job ${job.id} 带 uncertainSince 但状态 ${job.status} 不占槽`)
      }
    }
  }

  // 4. 一个 workspace（(projectId,project) 的活跃 job）最多一个有效 reservation。
  //    因为 reservation 直接落在 job 行上、且不变量 1 已保证活跃 job 至多一个，
  //    这条在模型层是不变量 1 的推论；这里额外校验"没有孤儿 reservation"（reservation 字段
  //    出现在非活跃 job 上）。
  for (const job of jobs) {
    if (job.reservationId !== null && !ACTIVE_JOB_STATUSES.has(job.status) && !isTerminal(job.status)) {
      violations.push(`[4] job ${job.id} 状态 ${job.status} 却仍带着 reservation`)
    }
  }

  // 8. waiting 提升严格按 createdAt——这条是"提升时刻选哪一条"的顺序性质，不是任意时刻
  //    快照就能判断的静态不变量（结构上，不变量 1 已经保证同一 (projectId,project) 至多一个活跃 job，
  //    所以"同一 workspace 同时提升两条"在模型层根本构造不出满足不变量 1 的快照）。
  //    真正的顺序断言在 races.test.ts 的 5.1 场景里针对具体事件序列做。

  // 9. 三段 stats 只能各自写一次——模型层校验的是"当前值与语义状态相符"：
  //    allocationStats 只在 job 曾经历过 leased 及之后才可能非空；
  //    syncStats 只在曾到达 ready/queued 及之后才可能非空；
  //    executionStats 只在终态才可能非空——注意不能要求 startedAt 非空：assigned 阶段
  //    （镜像准备失败等启动前错误）也会带着 executionStats 直接进 failed，从未到过 running。
  for (const job of jobs) {
    if (job.syncStats !== null && job.readyAt === null) {
      violations.push(`[9] job ${job.id} 有 syncStats 但从未 ready`)
    }
    if (job.executionStats !== null && job.finishedAt === null) {
      violations.push(`[9] job ${job.id} 有 executionStats 但还没终态`)
    }
  }

  // 10（部分静态检查）：rejected/stale 事件不产生副作用——这条只能在 reducer 层通过
  // "输入输出 model 引用相等"来保证，不属于可对单个 model 快照做的静态检查，
  // 覆盖方式见 reducer.ts 与 __tests__/invalid-transitions.test.ts。

  return violations
}

export function assertInvariants(model: Model): void {
  const violations = checkInvariants(model)
  if (violations.length > 0) {
    throw new InvariantViolation(0, violations.join('\n'))
  }
}
