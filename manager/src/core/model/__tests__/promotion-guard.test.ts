// manager/src/core/model/__tests__/promotion-guard.test.ts
//
// 专项覆盖 onJobTerminal 的"进了终态 ≠ 腾出了活跃槽"blocker（reviewer 复审第二轮发现，
// 与 replace.test.ts 覆盖的第一个 blocker 同根因：把两个不同的事实当成了同一件事）。
//
// 复现 1：直接 Cancel 一个排在中间的 waiting job，不该触发任何提升——它从来没占过槽。
// 复现 2：replaceJobId 精确取消只点名的那个 job（旧 onConflict 的「连带取消更老 waiting」语义
//        已随身份模型改造删除），要验证 onJobTerminal 提升顺序在精确取消下仍然正确。

import { describe, expect, test } from 'vitest'
import { checkInvariants } from '../invariants.ts'
import { createModel } from '../reducer.ts'
import { makeReduce, makeRunner, withRunners, TEST_ACTOR } from './helpers.ts'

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

describe('复现 1：直接 Cancel 中间一条 waiting，不触发提升', () => {
  test('A leased、B/C waiting；Cancel(B) 后 A 仍 leased、C 仍 waiting，不变量 1 恒成立', () => {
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

    const cancelB = reduce(model, { type: 'Cancel', jobId: b.jobId!, actor: TEST_ACTOR })
    expect(cancelB.kind).toBe('accepted')
    model = cancelB.model

    // 核心断言：B 被取消，A 毫发无伤地继续 leased，C 毫发无伤地继续 waiting——
    // 没有任何东西被"顺手"提升。
    expect(model.jobs.get(a.jobId!)!.status).toBe('leased')
    expect(model.jobs.get(b.jobId!)!.status).toBe('canceled')
    expect(model.jobs.get(c.jobId!)!.status).toBe('waiting') // 不是 leased！
    expect(activeJobCount(model, 'prj_1', 'p')).toBe(1)
    // 没有指向 C 的 allocated 事件（错误提升的直接证据）
    expect(model.emitted.some((e) => e.type === 'allocated' && e.jobId === c.jobId)).toBe(false)
    expectNoInvariantViolation(model)
  })

  test('A leased、仅 B waiting（无第三条）；Cancel(B) 后 A 仍 leased，B 终态，没有提升目标', () => {
    const reduce = makeReduce()
    let model = withRunners(createModel(0), makeRunner('run_1'))
    const a = reduce(model, { type: 'Submit', jobId: 'job_4', projectId: 'prj_1', project: 'p', })
    model = a.model
    const b = reduce(model, { type: 'Submit', jobId: 'job_5', projectId: 'prj_1', project: 'p', })
    model = b.model

    const cancelB = reduce(model, { type: 'Cancel', jobId: b.jobId!, actor: TEST_ACTOR })
    model = cancelB.model
    expect(model.jobs.get(a.jobId!)!.status).toBe('leased')
    expect(model.jobs.get(b.jobId!)!.status).toBe('canceled')
    expect(activeJobCount(model, 'prj_1', 'p')).toBe(1)
    expectNoInvariantViolation(model)
  })
})

describe('复现 2：replaceJobId 精确取消 + onJobTerminal 提升顺序（旧 onConflict 连带取消语义已删除）', () => {
  test('A leased（无容器）、B/C waiting；Submit(replaceJobId=A) 只精确取消 A，onJobTerminal 提升最老 B，D 落 waiting', () => {
    const reduce = makeReduce()
    let model = withRunners(createModel(0), makeRunner('run_1'))

    const a = reduce(model, { type: 'Submit', jobId: 'job_6', projectId: 'prj_1', project: 'p', })
    model = a.model
    const b = reduce(model, { type: 'Submit', jobId: 'job_7', projectId: 'prj_1', project: 'p', })
    model = b.model
    const c = reduce(model, { type: 'Submit', jobId: 'job_8', projectId: 'prj_1', project: 'p', })
    model = c.model

    const replaceResult = reduce(model, {
      type: 'Submit', jobId: 'job_9', projectId: 'prj_1', project: 'p', replaceJobId: a.jobId!,
    })
    expect(replaceResult.kind).toBe('accepted')
    model = replaceResult.model
    const dId = replaceResult.jobId!

    // 精确取消：只有被点名的 A 同步 canceled；B/C 不被连坐。
    expect(model.jobs.get(a.jobId!)!.status).toBe('canceled')
    // A 腾出槽 → onJobTerminal 按 createdAt 提升最老的 waiting B（不是 D，D 此刻还没进队列）。
    expect(model.jobs.get(b.jobId!)!.status).toBe('leased')
    expect(model.jobs.get(c.jobId!)!.status).toBe('waiting')
    // D 重试 pick 时 run_1 已被 B 占 → 落 waiting。
    expect(model.jobs.get(dId)!.status).toBe('waiting')
    expect(activeJobCount(model, 'prj_1', 'p')).toBe(1) // 只有 B 活跃
    expectNoInvariantViolation(model)
  })

  test('A assigned（有容器）、B/C waiting；Submit(replaceJobId=A) 只请求取消 A，B/C 不连坐，D 落 waiting', () => {
    const reduce = makeReduce()
    let model = withRunners(createModel(0), makeRunner('run_1'))

    const a = reduce(model, { type: 'Submit', jobId: 'job_10', projectId: 'prj_1', project: 'p', })
    model = a.model
    model = reduce(model, {
      type: 'RegisterReservation', jobId: a.jobId!, runnerId: 'run_1', reservationId: 'rsv_1', manifestVersion: 1,
    }).model
    model = reduce(model, {
      type: 'Ready', jobId: a.jobId!, reservationId: 'rsv_1', manifestVersion: 1,
      syncStats: { mode: 'incremental', bytes: 0, files: 0 },
    }).model
    model = reduce(model, { type: 'Assign', runnerId: 'run_1', executionId: 'exe_1' }).model
    expect(model.jobs.get(a.jobId!)!.status).toBe('assigned')

    const b = reduce(model, { type: 'Submit', jobId: 'job_11', projectId: 'prj_1', project: 'p', })
    model = b.model
    const c = reduce(model, { type: 'Submit', jobId: 'job_12', projectId: 'prj_1', project: 'p', })
    model = c.model
    expect(model.jobs.get(b.jobId!)!.status).toBe('waiting')
    expect(model.jobs.get(c.jobId!)!.status).toBe('waiting')

    const replaceResult = reduce(model, {
      type: 'Submit', jobId: 'job_13', projectId: 'prj_1', project: 'p', replaceJobId: a.jobId!,
    })
    model = replaceResult.model
    const dId = replaceResult.jobId!

    // 精确取消：B/C 不被连坐，保持 waiting。
    expect(model.jobs.get(b.jobId!)!.status).toBe('waiting')
    expect(model.jobs.get(c.jobId!)!.status).toBe('waiting')
    // A 有容器在跑，只能记指令，状态不变。
    expect(model.jobs.get(a.jobId!)!.status).toBe('assigned')
    expect(model.jobs.get(a.jobId!)!.cancelRequestedAt).not.toBeNull()
    // D 不能立即 leased（workspace 还被 A 占着）。
    expect(model.jobs.get(dId)!.status).toBe('waiting')
    expect(activeJobCount(model, 'prj_1', 'p')).toBe(1) // 只有 A
    expectNoInvariantViolation(model)

    // A 的 cancel 被 ack 之后，onJobTerminal 提升最老的 waiting（B，不是 D）。
    const ack = reduce(model, {
      type: 'RunnerResult', jobId: a.jobId!, executionId: 'exe_1',
      result: { status: 'succeeded', artifacts: [], error: null, errorCode: null, executionStats: { imageBuilt: false, durationMs: 1 } },
    })
    expect(ack.model.jobs.get(a.jobId!)!.status).toBe('canceled')
    expect(ack.model.jobs.get(b.jobId!)!.status).toBe('leased') // B 被提升
    expect(ack.model.jobs.get(dId)!.status).toBe('waiting') // D 仍 waiting
    expect(activeJobCount(ack.model, 'prj_1', 'p')).toBe(1)
    expectNoInvariantViolation(ack.model)
  })
})
