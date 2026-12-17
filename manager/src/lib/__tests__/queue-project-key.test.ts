// manager/src/lib/__tests__/queue-project-key.test.ts
//
// A2（2026-09-04）：**位次 / ETA 样本 / workspace 回收判据的归属键必须是 `(projectId, project)`
// 复合键，不能只按 `jobs.project`（名字）**。
//
// 【为什么现在可测了，不是理论】迁移 0017 把 `projects_name` 唯一索引改成只约束
// `state='active'` 的行 ⇒ 「归档一个项目、再用同一个名字新建」会留下两行 `projects`
// 同名不同 id（`api-projects-endpoints.test.ts` 里那条归档路径本身有测试覆盖）。
// 只按名字过滤会把前一个租户的活跃 job / 历史耗时 / 忙判据算到后一个租户头上——
// 数字看着完全合理、不报错，正是本仓库说的"错了但什么都不响"。
//
// 【为什么直接打这三个函数、不走 HTTP】缺陷就在这一条 WHERE 的键上，HTTP 层再包一层只会让
// "哪一格杀掉了哪个笨实现"变模糊。**调用点接线由编译器机械保证**：queue.ts 三个函数都改成了
// 必传 `projectId`，漏传任一处 typecheck 直接挂（本轮实测：漏改一处会报 TS2554）。
//
// 🔴 每条用例都配了**正反两半**：只断言"不含别人的"会被一个"永远返回 0 / null / 空"的实现
// 通过（§㊸）。所以每格都还有一条"自己的必须算进来"。

import type Database from 'better-sqlite3'
import BetterSqlite3 from 'better-sqlite3'
import { afterEach, beforeEach, describe, expect, test } from 'vitest'
import { closeDb, openDb, type Db } from '../../db/client.ts'
import {
  jobs as jobsTable,
  projects as projectsTable,
  runners as runnersTable,
  workspaces as workspacesTable,
} from '../../db/schema.ts'
import { now } from '../time.ts'
import { WORKSPACE_MIN_AGE_MS } from '../../lib/constants.ts'
import { medianDurationForRunner, medianDurationForWaiting, workspaceQueuePosition } from '../queue.ts'
import { performJobHide } from '../job-hide.ts'
import { pickLruWorkspaces } from '../heartbeat.ts'

let sqlite: Database.Database
let db: Db

beforeEach(() => {
  const opened = openDb(':memory:')
  sqlite = opened.sqlite
  db = opened.db
})

afterEach(() => {
  closeDb(sqlite)
})

/** 两个租户共用一个项目名——就是"归档 → 同名重建"落库后的形状。 */
const SHARED_NAME = 'acme_android'
const OLD_ID = 'prj_old_archived'
const NEW_ID = 'prj_new_rebuilt'
const RUNNER_ID = 'run_a'

function insertProject(id: string, state: 'active' | 'archived'): void {
  db.insert(projectsTable).values({ id, name: SHARED_NAME, state, createdAt: now() }).run()
}

function insertJob(o: {
  id: string
  projectId: string
  status: 'running' | 'waiting' | 'succeeded'
  runnerId?: string
  createdAt?: number
  startedAt?: number | null
  finishedAt?: number | null
}): void {
  db.insert(jobsTable)
    .values({
      id: o.id,
      projectId: o.projectId,
      project: SHARED_NAME, // 🔴 名字两边完全相同——这正是只按名字过滤会出事的那个形状
      command: ['gradle', 'build'],
      artifacts: [],
      imageTag: 'img:tag',
      // 直插库走的是列类型（`$type<JobConfig>()`），不像 HTTP 那样由 zod 补默认值 ⇒
      // `relay` 这种"有默认值"的字段必须写全，否则 tsc 直接报 TS2769。
      config: {
        relay: { enabled: false, role: 'client' as const },
        mounts: [],
        dockerArgs: {},
        env: {},
        sync: { exclude: [] },
        image: { source: 'registry' as const, image: 'img:latest' },
        tags: [],
      },
      syncRulesHash: 'sha256:test',
      status: o.status,
      jobSecret: `js_${o.id}`,
      createdAt: o.createdAt ?? now(),
      runnerId: o.runnerId ?? null,
      startedAt: o.startedAt ?? null,
      finishedAt: o.finishedAt ?? null,
    })
    .run()
}

function insertRunner(): void {
  db.insert(runnersTable)
    .values({ id: RUNNER_ID, name: 'runner-a', hostname: 'h', httpUrl: 'http://127.0.0.1:7979', workspaceRoot: '/srv/forge', createdAt: now() })
    .run()
}

function insertWorkspace(projectId: string, tag: string, lastBuildAt: number): void {
  db.insert(workspacesTable)
    .values({ runnerId: RUNNER_ID, projectId, project: SHARED_NAME, workspaceTag: tag, bytes: 1024, lastBuildAt })
    .run()
}

describe('位次 / ETA 样本 / 回收判据按 (projectId, project)，不按名字（A2）', () => {
  beforeEach(() => {
    insertProject(OLD_ID, 'archived')
    insertProject(NEW_ID, 'active')
  })

  test('workspaceQueuePosition：老租户的活跃 job 不进新租户的位次，新租户自己的照进', async () => {
    insertJob({ id: 'job_old_1', projectId: OLD_ID, status: 'running' })
    insertJob({ id: 'job_old_2', projectId: OLD_ID, status: 'running' })
    const mineCreatedAt = now() + 1000

    // 反半：只按名字的版本在这里会得到 **2**（把归档租户两条 running 当成"排在我前面"），
    // 进而把 etaSeconds 抬成 2×中位耗时——一个看起来合理的错数字。
    expect(workspaceQueuePosition(db, NEW_ID, SHARED_NAME, mineCreatedAt)).toBe(0)

    // 正半：换成"永远返回 0"的实现这一格就挡住了。自己项目的活跃 job 必须照算。
    insertJob({ id: 'job_new_1', projectId: NEW_ID, status: 'running' })
    expect(workspaceQueuePosition(db, NEW_ID, SHARED_NAME, mineCreatedAt)).toBe(1)

    // 第三个租户视角不干扰：老租户自己查仍然看到它这两条（复合键不是"只认新租户"）。
    expect(workspaceQueuePosition(db, OLD_ID, SHARED_NAME, mineCreatedAt)).toBe(2)
  })

  test('medianDurationForWaiting：样本不跨同名租户，且本租户满 3 条时中位数照算', async () => {
    // 老租户 3 条成功样本，每条 60s
    for (const [i, id] of ['job_old_s1', 'job_old_s2', 'job_old_s3'].entries()) {
      insertJob({ id, projectId: OLD_ID, status: 'succeeded', startedAt: 1_000_000 + i * 1000, finishedAt: 1_060_000 + i * 1000 })
    }

    // 反半：只按名字的版本会返回 60_000（拿别人的历史耗时给自己算 ETA）。
    expect(medianDurationForWaiting(db, NEW_ID, SHARED_NAME)).toBeNull()

    // 正半：挡住"直接 return null"这个同样能通过上一格的笨实现——本租户满 3 条就必须给中位数。
    for (const [i, id] of ['job_new_s1', 'job_new_s2', 'job_new_s3'].entries()) {
      insertJob({ id, projectId: NEW_ID, status: 'succeeded', startedAt: 2_000_000 + i * 1000, finishedAt: 2_010_000 + i * 1000 })
    }
    expect(medianDurationForWaiting(db, NEW_ID, SHARED_NAME)).toBe(10_000)
    // 老租户那侧仍然算自己的（两半都不许串）。
    expect(medianDurationForWaiting(db, OLD_ID, SHARED_NAME)).toBe(60_000)
  })

  test('medianDurationForRunner：窄样本按 projectId；宽样本退化档刻意保持跨 project 的既有语义', async () => {
    insertRunner()
    // 本租户在 runner A 上只有 1 条样本(10s)，老租户在同一 runner 上有 3 条(60s)
    insertJob({ id: 'job_new_r1', projectId: NEW_ID, status: 'succeeded', runnerId: RUNNER_ID, startedAt: 3_000_000, finishedAt: 3_010_000 })
    for (const [i, id] of ['job_old_r1', 'job_old_r2', 'job_old_r3'].entries()) {
      insertJob({ id, projectId: OLD_ID, status: 'succeeded', runnerId: RUNNER_ID, startedAt: 4_000_000 + i * 1000, finishedAt: 4_060_000 + i * 1000 })
    }

    // 窄档不足 3 条 ⇒ 走 wide：「该 runner 全部成功构建的中位数」——**跨 project 是原文语义，
    // 不是漏改**。4 条样本 {10s,60s,60s,60s} 的中位数 = (60+60)/2 = 60s。
    // 这一格挡住的是"顺手把 wide 也按 projectId 收窄"那个方向——那会让窄档不足时直接没 ETA。
    expect(medianDurationForRunner(db, RUNNER_ID, NEW_ID, SHARED_NAME)).toBe(60_000)

    // 另一侧：本租户自己满 3 条时，窄档必须优先且**不含**老租户的 60s。
    insertJob({ id: 'job_new_r2', projectId: NEW_ID, status: 'succeeded', runnerId: RUNNER_ID, startedAt: 5_000_000, finishedAt: 5_010_000 })
    insertJob({ id: 'job_new_r3', projectId: NEW_ID, status: 'succeeded', runnerId: RUNNER_ID, startedAt: 5_100_000, finishedAt: 5_020_000 })
    expect(medianDurationForRunner(db, RUNNER_ID, NEW_ID, SHARED_NAME)).toBe(10_000)
  })

  test('pickLruWorkspaces：别的同名租户的活跃 job 不该挡住本租户的 workspace 回收', async () => {
    insertRunner()
    const stale = now() - WORKSPACE_MIN_AGE_MS - 60_000 // 过 24h 保护线
    insertWorkspace(NEW_ID, 'wst_new', stale)

    // 反半：老租户有活跃 job ⇒ 只按名字的版本认为"这个 workspace 在忙"，于是**一个回收目标
    // 都不返回**，现象是磁盘水位一直下不去、没有任何报错。
    insertJob({ id: 'job_old_busy', projectId: OLD_ID, status: 'running' })
    expect(pickLruWorkspaces(db, RUNNER_ID, now()).map((w) => w.workspaceTag)).toEqual(['wst_new'])

    // 正半：本租户自己有活跃 job 时必须**不**返回（挡住"永远返回全部候选"的笨实现）。
    insertJob({ id: 'job_new_busy', projectId: NEW_ID, status: 'running' })
    expect(pickLruWorkspaces(db, RUNNER_ID, now())).toEqual([])
  })

  // 🔴 这条是审查第 38 号（F10）指出的**真实覆盖缺口**的落点：`hidden_at` 只从**展示层**拿掉
  // job，调度/排队口径必须照常看见全部行。审查实测"给 ETA 样本加 `.where(isNull(hiddenAt))`"
  // ⇒ **0 红**（NOT_CAUGHT），而它**不是等价重写**：中位数会变、样本不足时还会变 `null`。
  // ⚠️ 别把这条读成"已经都盖住了"：同文件里 `workspaceQueuePosition` / `runnerQueuePosition`
  // 与 `heartbeat.ts` 的三处查询**只取非终态**，加过滤在那几支是真 no-op（正确的绿，不该补用例）。
  test('🔴 ETA 样本必须把【被隐藏的终态行】算进去（F10：审查实测"给样本加 hidden 过滤"曾 0 红）', () => {
    insertRunner()
    // 先造 3 条 60s 的终态样本、**把它们隐藏掉**——这是生产里的真实形状（测试脚本的合成构建
    // 跑完就是终态，被 hide 之后从列表里消失）。
    for (const [i, id] of ['job_hid_s1', 'job_hid_s2', 'job_hid_s3'].entries()) {
      insertJob({ id, projectId: NEW_ID, status: 'succeeded', runnerId: RUNNER_ID, startedAt: 6_000_000 + i * 1000, finishedAt: 6_060_000 + i * 1000 })
    }
    // 前提：真的隐藏了 3 条（而不是"一条都没隐藏"，那样下面两条断言什么都没测）。
    expect(performJobHide(db, { project: SHARED_NAME }, now())).toEqual({ matched: 3, hidden: 3, skippedNonTerminal: 0 })

    // 再补 3 条**可见**的 10s 样本。
    // 🔴 两组刻意取**不同值**：这样"把被隐藏的行滤掉"得到的是**另一个数**（10000），而不是
    // "样本不足 ⇒ null"——后者连一个"干脆永远返回 null"的笨实现也能通过（§㊸）。
    for (const [i, id] of ['job_vis_s1', 'job_vis_s2', 'job_vis_s3'].entries()) {
      insertJob({ id, projectId: NEW_ID, status: 'succeeded', runnerId: RUNNER_ID, startedAt: 7_000_000 + i * 1000, finishedAt: 7_010_000 + i * 1000 })
    }

    // 不过滤：6 条样本 {60s,60s,60s,10s,10s,10s} 的中位数 = (10+60)/2 = 35s。
    // 过滤 hidden：只剩那 3 条 10s ⇒ 10000。
    expect(medianDurationForWaiting(db, NEW_ID, SHARED_NAME)).toBe(35_000)
    // 同一条 `sampleDurations` 的另一个入口（窄档 6 ≥ MIN_SAMPLES，走不到 wide 退化档）。
    expect(medianDurationForRunner(db, RUNNER_ID, NEW_ID, SHARED_NAME)).toBe(35_000)
  })

  // 上一条盖的是**窄档**（按 `(runnerId, projectId, project)` 取样本）。这一条盖 **wide 退化档**——
  // 🔴 它不是为了凑数：窄档样本 < `MIN_SAMPLES` 是**新工程头几次构建的常态**（还没有历史样本），
  // 而那时 **wide 是唯一的 ETA 来源**（`lib/build-snapshot.ts` 与 `routes/builds.ts` 都调
  // `medianDurationForRunner`）。wide 若被 hidden 过滤掉 ⇒ 样本归零/不足 ⇒ **ETA 静默变 `null`**
  // （界面直接不显示 ETA，不报错）。审查实测"只过滤 wide 那一行"⇒ **0 红**，所以它曾经也是缺口。
  test('🔴 wide 退化档的 ETA 样本同样必须把【被隐藏的终态行】算进去（窄档 < MIN_SAMPLES 时唯一的来源）', () => {
    insertRunner()
    // 刻意让**本租户（NEW_ID）一条样本都没有** ⇒ 窄档 0 条 ⇒ 必然走 wide。
    for (const [i, id] of ['job_wide_s1', 'job_wide_s2', 'job_wide_s3'].entries()) {
      insertJob({ id, projectId: OLD_ID, status: 'succeeded', runnerId: RUNNER_ID, startedAt: 8_000_000 + i * 1000, finishedAt: 8_060_000 + i * 1000 })
    }
    // 前提：真的隐藏了 3 条（否则下面那条断言什么都没测）。
    expect(performJobHide(db, { project: SHARED_NAME }, now())).toEqual({ matched: 3, hidden: 3, skippedNonTerminal: 0 })
    for (const [i, id] of ['job_wide_v1', 'job_wide_v2', 'job_wide_v3'].entries()) {
      insertJob({ id, projectId: OLD_ID, status: 'succeeded', runnerId: RUNNER_ID, startedAt: 9_000_000 + i * 1000, finishedAt: 9_010_000 + i * 1000 })
    }

    // 不过滤：窄档 0 条 → wide 6 条 {60s×3, 10s×3} → 35000。
    // 过滤 hidden：窄档仍是 0 条 → wide 只剩 3 条 10s → 10000（**也不是 `null`**）。
    expect(medianDurationForRunner(db, RUNNER_ID, NEW_ID, SHARED_NAME)).toBe(35_000)
  })
})
