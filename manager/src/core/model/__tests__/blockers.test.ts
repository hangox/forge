// manager/src/core/model/__tests__/blockers.test.ts
//
// docs/testing/02-状态机模型测试.md §6「7 个 BLOCKER 的模型验收」。
//
// B3（同步规则时序）、B6（full/worktree 恢复）、B7（metadata/owner 权限位）三个 BLOCKER
// 的最终断言需要文件系统或 git（doc 原文也这么说："B3、B6、B7 的最终断言需要文件系统或
// git，模型层先测决策与错误码"）——而且它们描述的其实是 **runner 的 workspace/同步子系统**
// 状态（syncRulesHash、WORKSPACE_RESERVED/LOCKED、mode 权限位），不是本文件覆盖的 job 状态机。
// 这三个不在这里测；job 状态机能验的部分（比如 RESERVATION_MISMATCH）已经在
// races.test.ts §5.2 覆盖。

import { describe, expect, test } from 'vitest'
import { createModel } from '../reducer.ts'
import { makeReduce, makeRunner, seedJobInStatus, withRunners, TEST_ACTOR } from './helpers.ts'

describe('B1 真排队：连续提交 3 条同工程', () => {
  test('queue/queue/queue → 第 2、3 条 waiting；前驱终态按 createdAt 顺序提升；waiting 不同步不占槽', () => {
    const reduce = makeReduce()
    let model = withRunners(createModel(0), makeRunner('run_1'))

    const j1 = reduce(model, { type: 'Submit', jobId: 'job_1', projectId: 'prj_1', project: 'acme-app', })
    model = j1.model
    const j2 = reduce(model, { type: 'Submit', jobId: 'job_2', projectId: 'prj_1', project: 'acme-app', })
    model = j2.model
    const j3 = reduce(model, { type: 'Submit', jobId: 'job_3', projectId: 'prj_1', project: 'acme-app', })
    model = j3.model

    expect(model.jobs.get(j1.jobId!)!.status).toBe('leased')
    expect(model.jobs.get(j2.jobId!)!.status).toBe('waiting')
    expect(model.jobs.get(j3.jobId!)!.status).toBe('waiting')
    // waiting 不占槽：runnerId 为空，不计入任何 runner 的活跃 job 数
    expect(model.jobs.get(j2.jobId!)!.runnerId).toBeNull()
    expect(model.jobs.get(j3.jobId!)!.runnerId).toBeNull()
    // waiting 不可同步：没有 lease，client 不会去调同步接口（协议层面的约束，这里验证前置条件——
    // 没有 leaseExpiresAt 就没有 job_secret 对应的同步授权窗口）
    expect(model.jobs.get(j2.jobId!)!.leaseExpiresAt).toBeNull()

    const done1 = reduce(model, { type: 'Cancel', jobId: j1.jobId!, actor: TEST_ACTOR })
    model = done1.model
    expect(model.jobs.get(j2.jobId!)!.status).toBe('leased') // 严格按 createdAt：j2 先于 j3
    expect(model.jobs.get(j3.jobId!)!.status).toBe('waiting')

    const done2 = reduce(model, { type: 'Cancel', jobId: j2.jobId!, actor: TEST_ACTOR })
    model = done2.model
    expect(model.jobs.get(j3.jobId!)!.status).toBe('leased') // 轮到 j3
  })
})

describe('B2 JobSpec 身份：queued → assign 后 deviceId/project/workspace 必须一致且非空', () => {
  test('Assign 产出的 job 记录携带完整身份信息，可据此拼出 JobSpec', () => {
    const reduce = makeReduce()
    const model = withRunners(createModel(0), makeRunner('run_1'))
    const { model: seeded, job } = seedJobInStatus(model, 'queued', { projectId: 'prj_x', project: 'acme-app' })

    const r = reduce(seeded, { type: 'Assign', runnerId: 'run_1', executionId: 'exe_1' })
    expect(r.kind).toBe('accepted')
    const assigned = r.model.jobs.get(job.id)!

    // JobSpec 必填的身份字段（runner/02 B2，身份模型改造后）：projectId/project/workspace
    // （由 projectId + workspaceTag 推出）/executionId，这里验证 job 记录本身已经具备拼出它们
    // 的全部信息，且没有一个是空的。
    expect(assigned.projectId).toBe('prj_x')
    expect(assigned.project).toBe('acme-app')
    expect(assigned.projectId).toBeTruthy()
    expect(assigned.project).toBeTruthy()
    expect(assigned.executionId).toBeTruthy()
    expect(assigned.runnerId).toBe('run_1')
  })
})

describe('B4 三条不变量（design/03，job 状态机层面能验证的部分）', () => {
  test('不变量 1：没有 Ready 事件，job 永远不会自己跑到 queued（推送失败等于什么都没发生）', () => {
    const reduce = makeReduce()
    const model = withRunners(createModel(0), makeRunner('run_1'))
    const { model: seeded, job } = seedJobInStatus(model, 'syncing')

    // 模拟"推送失败"：client 侧不调用 Ready，只是反复续租（stat 校验失败后的正常行为）
    const renewed = reduce(seeded, { type: 'RenewLease', jobId: job.id })
    expect(renewed.model.jobs.get(job.id)!.status).toBe('syncing') // 仍不是 ready/queued
  })

  test('不变量 2：ready 之后继续尝试用不同 reservation 写入，必须 RESERVATION_MISMATCH 被拒——已在 races.test.ts §5.2 覆盖', () => {
    // 占位交叉引用，避免同一断言在两个文件里重复维护；这里只做一次最小烟雾测试。
    const reduce = makeReduce()
    const model = withRunners(createModel(0), makeRunner('run_1'))
    const { model: seeded, job } = seedJobInStatus(model, 'leased')
    const reg = reduce(seeded, { type: 'RegisterReservation', jobId: job.id, runnerId: 'run_1', reservationId: 'rsv_a', manifestVersion: 1 })
    const readyWrongVersion = reduce(reg.model, {
      type: 'Ready',
      jobId: job.id,
      reservationId: 'rsv_a',
      manifestVersion: 2, // 冒充"文件已经变了"
      syncStats: { mode: 'incremental', bytes: 0, files: 0 },
    })
    expect(readyWrongVersion.kind).toBe('rejected')
    expect(readyWrongVersion.code).toBe('RESERVATION_MISMATCH')
  })

  test('不变量 3：只挂 SSE（不 renew、不 poll）的 job，一个 keepalive 周期内必须收到 expired+done', () => {
    const reduce = makeReduce()
    const model = withRunners(createModel(0), makeRunner('run_1'))
    const { model: seeded, job } = seedJobInStatus(model, 'syncing')

    // "SSE keepalive" 在真实系统里每 15s 一次，本质是"有人问了一下现在几点"——
    // 用 AdvanceTime 模拟：租约 60s 到期后，下一次任意查询（这里用 AdvanceTime 本身，
    // 对应 manager/03 五个惰性检查触发点之一"每次 SSE keepalive"）必须让它翻到 expired。
    const advanced = reduce(seeded, { type: 'AdvanceTime', to: seeded.now + 60_000 + 1 })
    const j = advanced.model.jobs.get(job.id)!
    expect(j.status).toBe('expired')
    expect(advanced.model.emitted.some((e) => e.type === 'status' && e.jobId === job.id && e.status === 'expired')).toBe(true)
    expect(advanced.model.emitted.some((e) => e.type === 'done' && e.jobId === job.id)).toBe(true)
  })
})

describe('B5 执行恢复：新 epoch、activeJobs 消失、心跳超时、迟到 result', () => {
  test('新 epoch 首次心跳：旧 epoch 下 assigned/running 全部 RUNNER_RESTARTED，已补交 result 的不受影响', () => {
    const reduce = makeReduce()
    const model = withRunners(createModel(0), makeRunner('run_1', { epoch: 1 }))
    const { model: m1, job: jobA } = seedJobInStatus(model, 'running')
    const { model: m2, job: jobB } = seedJobInStatus(m1, 'running', { projectId: 'prj_2' })

    // jobB 先补交了 result（succeeded），jobA 还没有
    const resultB = reduce(m2, {
      type: 'RunnerResult',
      jobId: jobB.id,
      executionId: jobB.executionId!,
      result: { status: 'succeeded', artifacts: [], error: null, errorCode: null, executionStats: { imageBuilt: false, durationMs: 1 } },
    })

    const heartbeat = reduce(resultB.model, { type: 'Heartbeat', runnerId: 'run_1', epoch: 2, activeJobs: [] })
    expect(heartbeat.model.jobs.get(jobA.id)!.status).toBe('failed')
    expect(heartbeat.model.jobs.get(jobA.id)!.errorCode).toBe('RUNNER_RESTARTED')
    expect(heartbeat.model.jobs.get(jobB.id)!.status).toBe('succeeded') // 不受影响
  })

  test('同 epoch 内 activeJobs 消失（外部 kill）：一个心跳周期内 EXECUTION_LOST', () => {
    const reduce = makeReduce()
    const model = withRunners(createModel(0), makeRunner('run_1', { epoch: 1 }))
    const { model: seeded, job } = seedJobInStatus(model, 'running')

    const heartbeat = reduce(seeded, { type: 'Heartbeat', runnerId: 'run_1', epoch: 1, activeJobs: [] }) // 该 job 不在 activeJobs 里
    expect(heartbeat.model.jobs.get(job.id)!.status).toBe('failed')
    expect(heartbeat.model.jobs.get(job.id)!.errorCode).toBe('EXECUTION_LOST')
  })

  test('#109：assigned 缺席 activeJobs，宽限期内（< ASSIGNED_GRACE_MS）不判 EXECUTION_LOST，防"下发窗口撞心跳"竞态', () => {
    const reduce = makeReduce()
    const model = withRunners(createModel(0), makeRunner('run_1', { epoch: 1 }))
    // assignedAt = model.now = 0：刚下发、runner 还没把 job 登记进 activeJobs 的窗口
    const { model: seeded, job } = seedJobInStatus(model, 'assigned')

    const heartbeat = reduce(seeded, { type: 'Heartbeat', runnerId: 'run_1', epoch: 1, activeJobs: [] })
    expect(heartbeat.model.jobs.get(job.id)!.status).toBe('assigned') // 宽限期内缺席，不判死
    expect(heartbeat.model.jobs.get(job.id)!.errorCode).toBeNull()
  })

  test('#109：assigned 缺席 activeJobs 超过 ASSIGNED_GRACE_MS 判 EXECUTION_LOST（宽限只覆盖下发窗口，不是无限）', () => {
    const reduce = makeReduce()
    const model = withRunners(createModel(0), makeRunner('run_1', { epoch: 1 }))
    const { model: seeded, job } = seedJobInStatus(model, 'assigned') // assignedAt = 0

    const advanced = reduce(seeded, { type: 'AdvanceTime', to: 20_000 }) // = ASSIGNED_GRACE_MS
    const heartbeat = reduce(advanced.model, { type: 'Heartbeat', runnerId: 'run_1', epoch: 1, activeJobs: [] })
    expect(heartbeat.model.jobs.get(job.id)!.status).toBe('failed')
    expect(heartbeat.model.jobs.get(job.id)!.errorCode).toBe('EXECUTION_LOST')
  })

  test('心跳超时：保持 running + uncertainSince，不自动 failed、不释放槽、不重派', () => {
    const reduce = makeReduce()
    const model = withRunners(createModel(0), makeRunner('run_1', { epoch: 1, lastHeartbeatAt: 0 }))
    const { model: seeded, job } = seedJobInStatus(model, 'running')

    const advanced = reduce(seeded, { type: 'AdvanceTime', to: 30_001 }) // > HEARTBEAT_OFFLINE_MS
    const j = advanced.model.jobs.get(job.id)!
    expect(j.status).toBe('running') // 没有自动判死
    expect(j.uncertainSince).toBe(30_001)
    expect(advanced.model.emitted.some((e) => e.type === 'uncertain' && e.jobId === job.id)).toBe(true)

    // 不释放槽：仍占用 runner，尝试把它排进 Assign 候选是不可能的（它不是 queued）
    const assignAttempt = reduce(advanced.model, { type: 'Assign', runnerId: 'run_1', executionId: 'exe_new' })
    expect(assignAttempt.kind).toBe('empty') // 没有别的 queued job 可领，job 本身也没被腾出来重派
  })

  test('迟到 result：与 uncertain 竞争的完整闭环已在 races.test.ts §5.3 覆盖', () => {
    expect(true).toBe(true) // 交叉引用占位，避免重复维护同一组断言
  })
})
