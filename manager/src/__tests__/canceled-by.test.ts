// manager/src/__tests__/canceled-by.test.ts
//
// 取消发起方（迁移 0017）。**这个功能的价值全在"被取消的人能查出是谁"**，所以这里测的是
// 三件事，缺任何一件功能都不成立：
//
//   ① 四个入口都真的写了（少一个，那条路径产生的 canceled 就是 NULL，跟历史行同形）
//   ② 写完之后**不会被后续状态迁移抹掉**（最隐蔽的一条，见下）
//   ③ 值有区分度（不是一个恒定值冒充审计）
//
// 🔴 ② 是这次实现里最容易静默出错的地方，专门解释一下：
// `canceled_by*` 两列在 `jobToStateColumns()` 里 ⇒ **每一次状态迁移都会用 model 里的值重写
// 它们**。而 model 是 `rowToJob()` 从 DB 读回来的——如果 `rowToJob` 漏了这两列，model 里就是
// `undefined/null`，于是下一次任意状态迁移（心跳、lease 续期、完成上报……）会把**已经记好的
// 发起方静默抹成 NULL**。
// ⇒ 现象：取消当时查得到，过一会儿就没了；而"过一会儿"取决于有没有别的事件经过这个 job，
// **在测试里几乎必然复现不出来，除非专门走一次迁移**。所以下面 ② 那条是刻意构造的。

import { mkdtempSync, rmSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { eq } from 'drizzle-orm'
import type Database from 'better-sqlite3'
import { afterEach, beforeEach, describe, expect, test } from 'vitest'
import { closeDb, openDb, type Db } from '../db/client.ts'
import { jobs as jobsTable, projects, runners } from '../db/schema.ts'
import { loadModelSlice, persistTransition } from '../db/model-bridge.ts'
import { createReducer } from '../core/model/reducer.ts'
import { defaultPickRunner } from '../core/model/picker.ts'
import { now } from '../lib/time.ts'
import type { JobConfig } from '../../schema/entities.ts'

const JOB_CONFIG: JobConfig = {
  mounts: [],
  dockerArgs: {},
  env: {},
  sync: { exclude: [] },
  image: { source: 'registry', image: 'img:latest' },
  relay: { enabled: false, role: 'client' },
  tags: [],
}

/** 真实 picker——跟 core/model/__tests__/helpers.ts 的 makeReduce 同一套，不发明第二种。 */
const reduce = createReducer({ pickRunner: defaultPickRunner })

let sqlite: Database.Database
let db: Db
let tmpDir: string

beforeEach(() => {
  const opened = openDb(':memory:')
  sqlite = opened.sqlite
  db = opened.db
  tmpDir = mkdtempSync(join(tmpdir(), 'canceledby-'))
  db.insert(projects).values({ id: 'prj_1', name: 'p1', state: 'active', createdAt: now() }).run()
  db.insert(runners)
    .values({
      id: 'run_1',
      name: 'r1',
      hostname: 'h1',
      httpUrl: 'http://127.0.0.1:1',
      workspaceRoot: '/srv/forge',
      state: 'active',
      createdAt: now(),
    })
    .run()
})

afterEach(() => {
  closeDb(sqlite)
  rmSync(tmpDir, { recursive: true, force: true })
})

function insertJob(id: string, status: 'running' | 'waiting' | 'leased' | 'syncing' | 'queued', extra: Record<string, unknown> = {}) {
  db.insert(jobsTable)
    .values({
      id,
      projectId: 'prj_1',
      project: 'p1',
      status,
      runnerId: status === 'waiting' ? null : 'run_1',
      command: ['true'],
      artifacts: [],
      imageTag: 'img:latest',
      config: JOB_CONFIG,
      jobSecret: 'js_1',
      syncRulesHash: 'srh_1',
      createdAt: now(),
      ...extra,
    } as never)
    .run()
}

function row(id: string) {
  return db.select().from(jobsTable).where(eq(jobsTable.id, id)).get()
}

describe('取消发起方（迁移 0017）', () => {
  // ── ① 写入：reducer 把 actor 落到 model，persistTransition 落到 DB
  test('Cancel 事件把 actor 的 kind/id 都落库', () => {
    insertJob('job_c1', 'running')
    const t = now()
    const before = loadModelSlice(db, { kind: 'byJobId', jobId: 'job_c1' }, t, undefined)
    const result = reduce(before, { type: 'Cancel', jobId: 'job_c1', actor: { kind: 'admin-session', id: 'alice' } })
    persistTransition(db, before, result)

    const r = row('job_c1')
    // 原始事实并排断言：时间戳和发起方必须**同时**出现——只有其中一个的组合无法区分
    // "还没记"和"记不到"。
    expect({ kind: r?.canceledByKind, by: r?.canceledBy, hasTimestamp: r?.cancelRequestedAt !== null }).toEqual({
      kind: 'admin-session',
      by: 'alice',
      hasTimestamp: true,
    })
  })

  test('ForceRelease 事件同样落发起方——它也产出 canceled，少记就跟历史行同形', () => {
    insertJob('job_f1', 'running', { uncertainSince: now() })
    const t = now()
    const before = loadModelSlice(db, { kind: 'byJobId', jobId: 'job_f1' }, t, undefined)
    const result = reduce(before, { type: 'ForceRelease', jobId: 'job_f1', actor: { kind: 'admin-session', id: 'bob' } })
    persistTransition(db, before, result)

    const r = row('job_f1')
    expect(r?.status).toBe('canceled')
    expect({ kind: r?.canceledByKind, by: r?.canceledBy }).toEqual({ kind: 'admin-session', by: 'bob' })
  })

  // ── ② 🔴 最隐蔽的一条：写完之后不许被后续状态迁移抹掉
  test('记下发起方之后，再走一次状态迁移不会把它抹成 null（rowToJob 必须回读这两列）', () => {
    insertJob('job_r1', 'running', { executionId: 'exec_1' })
    // 先取消，落下发起方。
    const t1 = now()
    const before1 = loadModelSlice(db, { kind: 'byJobId', jobId: 'job_r1' }, t1, undefined)
    persistTransition(db, before1, reduce(before1, { type: 'Cancel', jobId: 'job_r1', actor: { kind: 'project-token', id: 'tok_abc' } }))
    expect(row('job_r1')?.canceledBy).toBe('tok_abc') // 前置：这一步确实写进去了

    // 再走一次**与取消无关**的状态迁移：runner 上报最终结果。它会经 jobToStateColumns
    // 重写整组状态列——如果 rowToJob 没回读这两列，这一步就把它们静默抹成 null。
    const t2 = now() + 1
    const before2 = loadModelSlice(db, { kind: 'byJobId', jobId: 'job_r1' }, t2, undefined)
    const running = before2.jobs.get('job_r1')!
    const after = reduce(before2, {
      type: 'RunnerResult',
      jobId: 'job_r1',
      executionId: running.executionId!,
      result: {
        status: 'succeeded',
        artifacts: [],
        error: null,
        errorCode: null,
        executionStats: { imageBuilt: false, durationMs: 1 },
      },
    })
    persistTransition(db, before2, after)

    const r = row('job_r1')
    expect({ kind: r?.canceledByKind, by: r?.canceledBy }).toEqual({ kind: 'project-token', by: 'tok_abc' })
  })

  // ── 🔴 复核抓到的真 bug 的回归（2026-09-04）：**非活跃状态**的取消
  //
  // 【为什么这条测试原本不存在，而且看不出来它不存在】上面的 `insertJob` helper 的类型签名
  // 写着 `'running' | 'waiting'`，**但当时 6 处调用无一例外传的是 `'running'`**
  // ⇒ waiting 那条分支从建成那天起一次都没被测过，而**"另一种没测"和"另一种测过了"
  // 在测试文件里长得一模一样**（§㊸）。
  //
  // 【漏掉它的后果比看起来严重】`waiting/leased/syncing` 恰恰是现实里最常被取消的状态
  // （还没轮到执行就撤销）⇒ 这个功能在**最常见的路径上是空的**。
  // 而"查了显示空"比"根本没有这个功能"更误导人——前者会让人以为**没人取消过**。
  test.each(['waiting', 'leased', 'syncing', 'queued'] as const)(
    '取消 %s 状态的 job（无 runner 在执行、直接置终态）同样落发起方',
    (status) => {
      const id = `job_nonactive_${status}`
      insertJob(id, status, status === 'waiting' ? {} : { runnerId: 'run_1' })
      const before = loadModelSlice(db, { kind: 'byJobId', jobId: id }, now(), undefined)
      persistTransition(db, before, reduce(before, { type: 'Cancel', jobId: id, actor: { kind: 'admin-session', id: 'dave' } }))

      const r = row(id)
      // 断言的是**原始 DB 行**——不是 model、不是响应。这一层有值，才谈得上后面能不能穿透。
      expect({ status: r?.status, kind: r?.canceledByKind, by: r?.canceledBy }).toEqual({
        status: 'canceled',
        kind: 'admin-session',
        by: 'dave',
      })
    },
  )

  // ── ③ 区分度：不是一个恒定值冒充审计
  test('不同入口/不同身份产生不同的值（否则这一列只是看起来记了东西）', () => {
    insertJob('job_d1', 'running')
    insertJob('job_d2', 'running')
    for (const [id, actor] of [
      ['job_d1', { kind: 'project-token', id: 'tok_one' }],
      ['job_d2', { kind: 'admin-session', id: 'carol' }],
    ] as const) {
      const before = loadModelSlice(db, { kind: 'byJobId', jobId: id }, now(), undefined)
      persistTransition(db, before, reduce(before, { type: 'Cancel', jobId: id, actor }))
    }
    expect([row('job_d1')?.canceledByKind, row('job_d2')?.canceledByKind]).toEqual(['project-token', 'admin-session'])
    expect([row('job_d1')?.canceledBy, row('job_d2')?.canceledBy]).toEqual(['tok_one', 'carol'])
  })

  // ── 回读契约（②那条的下层对应物：②红了用它区分是"没回读"还是"没写入"）
  //
  // 走 `loadModelSlice` 而不是直接调 `rowToJob`——后者没有 export，而**为了测试去 export 一个
  // 私有函数**会把测试的形状固定在实现细节上。`loadModelSlice` 内部就走 rowToJob，测的是
  // 同一条回读路径。
  test('DB → model 的回读带上这两列——②红了用它区分是"没回读"还是"没写入"', () => {
    insertJob('job_b1', 'running', { canceledByKind: 'replace', canceledBy: 'job_newer' })
    const model = loadModelSlice(db, { kind: 'byJobId', jobId: 'job_b1' }, now(), undefined)
    const job = model.jobs.get('job_b1')!
    expect({ kind: job.canceledByKind, by: job.canceledBy }).toEqual({ kind: 'replace', by: 'job_newer' })
  })
})
