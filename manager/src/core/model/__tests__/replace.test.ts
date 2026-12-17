// manager/src/core/model/__tests__/replace.test.ts
//
// 专项覆盖 replaceJobId（取代旧 onConflict='replace'）的两条路径（reviewer 用真实事件序列复现的
// BLOCKER，见 reducer.ts handleSubmit 里那段"【BLOCKER 修复】"注释）。之前这条路径完全没有专门
// 测试——`properties.test.ts` 的随机生成器虽然会生成 replace 事件，但 2000 轮性质测试也没撞上，
// 因为"active 恰好处于 assigned/running 时收到 replace"是需要好几个低概率条件叠在一起的场景，
// 均匀随机采样天然稀释掉了（见 properties.test.ts 里新增的有偏场景生成器）。

import { describe, expect, test } from 'vitest'
import { checkInvariants } from '../invariants.ts'
import { createModel, createReducer } from '../reducer.ts'
import { defaultPickRunner } from '../picker.ts'
import { makeReduce, makeRunner, seedJobInStatus, withRunners } from './helpers.ts'

function expectNoInvariantViolation(model: ReturnType<typeof createModel>) {
  expect(checkInvariants(model)).toEqual([])
}

function activeJobCount(model: ReturnType<typeof createModel>, projectId: string, project: string) {
  return [...model.jobs.values()].filter(
    (j) =>
      j.projectId === projectId &&
      j.project === project &&
      ['leased', 'syncing', 'ready', 'queued', 'assigned', 'running'].includes(j.status),
  ).length
}

describe('replace：旧 job 无容器在跑（leased/syncing/queued）→ 同步取消，新 job 立即 leased', () => {
  // 注意：'waiting' 不在这个列表里——它根本不算"活跃"（不占槽，findActiveJob 找不到它），
  // 如果唯一存在的 job 是 waiting，replace 走的是"无 active job"的普通分配路径，不是这里
  // 要测的"取消旧 active 再分配"路径，混进来会造成误导。
  const noContainerStatuses = ['leased', 'syncing', 'queued'] as const

  for (const status of noContainerStatuses) {
    test(`旧 active 处于 ${status} 时，replace 立即生效`, () => {
      const reduce = makeReduce()
      const model = withRunners(createModel(0), makeRunner('run_1'))
      const { model: seeded, job: oldJob } = seedJobInStatus(model, status)

      const r = reduce(seeded, {
        type: 'Submit',
        jobId: 'job_1',
        projectId: oldJob.projectId,
        project: oldJob.project,
        replaceJobId: oldJob.id,
      })
      expect(r.kind).toBe('accepted')
      expect(r.model.jobs.get(oldJob.id)!.status).toBe('canceled')
      const newJob = r.model.jobs.get(r.jobId!)!
      expect(newJob.status).toBe('leased') // 立即分配，不用等
      expect(activeJobCount(r.model, oldJob.projectId, oldJob.project)).toBe(1)
      expectNoInvariantViolation(r.model)
    })
  }
})

describe('replace：旧 job 有容器在跑（assigned/running）→ 只能请求取消，新 job 先 waiting', () => {
  const containerRunningStatuses = ['assigned', 'running'] as const

  for (const status of containerRunningStatuses) {
    test(`旧 active 处于 ${status} 时，新 job 落 waiting，不变量 1 全程成立`, () => {
      const reduce = makeReduce()
      const model = withRunners(createModel(0), makeRunner('run_1'))
      const { model: seeded, job: oldJob } = seedJobInStatus(model, status)

      const r = reduce(seeded, {
        type: 'Submit',
        jobId: 'job_2',
        projectId: oldJob.projectId,
        project: oldJob.project,
        replaceJobId: oldJob.id,
      })
      expect(r.kind).toBe('accepted')

      const old = r.model.jobs.get(oldJob.id)!
      expect(old.status).toBe(status) // 状态不变——只是"请求"取消
      expect(old.cancelRequestedAt).toBe(r.model.now)

      const newJob = r.model.jobs.get(r.jobId!)!
      expect(newJob.status).toBe('waiting') // 关键断言：不能立即 leased
      expect(newJob.runnerId).toBeNull()

      // 核心：任何时刻同一 (device,project) 最多一个活跃 job
      expect(activeJobCount(r.model, oldJob.projectId, oldJob.project)).toBe(1)
      expectNoInvariantViolation(r.model)

      // 旧 job 的 cancel 被 ack（runner 报 result）之后，新 job 应该自然被提升
      const ack = reduce(r.model, {
        type: 'RunnerResult',
        jobId: oldJob.id,
        executionId: old.executionId!,
        result: {
          status: 'succeeded', // 用户取消意图优先于晚到的执行结果，无论 runner 报什么都落 canceled
          artifacts: [],
          error: null,
          errorCode: null,
          executionStats: { imageBuilt: false, durationMs: 1 },
        },
      })
      expect(ack.model.jobs.get(oldJob.id)!.status).toBe('canceled')
      expect(ack.model.jobs.get(r.jobId!)!.status).toBe('leased') // 新 job 被自然提升
      expect(activeJobCount(ack.model, oldJob.projectId, oldJob.project)).toBe(1)
      expectNoInvariantViolation(ack.model)
    })
  }

  test('replaceJobId 精确取消指定的 job：同 project 更老的 waiting 不被连带取消（精确取消语义）', () => {
    const reduce = makeReduce()
    const model = withRunners(createModel(0), makeRunner('run_1'))
    const { model: seeded, job: oldJob } = seedJobInStatus(model, 'running')
    // 手动种一条更老的 waiting（同 project 但不同 job）——旧 onConflict='replace' 会把它一并取消，
    // 新 replaceJobId 只精确取消 client 点名的那一个，这条 waiting 保持原样。
    const staleWaiting = {
      ...oldJob,
      id: 'stale_waiting',
      status: 'waiting' as const,
      runnerId: null,
      executionId: null,
      runnerEpoch: null,
      reservationId: null,
      reservedVersion: null,
      readyAt: null,
      assignedAt: null,
      startedAt: null,
      createdAt: -1,
      allocationStats: null,
      syncStats: null,
      executionStats: null,
    }
    const withStale = { ...seeded, jobs: new Map(seeded.jobs).set(staleWaiting.id, staleWaiting) }

    const r = reduce(withStale, {
      type: 'Submit',
      jobId: 'job_3',
      projectId: oldJob.projectId,
      project: oldJob.project,
      replaceJobId: oldJob.id,
    })
    // 只点名 oldJob → 只有它被请求取消；stale_waiting 保持 waiting（精确取消，不连坐）。
    expect(r.model.jobs.get(oldJob.id)!.cancelRequestedAt).not.toBeNull()
    expect(r.model.jobs.get('stale_waiting')!.status).toBe('waiting')
    expectNoInvariantViolation(r.model)
  })
})

describe('回归：reviewer 复现的确切序列（Submit→RenewLease→RegisterReservation→Ready→Assign→Submit(replace)）', () => {
  test('全程不变量 1 成立，任何时刻活跃 job 数 ≤ 1', () => {
    const reduce = makeReduce()
    let model = withRunners(createModel(0), makeRunner('run_1'))

    const submitA = reduce(model, { type: 'Submit', jobId: 'job_4', projectId: 'prj_1', project: 'p', })
    model = submitA.model
    expectNoInvariantViolation(model)
    const jobAId = submitA.jobId!

    const renew = reduce(model, { type: 'RenewLease', jobId: jobAId })
    model = renew.model
    expectNoInvariantViolation(model)

    const reg = reduce(model, {
      type: 'RegisterReservation',
      jobId: jobAId,
      runnerId: 'run_1',
      reservationId: 'rsv_1',
      manifestVersion: 1,
    })
    model = reg.model
    expectNoInvariantViolation(model)

    const ready = reduce(model, {
      type: 'Ready',
      jobId: jobAId,
      reservationId: 'rsv_1',
      manifestVersion: 1,
      syncStats: { mode: 'incremental', bytes: 0, files: 0 },
    })
    model = ready.model
    expectNoInvariantViolation(model)

    const assign = reduce(model, { type: 'Assign', runnerId: 'run_1', executionId: 'exe_1' })
    model = assign.model
    expect(model.jobs.get(jobAId)!.status).toBe('assigned')
    expectNoInvariantViolation(model)

    // 这一步曾经是 bug 复现点：A 仍是 assigned，B 却已经 leased，同时两个活跃 job
    const submitB = reduce(model, { type: 'Submit', jobId: 'job_5', projectId: 'prj_1', project: 'p', replaceJobId: jobAId })
    model = submitB.model
    const jobBId = submitB.jobId!

    expect(model.jobs.get(jobAId)!.status).toBe('assigned') // 仍在跑，只是被请求取消
    expect(model.jobs.get(jobAId)!.cancelRequestedAt).not.toBeNull()
    expect(model.jobs.get(jobBId)!.status).toBe('waiting') // 不能立即 leased
    expect(activeJobCount(model, 'prj_1', 'p')).toBe(1)
    expectNoInvariantViolation(model)
  })
})

describe('回归（2026-08-26 真机部署）：有空闲 runner 时 replace 也必须生效', () => {
  // 上面几组测试全部只注册了一台 runner（properties.test.ts:303-306 也解释了为什么要锁单
  // runner 才能稳定复现"无空闲→精确取消→落 waiting"路径）——这正好把今天的真机 bug 完美地
  // 藏在了测试盲区里：旧 handleSubmit 先 pickRunner，只有在"找不到空闲 runner"这个分支里才
  // 处理 replaceJobId；单 runner 场景下"旧 job 占着 run_1"天然等于"没有空闲 runner"，兜住了
  // replaceJobId 分支，掩盖了它其实被摆错了位置。生产环境几乎总有台 runner 空着（这次部署 5
  // 台机器常态空闲），所以旧代码在日常场景下 --replace 等于完全不工作：旧 job 从未被取消，
  // 新 job 径直派到别的空闲 runner，两个 job 并行跑到底。
  //
  // 这里显式注册两台 runner，把"旧 job 占 run_1、run_2 空闲"造出来，专门抓这条路径。

  for (const status of ['leased', 'syncing', 'queued'] as const) {
    test(`旧 active 处于 ${status}（占 run_1）、run_2 空闲：旧 job 仍必须被同步取消`, () => {
      const reduce = makeReduce()
      const model = withRunners(createModel(0), makeRunner('run_1'), makeRunner('run_2'))
      const { model: seeded, job: oldJob } = seedJobInStatus(model, status)

      const r = reduce(seeded, {
        type: 'Submit',
        jobId: 'job_multi_1',
        projectId: oldJob.projectId,
        project: oldJob.project,
        replaceJobId: oldJob.id,
      })
      expect(r.kind).toBe('accepted')
      // 关键断言：旧 bug 下这里会是原状态（比如仍是 'queued'），因为 pickRunner 直接挑中
      // run_2 leased 返回，replaceJobId 那段代码从未被执行到。
      expect(r.model.jobs.get(oldJob.id)!.status).toBe('canceled')
      const newJob = r.model.jobs.get(r.jobId!)!
      expect(newJob.status).toBe('leased')
      // 落在 run_1（不是 run_2）：同步取消让 run_1 立刻腾出来，粘性策略
      // （preferredRunnerId：project 最近一次用过的 runner）优先复用它，避免 run_2 冷启动。
      // 这不是本次修复要保证的东西，只是记录下确定性行为，避免以后误改。
      expect(newJob.runnerId).toBe('run_1')
      expect(activeJobCount(r.model, oldJob.projectId, oldJob.project)).toBe(1)
      expectNoInvariantViolation(r.model)
    })
  }

  for (const status of ['assigned', 'running'] as const) {
    test(`旧 active 处于 ${status}（容器已在 run_1 上跑）、run_2 空闲：旧 job 必须收到 cancelRequestedAt，新 job 立即上 run_2`, () => {
      const reduce = makeReduce()
      const model = withRunners(createModel(0), makeRunner('run_1'), makeRunner('run_2'))
      const { model: seeded, job: oldJob } = seedJobInStatus(model, status)

      const r = reduce(seeded, {
        type: 'Submit',
        jobId: 'job_multi_2',
        projectId: oldJob.projectId,
        project: oldJob.project,
        replaceJobId: oldJob.id,
      })
      expect(r.kind).toBe('accepted')

      const old = r.model.jobs.get(oldJob.id)!
      expect(old.status).toBe(status) // 容器已经在跑，取消只能异步请求，状态不会立刻变
      // 今天真机复现的确切症状：这里曾经永远是 null——replaceJobId 分支被 pickRunner 提前
      // return 挡在了后面，根本没执行到，旧 job 收不到任何取消信号，一直跑到自然结束。
      expect(old.cancelRequestedAt).not.toBeNull()
      expect(old.cancelRequestedAt).toBe(r.model.now)

      const newJob = r.model.jobs.get(r.jobId!)!
      expect(newJob.status).toBe('leased') // 有空闲 runner，不需要等
      expect(newJob.runnerId).toBe('run_2')

      // 两个活跃 job 短暂并存是异步取消固有的过渡态，不是新引入的问题：不变量 1 按
      // (runnerId, project) 分组，run_1/run_2 是不同 key，互不冲突（invariants.ts 注释里
      // 「决策 2」：冲突只发生在同一台 runner 内部）。
      expect(activeJobCount(r.model, oldJob.projectId, oldJob.project)).toBe(2)
      expectNoInvariantViolation(r.model)

      // 旧 job 的 cancel 被 ack 之后应该正常终结，新 job 不受影响（它早就在 run_2 上跑着）。
      const ack = reduce(r.model, {
        type: 'RunnerResult',
        jobId: oldJob.id,
        executionId: old.executionId!,
        result: {
          status: 'succeeded',
          artifacts: [],
          error: null,
          errorCode: null,
          executionStats: { imageBuilt: false, durationMs: 1 },
        },
      })
      expect(ack.model.jobs.get(oldJob.id)!.status).toBe('canceled')
      expect(ack.model.jobs.get(r.jobId!)!.status).toBe('leased')
      expectNoInvariantViolation(ack.model)
    })
  }

  test('跨 project 保护在有空闲 runner 时依然生效：replaceJobId 指向别的 project 就忽略替换、按普通提交处理，并留痕告警', () => {
    const warnings: string[] = []
    const reduce = createReducer({ pickRunner: defaultPickRunner, warn: (msg) => warnings.push(msg) })
    const model = withRunners(createModel(0), makeRunner('run_1'), makeRunner('run_2'))
    const { model: seeded, job: otherProjectJob } = seedJobInStatus(model, 'running', {
      projectId: 'prj_other',
      project: 'other',
    })

    const r = reduce(seeded, {
      type: 'Submit',
      jobId: 'job_multi_3',
      projectId: 'prj_1',
      project: 'p',
      replaceJobId: otherProjectJob.id,
    })

    expect(r.kind).toBe('accepted')
    // 别的 project 的 job 原封不动，没有被误取消。
    expect(r.model.jobs.get(otherProjectJob.id)!.status).toBe('running')
    expect(r.model.jobs.get(otherProjectJob.id)!.cancelRequestedAt).toBeNull()
    // 本次提交按普通提交处理：有空闲 runner，立即 leased。
    const newJob = r.model.jobs.get(r.jobId!)!
    expect(newJob.status).toBe('leased')
    // 留痕：这本不该发生（client 只会传自己记下的 id），但发生时必须可查。
    expect(warnings).toHaveLength(1)
    expect(warnings[0]).toContain(otherProjectJob.id)
    expectNoInvariantViolation(r.model)
  })
})

describe('回归（2026-09-03 真机部署）：旧 job 已终态时，replace 必须原样放行，不得回写成 canceled', () => {
  // 根因：cancelForReplace 的 else 分支原来对"非 assigned/running"一律置 canceled，
  // 隐含假设「不是 assigned/running ⇒ 还没跑完」——但 builds.ts 加载 replaceJobId 指向的
  // target 时有意不筛状态（注释：active 判断 + replace 策略都要看到全集），已终态的 job
  // 同样会走到这里。于是一个真正 succeeded、产物已经回传的 job 被直接改写成 canceled：
  // cancelAckAt 被设成 model.now（走的是"直接终态"分支），cancelRequestedAt 却仍是
  // null（没走"请求取消"分支）——这正是真机上三条 job（job_5SA90Nnwb6DL 等）的确切症状。
  //
  // 已终态的 job 被 replaceJobId 指向，语义上等价于 handleSubmit 顶部那句「target
  // undefined = 上次那个已经跑完，良性，静默继续」——理应同样不产生任何写入。
  const terminalStatuses = ['succeeded', 'failed', 'expired', 'canceled'] as const

  for (const status of terminalStatuses) {
    test(`旧 job 已是 ${status}：status/finishedAt/cancelAckAt/cancelRequestedAt 全部不变，新 job 按普通提交处理`, () => {
      const reduce = makeReduce()
      const model = withRunners(createModel(0), makeRunner('run_1'))
      const { model: seeded, job: oldJob } = seedJobInStatus(model, status)

      const r = reduce(seeded, {
        type: 'Submit',
        jobId: 'job_terminal_replace',
        projectId: oldJob.projectId,
        project: oldJob.project,
        replaceJobId: oldJob.id,
      })

      expect(r.kind).toBe('accepted')
      const old = r.model.jobs.get(oldJob.id)!
      // 核心断言（加守卫之前会失败）：一个真正跑完的 job 不能被"替换"操作悄悄改写。
      expect(old.status).toBe(status)
      expect(old.finishedAt).toBe(oldJob.finishedAt)
      expect(old.cancelAckAt).toBeNull()
      expect(old.cancelRequestedAt).toBeNull()

      // 新 job 按普通提交处理——没有"占用中的活跃 job"挡路，有空闲 runner 就立即 leased，
      // 等价于旧 job 根本不存在时的行为。
      const newJob = r.model.jobs.get(r.jobId!)!
      expect(newJob.status).toBe('leased')
      expectNoInvariantViolation(r.model)
    })
  }

  test('旧 job 是 running（回归门槛：终态守卫不能误伤仍在跑的活跃 job）：仍然只设 cancelRequestedAt，状态不变', () => {
    const reduce = makeReduce()
    const model = withRunners(createModel(0), makeRunner('run_1'))
    const { model: seeded, job: oldJob } = seedJobInStatus(model, 'running')

    const r = reduce(seeded, {
      type: 'Submit',
      jobId: 'job_running_replace_regress',
      projectId: oldJob.projectId,
      project: oldJob.project,
      replaceJobId: oldJob.id,
    })

    expect(r.kind).toBe('accepted')
    const old = r.model.jobs.get(oldJob.id)!
    expect(old.status).toBe('running') // 状态不变，只是"请求"取消——原有正确行为，不能改坏
    expect(old.cancelRequestedAt).toBe(r.model.now)
    expect(old.cancelAckAt).toBeNull() // 还没真正终结
    expectNoInvariantViolation(r.model)
  })
})
