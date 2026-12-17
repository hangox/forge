// manager/src/__tests__/slot-view-completeness.test.ts
//
// 【这份测试是什么】用真实 `:memory:` SQLite + 原版 reducer / picker / persistTransition，
// 固定住「同 (runnerId, project) 最多一个活跃 job」这条不变量在**终态提升路径**上的行为，
// 以及它是否依赖「调度时加载的 job slice 是否完整」。
//
// 【为什么单独测这条】byJobId / byRunnerId 两个 Selector 各自只加载"与本次事件直接相关"的
// job（见 `model-bridge.ts:127-131` 的 Selector 契约清单与各 loader 的注释）；而 picker 的
// `busyWithProject` 是**从当前 model.jobs 里读**的。另一个 runner 上同 project 的活跃 job
// 如果不在这个 slice 里，picker 就看不见它。本文件把这个差异钉成回归资产。
//
// 🔴 【口径：三层，必须分开写，不得合并】（2026-09-09 team-lead 明确要求）
//   ① **本地可复现**：本用例在本 worktree、用真实 `:memory:` DB 与原版 reducer/picker，
//      复现出**全量读回时的不变量违例**。这是**本地事实**。
//   ② **生产是否发生过：未证**。本用例不查生产库、不读生产 job 记录、不做任何生产查询。
//   ③ **与任何慢构建的因果：未证**。即使生产发生过，生命周期重叠也不等于实际并发编译，
//      更不能归因于任何一次构建变慢。
//   ⇒ 因此本文件、test 名与断言消息里**都不出现"生产缺陷"这类字样**；它描述的是本地可复现。
//
// 【为什么用真实事件序列而不是直接插 job 行】直接插行只能证明"某个状态会导致违例"，
// 证明不了"这个状态能从正常领域事件到达"。初态由 11 步正常事件（Submit →
// RegisterReservation → Ready → Assign → RunnerStatus）生成，每步都走 reduce() + persistTransition()。
//
// 【正对照不可省】每条复现用例都配一条**同序列、只换 Selector** 的对照用例。若把复现用例的
// Selector 换成 `byProject`（完整视图）后违例**没有消失**，那说明违例来自测试构造本身、
// 而不是 slice 不完整 —— 没有对照，这条复现不成立。

import { mkdtempSync, rmSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import type Database from 'better-sqlite3'
import { afterEach, beforeEach, describe, expect, test } from 'vitest'
import { closeDb, openDb, type Db } from '../db/client.ts'
import { projects, runners } from '../db/schema.ts'
import { loadModelSlice, persistTransition, type NewJobContent, type Selector } from '../db/model-bridge.ts'
import { createReducer } from '../core/model/reducer.ts'
import { defaultPickRunner } from '../core/model/picker.ts'
import { checkInvariants } from '../core/model/invariants.ts'
import type { Event, JobResult, Model } from '../core/model/types.ts'
import type { JobConfig } from '../../schema/entities.ts'

/** 固定时钟——不用 `now()`：本文件要的是"同一时刻下 slice 完整与否的差异"，不是时间流逝。 */
const NOW = 1_800_000_000_000

const JOB_CONFIG: JobConfig = {
  mounts: [],
  dockerArgs: {},
  env: {},
  sync: { exclude: [] },
  image: { source: 'registry', image: 'img:latest' },
  relay: { enabled: false, role: 'client' },
  tags: [],
}

/** 真实 picker——与 `core/model/__tests__/helpers.ts` 的 makeReduce 同一套，不发明第二种。 */
const reduce = createReducer({ pickRunner: defaultPickRunner })

const SUCCEEDED: JobResult = {
  status: 'succeeded',
  artifacts: [],
  error: null,
  errorCode: null,
  executionStats: { imageBuilt: false, durationMs: 1000 },
}

let sqlite: Database.Database
let db: Db
let tmpDir: string

beforeEach(() => {
  const opened = openDb(':memory:')
  sqlite = opened.sqlite
  db = opened.db
  tmpDir = mkdtempSync(join(tmpdir(), 'slotview-'))
  db.insert(projects).values({ id: 'prj_1', name: 'p1', state: 'active', createdAt: NOW }).run()

  // 两台合法 runner：A 归 old、B 归 new，均 maxConcurrent=1、epoch=1、心跳新鲜（online 由
  // lastHeartbeatAt 推导，见 model-bridge.ts rowToRunner）、协议 revision 区间兼容
  // （_protocol.json 当前 revision=1 / minPeerRevision=1）。
  for (const [id, tags] of [
    ['run_a', ['old']],
    ['run_b', ['new']],
  ] as const) {
    db.insert(runners)
      .values({
        id,
        name: id,
        hostname: `${id}.local`,
        httpUrl: `http://127.0.0.1:1/${id}`,
        workspaceRoot: '/srv/forge',
        tags: [...tags],
        state: 'active',
        epoch: 1,
        maxConcurrent: 1,
        lastHeartbeatAt: NOW,
        controlProtocolRevision: 1,
        controlProtocolMinPeerRevision: 1,
        createdAt: NOW,
      })
      .run()
  }
})

afterEach(() => {
  closeDb(sqlite)
  rmSync(tmpDir, { recursive: true, force: true })
})

// ── 事件驱动：每个事件都"加载 slice → reduce → 落库"，与生产路由同形 ──

function apply(selector: Selector, event: Event, newJobContent?: Map<string, NewJobContent>) {
  const before = loadModelSlice(db, selector, NOW, undefined)
  const result = reduce(before, event)
  persistTransition(db, before, result, newJobContent ? { newJobContent } : {})
  return result
}

/** Submit 走 byProject（与 `routes/builds.ts:206` 一致）。
 *
 * ⚠️ job 的调度 tags **从 config.tags 现算**（`model-bridge.ts::rowToJob` 的
 * `tags: jobTagsFromConfig(row.config)`，见 docs/design/26 准则 3），不单独落库。
 * ⇒ 只给事件加 tags 是不够的：重新 load slice 后它会变回 config 里的值。两处必须一致。 */
function submit(jobId: string, tags: string[]) {
  return apply({ kind: 'byProject', projectId: 'prj_1', project: 'p' }, {
    type: 'Submit',
    jobId,
    projectId: 'prj_1',
    project: 'p',
    tags,
  }, new Map([[jobId, {
    command: ['true'],
    artifacts: [],
    imageTag: 'img:latest',
    config: { ...JOB_CONFIG, tags },
    syncRulesHash: 'srh_1',
    jobSecret: `js_${jobId}`,
    jobSecretExpiresAt: null,
    workspaceTag: 'wt_1',
  } satisfies NewJobContent]]))
}

/** 以下四步都走 byJobId（与 `routes/reservations.ts:47` / `routes/builds.ts:295+` 一致）。 */
function reserve(jobId: string, runnerId: string, reservationId: string) {
  return apply({ kind: 'byJobId', jobId }, { type: 'RegisterReservation', jobId, runnerId, reservationId, manifestVersion: 1 })
}
function ready(jobId: string, reservationId: string) {
  return apply({ kind: 'byJobId', jobId }, {
    type: 'Ready', jobId, reservationId, manifestVersion: 1,
    syncStats: { mode: 'full', bytes: 1024, files: 3 },
  })
}
/** Assign 走 byRunnerId（与 `routes/runners.ts` 的领活路径一致）。 */
function assign(runnerId: string, executionId: string) {
  return apply({ kind: 'byRunnerId', runnerId }, { type: 'Assign', runnerId, executionId })
}
function running(jobId: string, executionId: string) {
  return apply({ kind: 'byJobId', jobId }, { type: 'RunnerStatus', jobId, executionId, status: 'running' })
}

/**
 * 初态（11 步，全部走正常领域事件，不直接插 job 行）：
 *   job_1(old) 在 run_a running；job_2(new) 在 run_b running；job_3(new) waiting。
 *   三条同 (projectId=prj_1, project=p)、持久 workspaceTag 相同。
 */
function buildInitialState() {
  submit('job_1', ['old'])
  reserve('job_1', 'run_a', 'res_1')
  ready('job_1', 'res_1')
  assign('run_a', 'exec_1')
  running('job_1', 'exec_1')

  submit('job_2', ['new'])
  reserve('job_2', 'run_b', 'res_2')
  ready('job_2', 'res_2')
  assign('run_b', 'exec_2')
  running('job_2', 'exec_2')

  submit('job_3', ['new'])
}

// ── 原始事实读取（打印事实 + 结论，不只打结论）──

function fullReadBack(): { model: Model; violations: string[] } {
  const model = loadModelSlice(db, { kind: 'all' }, NOW, undefined)
  return { model, violations: checkInvariants(model) }
}

/** 紧凑的 job 一览，用于失败时并排看清"谁在哪儿"。 */
function jobSummary(model: Model): string {
  return [...model.jobs.values()]
    .map((j) => `${j.id}=${j.status}@${j.runnerId ?? '-'}`)
    .sort()
    .join(' | ')
}

describe('slot 视图完整性：终态提升路径是否看见另一个 runner 的占槽 job', () => {
  test('初态：run_a/job_1 running、run_b/job_2 running、job_3 waiting；全量不变量为空', () => {
    buildInitialState()
    const { model, violations } = fullReadBack()
    expect(jobSummary(model)).toBe('job_1=running@run_a | job_2=running@run_b | job_3=waiting@-')
    expect(violations, `原始事实：${jobSummary(model)}`).toEqual([])
  })

  // ── 触发①：A 上报 RunnerResult succeeded ──

  test('正对照（完整视图 byProject）：job_1 成功后 job_3 仍 waiting，全量不变量为空', () => {
    buildInitialState()
    apply({ kind: 'byProject', projectId: 'prj_1', project: 'p' }, {
      type: 'RunnerResult', jobId: 'job_1', executionId: 'exec_1', result: SUCCEEDED,
    })
    const { model, violations } = fullReadBack()
    expect(jobSummary(model)).toBe('job_1=succeeded@run_a | job_2=running@run_b | job_3=waiting@-')
    expect(violations, `原始事实：${jobSummary(model)}`).toEqual([])
  })

  test('byJobId slice：job_1 成功后 job_3 保持 waiting，全量读回不变量为空', () => {
    buildInitialState()
    apply({ kind: 'byJobId', jobId: 'job_1' }, {
      type: 'RunnerResult', jobId: 'job_1', executionId: 'exec_1', result: SUCCEEDED,
    })
    const { model, violations } = fullReadBack()
    // 修复后 job_3 不再被 picker 的 slot view 误派到仍被 job_2 占用的 run_b。
    expect(jobSummary(model)).toBe('job_1=succeeded@run_a | job_2=running@run_b | job_3=waiting@-')
    expect(violations, `原始事实：${jobSummary(model)}`).toEqual([])
  })

  // ── 触发②：A 心跳 epoch 升级（runner 重启） ──

  test('正对照（完整视图 byProject）：job_1 因 epoch 升级失败后 job_3 仍 waiting，全量不变量为空', () => {
    buildInitialState()
    apply({ kind: 'byProject', projectId: 'prj_1', project: 'p' }, {
      type: 'Heartbeat', runnerId: 'run_a', epoch: 2, activeJobs: [],
    })
    const { model, violations } = fullReadBack()
    expect(jobSummary(model)).toBe('job_1=failed@run_a | job_2=running@run_b | job_3=waiting@-')
    expect(violations, `原始事实：${jobSummary(model)}`).toEqual([])
  })

  test('byRunnerId slice：job_1 因 epoch 升级失败后 job_3 保持 waiting，全量读回不变量为空', () => {
    buildInitialState()
    apply({ kind: 'byRunnerId', runnerId: 'run_a' }, {
      type: 'Heartbeat', runnerId: 'run_a', epoch: 2, activeJobs: [],
    })
    const { model, violations } = fullReadBack()
    expect(jobSummary(model)).toBe('job_1=failed@run_a | job_2=running@run_b | job_3=waiting@-')
    expect(violations, `原始事实：${jobSummary(model)}`).toEqual([])
  })

  // ── 反向哨兵：修复后两种 selector 都保持全局不变量 ──

  test('同一初态下，byJobId 与 byProject 都保持 job_3 waiting——slot view 不污染 reducer', () => {
    const runOnce = (selector: Selector) => {
      // 每个分支各起一份干净的 DB，避免前一次的状态污染后一次。
      closeDb(sqlite)
      const opened = openDb(':memory:')
      sqlite = opened.sqlite
      db = opened.db
      db.insert(projects).values({ id: 'prj_1', name: 'p1', state: 'active', createdAt: NOW }).run()
      for (const [id, tags] of [['run_a', ['old']], ['run_b', ['new']]] as const) {
        db.insert(runners).values({
          id, name: id, hostname: `${id}.local`, httpUrl: `http://127.0.0.1:1/${id}`,
          workspaceRoot: '/srv/forge', tags: [...tags], state: 'active', epoch: 1,
          maxConcurrent: 1, lastHeartbeatAt: NOW,
          controlProtocolRevision: 1, controlProtocolMinPeerRevision: 1,
          createdAt: NOW,
        }).run()
      }
      buildInitialState()
      apply(selector, { type: 'RunnerResult', jobId: 'job_1', executionId: 'exec_1', result: SUCCEEDED })
      return fullReadBack()
    }

    const narrow = runOnce({ kind: 'byJobId', jobId: 'job_1' })
    const full = runOnce({ kind: 'byProject', projectId: 'prj_1', project: 'p' })

    expect(jobSummary(narrow.model), `narrow=${jobSummary(narrow.model)}`).toBe('job_1=succeeded@run_a | job_2=running@run_b | job_3=waiting@-')
    expect(narrow.violations, `narrow=${jobSummary(narrow.model)}`).toEqual([])
    expect(jobSummary(full.model), `full=${jobSummary(full.model)}`).toBe('job_1=succeeded@run_a | job_2=running@run_b | job_3=waiting@-')
    expect(full.violations, `full=${jobSummary(full.model)}`).toEqual([])
  })
})
