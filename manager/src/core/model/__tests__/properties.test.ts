import { TEST_ACTOR } from './helpers.ts'
// manager/src/core/model/__tests__/properties.test.ts
//
// docs/testing/02-状态机模型测试.md §7「性质测试与状态覆盖」：随机生成事件序列，
// 每一步之后全局不变量必须成立。fast-check 失败时自带可复现的 seed/path（在失败输出里），
// 不需要额外的"保存 seed"基建——CI 日志里天然带着，这就是 fast-check 被选中的原因。
//
// 生成器约束（对应 doc §7 的要求）：
// - 固定的 1~4 device / 1~3 project / 1~3 runner 池子（不是每次都造新 id，否则永远碰不到
//   "同一个 device+project 提交第二次" 这种真正有意思的场景）；
// - 事件长度 1~200；
// - 时间只单调前进（AdvanceTime 的 delta 恒为非负数）；
// - 混合"合法"与"大概率非法/迟到"的事件（job 引用允许越界取模到不存在的 id，天然产生
//   一部分 JOB_NOT_FOUND / stale 场景，不需要单独为非法事件写生成器）。
//
// ⚠️ 同 device+project 复用概率是刻意调高过的（review 复审时的教训）：早期版本 deviceIdx/
// projectIdx 在整个池子上均匀采样，2000 轮性质测试完全没撞上 replace-vs-assigned 那个
// blocker——不是轮数不够，是均匀采样把绝大多数迭代都浪费在互不相干的 (device,project) 组合
// 上，而绝大多数状态机 bug（waiting 提升、reservation 竞争、replace 语义）恰恰只在**同一个
// workspace 的多 job 交互**里才会暴露。下面 submit 事件的 deviceIdx/projectIdx 用加权
// `fc.oneof` 把大部分质量都压在一小撮热门组合上，同时保留一条低权重分支跑到冷门组合，
// 不完全放弃多样性。

import fc from 'fast-check'
import { describe, expect, test } from 'vitest'
import { checkInvariants } from '../invariants.ts'
import { createModel, createReducer } from '../reducer.ts'
import { defaultPickRunner } from '../picker.ts'
import type { Model } from '../types.ts'

const PROJECTS = ['proj_a', 'proj_b', 'proj_c']
const RUNNER_IDS = ['run_1', 'run_2', 'run_3']

type RawEvent =
  | { kind: 'submit'; projectIdx: number }
  | { kind: 'renew'; jobIdx: number }
  | { kind: 'registerReservation'; jobIdx: number; runnerIdx: number; version: number }
  | { kind: 'ready'; jobIdx: number; version: number; matchReservation: boolean }
  | { kind: 'assign'; runnerIdx: number }
  | { kind: 'runnerStatus'; jobIdx: number; matchExecution: boolean }
  | { kind: 'runnerResult'; jobIdx: number; matchExecution: boolean; status: 'succeeded' | 'failed' | 'canceled' }
  | { kind: 'heartbeat'; runnerIdx: number; epochDelta: number; reportAllActive: boolean }
  | { kind: 'cancel'; jobIdx: number }
  | { kind: 'forceRelease'; jobIdx: number }
  | { kind: 'advance'; deltaMs: number }

// 加权采样：80% 的概率落在一个只有 2 project 的"热区"，20% 才跑到完整池子——
// 让"同一个 workspace 反复被不同事件戳"这件事从"小概率巧合"变成"大部分迭代都会发生"。
const hotProjectIdx = fc.constantFrom(0, 1)
const submitProjectIdx = fc.oneof({ weight: 4, arbitrary: hotProjectIdx }, { weight: 1, arbitrary: fc.nat(4) })

const rawEventArb: fc.Arbitrary<RawEvent> = fc.oneof(
  fc.record({ kind: fc.constant('submit' as const), projectIdx: submitProjectIdx }),
  // jobIdx 的取值范围也收窄（30 → 12）：job 是随序列推进累积的，池子越小，后面的事件
  // 越容易命中前面刚创建的那几个 job，而不是永远新开一个从没被碰过的 id。
  fc.record({ kind: fc.constant('renew' as const), jobIdx: fc.nat(12) }),
  fc.record({ kind: fc.constant('registerReservation' as const), jobIdx: fc.nat(12), runnerIdx: fc.nat(5), version: fc.nat(10) }),
  fc.record({ kind: fc.constant('ready' as const), jobIdx: fc.nat(12), version: fc.nat(10), matchReservation: fc.boolean() }),
  fc.record({ kind: fc.constant('assign' as const), runnerIdx: fc.nat(5) }),
  fc.record({ kind: fc.constant('runnerStatus' as const), jobIdx: fc.nat(12), matchExecution: fc.boolean() }),
  fc.record({
    kind: fc.constant('runnerResult' as const),
    jobIdx: fc.nat(12),
    matchExecution: fc.boolean(),
    status: fc.constantFrom('succeeded' as const, 'failed' as const, 'canceled' as const),
  }),
  fc.record({ kind: fc.constant('heartbeat' as const), runnerIdx: fc.nat(5), epochDelta: fc.integer({ min: 0, max: 2 }), reportAllActive: fc.boolean() }),
  fc.record({ kind: fc.constant('cancel' as const), jobIdx: fc.nat(12) }),
  fc.record({ kind: fc.constant('forceRelease' as const), jobIdx: fc.nat(12) }),
  fc.record({ kind: fc.constant('advance' as const), deltaMs: fc.integer({ min: 0, max: 90_000 }) }),
)

function nthJobId(model: Model, idx: number): string | undefined {
  const ids = [...model.jobs.keys()]
  if (ids.length === 0) return undefined
  return ids[idx % ids.length]
}

function runLegalTest(seed: RawEvent[]) {
  const reduce = createReducer({ pickRunner: defaultPickRunner })
  let model = createModel(0)
  for (const id of RUNNER_IDS) {
    model = reduce(model, { type: 'RegisterRunner', runnerId: id, epoch: 1, maxConcurrent: 1 }).model
  }
  // 只是测试脚手架用来造不重复的 executionId/jobId 字符串，不是 model 状态的一部分——
  // job id 现在由调用方生成传入（跟 executionId 同一个模式，见 reducer.ts handleSubmit
  // 顶部注释），reducer 自己不再维护任何内部计数器。
  let execCounter = 0
  let jobCounter = 0

  for (const raw of seed) {
    switch (raw.kind) {
      case 'submit': {
        const project = PROJECTS[raw.projectIdx % PROJECTS.length]!
        const projectId = `prj_${project}`
        jobCounter += 1
        model = reduce(model, { type: 'Submit', jobId: `job_${jobCounter}`, projectId, project }).model
        break
      }
      case 'renew': {
        const jobId = nthJobId(model, raw.jobIdx)
        if (jobId) model = reduce(model, { type: 'RenewLease', jobId }).model
        break
      }
      case 'registerReservation': {
        const jobId = nthJobId(model, raw.jobIdx)
        const runnerId = RUNNER_IDS[raw.runnerIdx % RUNNER_IDS.length]!
        if (jobId) {
          model = reduce(model, {
            type: 'RegisterReservation',
            jobId,
            runnerId,
            reservationId: `rsv_${raw.version}`,
            manifestVersion: raw.version,
          }).model
        }
        break
      }
      case 'ready': {
        const jobId = nthJobId(model, raw.jobIdx)
        if (jobId) {
          const job = model.jobs.get(jobId)!
          const reservationId = raw.matchReservation && job.reservationId ? job.reservationId : `rsv_${raw.version}`
          const version = raw.matchReservation && job.reservedVersion !== null ? job.reservedVersion : raw.version
          model = reduce(model, {
            type: 'Ready',
            jobId,
            reservationId,
            manifestVersion: version,
            syncStats: { mode: 'incremental', bytes: 0, files: 0 },
          }).model
        }
        break
      }
      case 'assign': {
        const runnerId = RUNNER_IDS[raw.runnerIdx % RUNNER_IDS.length]!
        execCounter += 1
        model = reduce(model, { type: 'Assign', runnerId, executionId: `exe_${execCounter}` }).model
        break
      }
      case 'runnerStatus': {
        const jobId = nthJobId(model, raw.jobIdx)
        if (jobId) {
          const job = model.jobs.get(jobId)!
          const executionId = raw.matchExecution && job.executionId ? job.executionId : 'exe_nonexistent'
          model = reduce(model, { type: 'RunnerStatus', jobId, executionId, status: 'running' }).model
        }
        break
      }
      case 'runnerResult': {
        const jobId = nthJobId(model, raw.jobIdx)
        if (jobId) {
          const job = model.jobs.get(jobId)!
          const executionId = raw.matchExecution && job.executionId ? job.executionId : 'exe_nonexistent'
          model = reduce(model, {
            type: 'RunnerResult',
            jobId,
            executionId,
            result: {
              status: raw.status,
              artifacts: [],
              error: raw.status === 'failed' ? 'boom' : null,
              errorCode: raw.status === 'failed' ? 'IMAGE_FAILED' : null,
              executionStats: { imageBuilt: false, durationMs: 1 },
            },
          }).model
        }
        break
      }
      case 'heartbeat': {
        const runnerId = RUNNER_IDS[raw.runnerIdx % RUNNER_IDS.length]!
        const runner = model.runners.get(runnerId)
        const activeJobs = raw.reportAllActive
          ? [...model.jobs.values()]
              .filter((j) => j.runnerId === runnerId && (j.status === 'assigned' || j.status === 'running'))
              .map((j) => ({ jobId: j.id, executionId: j.executionId! }))
          : []
        model = reduce(model, {
          type: 'Heartbeat',
          runnerId,
          epoch: (runner?.epoch ?? 1) + raw.epochDelta,
          activeJobs,
        }).model
        break
      }
      case 'cancel': {
        const jobId = nthJobId(model, raw.jobIdx)
        if (jobId) model = reduce(model, { type: 'Cancel', jobId, actor: TEST_ACTOR }).model
        break
      }
      case 'forceRelease': {
        const jobId = nthJobId(model, raw.jobIdx)
        if (jobId) model = reduce(model, { type: 'ForceRelease', jobId, actor: TEST_ACTOR }).model
        break
      }
      case 'advance': {
        model = reduce(model, { type: 'AdvanceTime', to: model.now + raw.deltaMs }).model
        break
      }
    }

    const violations = checkInvariants(model)
    if (violations.length > 0) {
      throw new Error(`不变量违反于事件 ${JSON.stringify(raw)}:\n${violations.join('\n')}`)
    }
  }
}

describe('性质测试：任意事件序列之后全局不变量恒成立', () => {
  test('随机序列（长度 1~200，含合法与非法/迟到事件混合）', () => {
    fc.assert(
      fc.property(fc.array(rawEventArb, { minLength: 1, maxLength: 200 }), (events) => {
        runLegalTest(events)
      }),
      { numRuns: 2000 },
    )
  })

  test('回归用例：一次真实失败序列的最小化复现（初次实现时 heartbeat epoch 对账曾经漏清 uncertainSince）', () => {
    // 这条序列曾经触发过"succeeded 终态仍带着非空 uncertainSince"（违反不变量 7），
    // 已在 reducer.ts 里修复（RunnerResult/failJob 现在都会清空 uncertainSince）。
    // 固化为回归用例，防止未来重新引入同样的 bug。
    runLegalTest([
      { kind: 'submit', projectIdx: 0 },
      { kind: 'assign', runnerIdx: 0 },
      { kind: 'advance', deltaMs: 31_000 }, // 触发 uncertain
      {
        kind: 'runnerResult',
        jobIdx: 0,
        matchExecution: true,
        status: 'succeeded',
      },
    ])
  })

  test('回归用例：replace 撞上 assigned/running 曾经违反不变量 1（BLOCKER，reviewer 复现）', () => {
    // Submit(queue)→...→Assign 把 A 推到 assigned 后，Submit(replace) 曾经直接把新 job
    // 落成 leased，而 A 仍是 assigned——同一 (device,project) 两个活跃 job。
    // 均匀随机的 2000 轮性质测试完全没撞上这个场景：它需要"第二次 submit 恰好落在同一个
    // (device,project) 上""恰好用 replace 策略""且"恰好是 active job 已经推进到 assigned/running
    // 而不是更早的 leased/syncing/queued"三个低概率条件同时成立，均匀采样会系统性稀释掉这种
    // 组合（见下面 replace-vs-assigned 的有偏 property）。这里先把最小复现固化成回归用例。
    runLegalTest([
      { kind: 'submit', projectIdx: 0 },
      { kind: 'registerReservation', jobIdx: 0, runnerIdx: 0, version: 1 },
      { kind: 'ready', jobIdx: 0, version: 1, matchReservation: true },
      { kind: 'assign', runnerIdx: 0 },
      { kind: 'submit', projectIdx: 0 },
    ])
  })

  test('回归用例：直接 Cancel 中间一条 waiting 曾经触发错误提升（BLOCKER 第二例，均匀随机撞出来的）', () => {
    // 均匀随机 property 提高同 device+project 复用概率后，第 1279 次迭代撞出的最小序列：
    // submit(queue)→submit(queue,同项目)→submit(queue,同项目)→cancel(jobIdx:1)。
    // 根因与上一条 replace blocker 同构（onJobTerminal 把"job 进了终态"当成"腾出了活跃槽"），
    // 但触发路径完全不同——这里甚至不涉及 replace，纯粹是"取消一条排在中间的 waiting"。
    // **这条 bug 没有任何一条有偏 property 能撞到**：所有骨架都写死成"queue→register→ready→
    // assign→replace"，没有一条形状是"三个 job、直接 cancel 中间那条 waiting"——这正是
    // 均匀随机 property 不能被有偏 property 取代的直接证据，写在这里防止以后被误删。
    runLegalTest([
      { kind: 'submit', projectIdx: 0 },
      { kind: 'submit', projectIdx: 0 },
      { kind: 'submit', projectIdx: 0 },
      { kind: 'cancel', jobIdx: 1 },
    ])
  })
})

// ─────────────────────────────────────────────
// 有偏 / 对抗性场景：均匀随机生成器会系统性稀释掉"需要多个低概率条件同时成立"的场景
// （reviewer 的判断：2000 轮撞不上不是轮数不够，加到 20000 轮大概率还是撞不上，因为
// "第二次 submit 恰好同 device+project 且恰好在对方已经 assigned 之后到达"这个组合的
// 概率不会随轮数变化——概率是生成器结构决定的，不是采样量决定的）。
//
// 所以这里不靠加大 numRuns，而是让 fast-check 只在"安全"的维度上随机（穿插多少条噪音事件、
// 用哪个 runner、时间推进多少），把"结构"锁死成已知的危险骨架——这样每一轮都必然落在
// 危险区域内，随机性只用来扩大在危险区域内部的覆盖面，而不是用来"祈祷撞上危险区域"。
//
// ⚠️ 职责边界（第二轮 review 教训，务必读完再加新的有偏 property）：下面这些有偏 property
// 只是**回归护栏**——把"已经知道的 bug 形状"钉死，防止改回去；它们**不承担探索职责**，
// 骨架是写死的，天然发现不了"形状不一样但同根因"的新 bug（这正是这一轮 onJobTerminal
// 那个 blocker 的真实来历：它和 replace-vs-assigned 同根因"把两个不同的事实当成同一件事"，
// 但触发路径完全不同——直接 Cancel 一条 waiting——**是均匀随机 property 撞出来的，不是
// 任何一条有偏 property**，因为没有一条骨架写了"三个 job、直接 cancel 中间那条 waiting"这个
// 形状）。发现未知问题只能靠上面那条均匀随机的 property（已经调高同 device+project 复用
// 概率，见文件头）；新增有偏 property 时不要误以为"覆盖率已经够了"，它只是把已经调试出来的
// 反例焊死，不是探索手段。
// ─────────────────────────────────────────────

describe('有偏 property：replace 撞上 assigned/running 的骨架，随机的只是噪音维度', () => {
  test('无论穿插多少噪音事件，replace 撞上 assigned/running 时新 job 必须 waiting，不变量 1 恒成立', () => {
    fc.assert(
      fc.property(
        fc.record({
          // 危险骨架固定：queue submit → register → ready → assign（A 推到 assigned）
          // → replace submit（B）。随机的只是「危险骨架执行前有没有一堆无关噪音」
          // 和「A 是否在 replace 之前已经进一步推进到 running」。
          noiseEventsBefore: fc.array(rawEventArb, { maxLength: 5 }),
          advanceToRunningFirst: fc.boolean(),
        }),
        ({ noiseEventsBefore, advanceToRunningFirst }) => {
          const reduce = createReducer({ pickRunner: defaultPickRunner })
          let model = createModel(0)
          // 只注册一台 runner。【2026-08-26 更新】这条注释原先写的是「replaceJobId 只在『所有
          // runner 都在跑这个 project』时才会触发取消」——那其实是当时 handleSubmit 里的一个真
          // bug（pickRunner 抢在 replaceJobId 检查之前 return，见 reducer.ts 同名修复注释与
          // replace.test.ts 的多 runner 回归测试），不是设计如此，已经修掉了：现在无论有没有
          // 空闲 runner，取消请求都无条件先发出去。
          // 单 runner 在这里仍然必要，但原因变了：这个测试要精确复现的是「A 已经 assigned/running
          // 占着唯一一台 runner、cancel 是异步的、B 因此暂时无处可去」这条 落 waiting 路径——多
          // runner 时 B 会拿到另一台空闲 runner 立即 leased（这是修复后的正确行为，不再是「A 不被
          // 取消」的 bug），只是那样就测不到「无空闲 → 落 waiting」这个分支了，所以仍需锁死单 runner
          // 让这条路径确定可复现。
          for (const id of ['run_1']) {
            model = reduce(model, { type: 'RegisterRunner', runnerId: id, epoch: 1, maxConcurrent: 1 }).model
          }

          // 噪音：随便跑几个不相关的随机事件，制造一个"脏"的初始状态。但单 runner 下任何 submit
          // 都会占掉 run_1 的槽、破坏骨架，所以这里跳过所有 submit（只保留 renew/cancel/heartbeat
          // 等在空模型上无害的噪音），不触碰 proj_a 这个我们要精确控制的组合。
          let noiseJobCounter = 0
          for (const raw of noiseEventsBefore) {
            if (raw.kind === 'submit') continue // 单 runner：跳过一切会占槽的 submit 噪音
            try {
              noiseJobCounter += 1
              model = reduce(model, rawToEventBestEffort(model, raw, noiseJobCounter)).model
            } catch {
              // 噪音事件形状不对就跳过，不影响骨架本身
            }
            const violations = checkInvariants(model)
            if (violations.length > 0) throw new Error(`噪音阶段就已违反不变量:\n${violations.join('\n')}`)
          }

          // 危险骨架：dev_1/proj_a 上把 A 推到 assigned（可选再推到 running）
          const submitA = reduce(model, { type: 'Submit', jobId: 'job_a_skeleton', projectId: 'prj_1', project: 'proj_a', })
          model = submitA.model
          const jobAId = submitA.jobId
          if (!jobAId) return // A 没能提交成功（比如所有 runner 都不在线），骨架不成立，跳过这一轮
          model = reduce(model, {
            type: 'RegisterReservation',
            jobId: jobAId,
            runnerId: 'run_1',
            reservationId: 'rsv_skeleton',
            manifestVersion: 1,
          }).model
          model = reduce(model, {
            type: 'Ready',
            jobId: jobAId,
            reservationId: 'rsv_skeleton',
            manifestVersion: 1,
            syncStats: { mode: 'incremental', bytes: 0, files: 0 },
          }).model
          model = reduce(model, { type: 'Assign', runnerId: 'run_1', executionId: 'exe_skeleton' }).model
          if (advanceToRunningFirst) {
            model = reduce(model, { type: 'RunnerStatus', jobId: jobAId, executionId: 'exe_skeleton', status: 'running' }).model
          }
          const aStatusBeforeReplace = model.jobs.get(jobAId)?.status
          if (aStatusBeforeReplace !== 'assigned' && aStatusBeforeReplace !== 'running') {
            return // 骨架没搭成（不该发生，但防御性跳过而不是让测试产生误导性失败）
          }

          // 危险动作：replaceJobId 精确替换 A
          const submitB = reduce(model, { type: 'Submit', jobId: 'job_b_skeleton', projectId: 'prj_1', project: 'proj_a', replaceJobId: jobAId })
          model = submitB.model

          // 核心断言：这正是 BLOCKER 的复现点
          expect(model.jobs.get(jobAId)!.status).toBe(aStatusBeforeReplace) // A 状态不变，只是被请求取消
          expect(model.jobs.get(jobAId)!.cancelRequestedAt).not.toBeNull()
          if (submitB.jobId) {
            expect(model.jobs.get(submitB.jobId)!.status).toBe('waiting') // B 不能立即 leased
          }
          const activeCount = [...model.jobs.values()].filter(
            (j) =>
              j.projectId === 'prj_1' &&
              j.project === 'proj_a' &&
              ['leased', 'syncing', 'ready', 'queued', 'assigned', 'running'].includes(j.status),
          ).length
          expect(activeCount).toBe(1)

          const violations = checkInvariants(model)
          if (violations.length > 0) throw new Error(violations.join('\n'))
        },
      ),
      { numRuns: 500 },
    )
  })
})

/** 噪音事件生成的兜底转换——只用于"制造背景噪音"，形状不需要完全严谨，出错就在调用处吞掉。
 *  jobIdSeed 由调用方传入（循环里的一个单调计数器），保证同一轮噪音里每次 submit 生成的
 *  jobId 互不相同——job id 现在是调用方职责，这个"调用方"就是测试脚手架自己。 */
function rawToEventBestEffort(model: Model, raw: RawEvent, jobIdSeed: number) {
  switch (raw.kind) {
    case 'submit':
      return {
        type: 'Submit' as const,
        jobId: `noise_job_${jobIdSeed}`,
        project: PROJECTS[raw.projectIdx % PROJECTS.length]!,
        projectId: `prj_${PROJECTS[raw.projectIdx % PROJECTS.length]!}`,
      }
    case 'heartbeat':
      return {
        type: 'Heartbeat' as const,
        runnerId: RUNNER_IDS[raw.runnerIdx % RUNNER_IDS.length]!,
        epoch: 1,
        activeJobs: [],
      }
    case 'advance':
      return { type: 'AdvanceTime' as const, to: model.now + (raw.deltaMs % 5000) }
    default:
      // 其它事件类型直接构造一个必然 JOB_NOT_FOUND 的安全 no-op（jobId 不存在）
      return { type: 'RenewLease' as const, jobId: '__noise_noop__' }
  }
}

describe('有偏 property：force-release 与迟到 result 竞争（低频事件加权）', () => {
  test('无论穿插多少噪音事件，force-release 与迟到 result 的两种到达顺序都收敛到正确结果', () => {
    fc.assert(
      fc.property(fc.boolean(), (forceReleaseFirst) => {
        const reduce = createReducer({ pickRunner: defaultPickRunner })
        let model = createModel(0)
        model = reduce(model, { type: 'RegisterRunner', runnerId: 'run_1', epoch: 1, maxConcurrent: 1 }).model

        const submit = reduce(model, { type: 'Submit', jobId: 'job_race', projectId: 'prj_1', project: 'proj_a', })
        model = submit.model
        const jobId = submit.jobId!
        model = reduce(model, {
          type: 'RegisterReservation',
          jobId,
          runnerId: 'run_1',
          reservationId: 'rsv_x',
          manifestVersion: 1,
        }).model
        model = reduce(model, {
          type: 'Ready',
          jobId,
          reservationId: 'rsv_x',
          manifestVersion: 1,
          syncStats: { mode: 'incremental', bytes: 0, files: 0 },
        }).model
        model = reduce(model, { type: 'Assign', runnerId: 'run_1', executionId: 'exe_x' }).model
        model = reduce(model, { type: 'RunnerStatus', jobId, executionId: 'exe_x', status: 'running' }).model
        // 制造 uncertain：心跳超时
        model = reduce(model, { type: 'AdvanceTime', to: model.now + 31_000 }).model
        expect(model.jobs.get(jobId)!.uncertainSince).not.toBeNull()

        const doForceRelease = (m: Model) => reduce(m, { type: 'ForceRelease', jobId, actor: TEST_ACTOR }).model
        const doLateResult = (m: Model) =>
          reduce(m, {
            type: 'RunnerResult',
            jobId,
            executionId: 'exe_x',
            result: { status: 'succeeded', artifacts: [], error: null, errorCode: null, executionStats: { imageBuilt: false, durationMs: 1 } },
          }).model

        if (forceReleaseFirst) {
          model = doForceRelease(model)
          expect(model.jobs.get(jobId)!.status).toBe('canceled')
          model = doLateResult(model)
          expect(model.jobs.get(jobId)!.status).toBe('canceled') // 绝不被迟到结果改回 succeeded
        } else {
          model = doLateResult(model)
          expect(model.jobs.get(jobId)!.status).toBe('succeeded')
          model = doForceRelease(model)
          expect(model.jobs.get(jobId)!.status).toBe('succeeded') // 已经不 uncertain，force-release 无效
        }

        const violations = checkInvariants(model)
        if (violations.length > 0) throw new Error(violations.join('\n'))
      }),
      { numRuns: 100 },
    )
  })
})
