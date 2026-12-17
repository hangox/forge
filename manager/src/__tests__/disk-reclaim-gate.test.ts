// manager/src/__tests__/disk-reclaim-gate.test.ts
//
// T6 的安全修复验收（docs/design/32 §4.3）：**只有真实 Observed 的磁盘读数才允许触发回收。**
//
// 【这是不可逆动作，测试必须证明的是"没删"而不是"没报错"】磁盘低水位回收的产物是
// `reclaimTargets`——runner 拿到它就去删工作区。所以本文件不满足于断言 `reclaimWanted=false`，
// 而是**先造出一个真的会被回收的 workspace，并前置断言"如果门不存在，这个夹具确实会产出非空
// 删除清单"**，再断言加了门之后清单为空。
//
// 🔴 那个前置断言不是装饰：没有它，`reclaimTargets === []` 有两种成因——"门挡住了"和
// "这个夹具本来就没有可回收目标"，两者输出完全同形（§㊸/§107：验收太弱时，一个什么都没做的
// 实现也能通过）。本文件的反证用例（freePct=5）用同一个夹具断言清单非空，把这两种成因分开。

import type Database from 'better-sqlite3'
import type { Hono } from 'hono'
import { eq } from 'drizzle-orm'
import { afterEach, beforeEach, describe, expect, test } from 'vitest'
import { createApp } from '../app.ts'
import { closeDb, openDb, type Db } from '../db/client.ts'
import { projects as projectsTable, runners as runnersTable, workspaces as workspacesTable } from '../db/schema.ts'
import type { Config } from '../lib/config.ts'
import { WORKSPACE_MIN_AGE_MS } from '../lib/constants.ts'
import { pickLruWorkspaces } from '../lib/heartbeat.ts'
import { now } from '../lib/time.ts'

const BOOTSTRAP_KEY = 'test-bootstrap-key'
const WORKSPACE_TAG = 'wst_t6gate'

let sqlite: Database.Database
let db: Db
let app: Hono

beforeEach(() => {
  const opened = openDb(':memory:')
  sqlite = opened.sqlite
  db = opened.db
  const config: Config = { port: 0, dbPath: ':memory:', bootstrapKey: BOOTSTRAP_KEY, protocolCompatibility: 'observe' }
  ;({ app } = createApp(db, config))
  db.insert(projectsTable).values({ id: 'prj_t6', name: 'p', state: 'active', createdAt: now() }).run()
})

afterEach(() => closeDb(sqlite))

async function registerRunner(name = 't6-runner'): Promise<{ runnerId: string; runnerToken: string }> {
  const res = await app.request('/v1/runners/register', {
    method: 'POST',
    headers: { Authorization: `Bearer ${BOOTSTRAP_KEY}`, 'Content-Type': 'application/json' },
    body: JSON.stringify({ name, hostname: name, httpUrl: 'http://127.0.0.1:7979', labels: [], maxConcurrent: 1, workspaceRoot: '/srv/forge' }),
  })
  expect(res.status).toBe(200)
  return (await res.json()) as { runnerId: string; runnerToken: string }
}

async function heartbeat(
  runnerToken: string,
  diskFreePct: number,
  diskTotalBytes: number,
): Promise<{ reclaimWanted: boolean; reclaimTargets: unknown[] }> {
  const res = await app.request('/v1/runners/heartbeat', {
    method: 'POST',
    headers: { Authorization: `Bearer ${runnerToken}`, 'Content-Type': 'application/json' },
    body: JSON.stringify({ epoch: 0, activeJobs: [], diskFreePct, diskTotalBytes }),
  })
  expect(res.status).toBe(200)
  return (await res.json()) as { reclaimWanted: boolean; reclaimTargets: unknown[] }
}

/** 造一个"确实会被回收"的 workspace：超过 minAge、没有活跃 job（缺任一条 pickLruWorkspaces 都不选它）。 */
function seedReclaimableWorkspace(runnerId: string): void {
  db.insert(workspacesTable)
    .values({
      runnerId,
      projectId: 'prj_t6',
      project: 'p',
      workspaceTag: WORKSPACE_TAG,
      bytes: 1024,
      lastBuildAt: now() - WORKSPACE_MIN_AGE_MS - 60_000,
    })
    .run()
}

function runnerRow(runnerId: string) {
  return db.select().from(runnersTable).where(eq(runnersTable.id, runnerId)).get()!
}

describe('T6 回收门：非 Observed 的磁盘读数不得触发回收（这是会删数据的那条路）', () => {
  test('🔴 freePct=0 + totalBytes=0（旧失败哨兵）⇒ 不回收，且库里的假 0 被抹成 NULL', async () => {
    const runner = await registerRunner()
    seedReclaimableWorkspace(runner.runnerId)

    // 前置断言：夹具确实有可回收目标（≥1）。把下面这几行的期望值改成 0 会让整条用例失去鉴别力。
    expect(pickLruWorkspaces(db, runner.runnerId, now()).map((w) => w.workspaceTag)).toEqual([WORKSPACE_TAG])

    const body = await heartbeat(runner.runnerToken, 0, 0)

    expect(body.reclaimWanted).toBe(false)
    expect(body.reclaimTargets).toEqual([])

    // 不把旧哨兵存成"0% 空闲"（`32-runner负载感知调度设计.md` §4.3：不再把假 0 作为正式资源值存/显示）。
    const row = runnerRow(runner.runnerId)
    expect(row.diskFreePct).toBeNull()
    expect(row.diskTotal).toBeNull()
  })

  test('🔴 totalBytes=0 时即使 freePct 看着正常（50）也仍是哨兵 ⇒ 不回收', async () => {
    const runner = await registerRunner()
    seedReclaimableWorkspace(runner.runnerId)
    expect(pickLruWorkspaces(db, runner.runnerId, now())).toHaveLength(1)

    const body = await heartbeat(runner.runnerToken, 50, 0)

    expect(body.reclaimWanted).toBe(false)
    expect(body.reclaimTargets).toEqual([])
    expect(runnerRow(runner.runnerId).diskFreePct).toBeNull()
  })

  test('反证：freePct=5 + totalBytes>0（真实快满）仍然触发回收——门不能把该回收的也堵掉', async () => {
    const runner = await registerRunner()
    seedReclaimableWorkspace(runner.runnerId)

    const body = await heartbeat(runner.runnerToken, 5, 1_000_000)

    expect(body.reclaimWanted).toBe(true)
    expect(body.reclaimTargets.length).toBeGreaterThan(0)
    expect(body.reclaimTargets[0]).toMatchObject({ projectId: 'prj_t6', project: 'p', workspaceTag: WORKSPACE_TAG })
    // Observed 的读数必须原样落库（不是 NULL）。
    expect(runnerRow(runner.runnerId).diskFreePct).toBe(5)
    expect(runnerRow(runner.runnerId).diskTotal).toBe(1_000_000)
  })

  test('反证：freePct=0 + totalBytes>0 是真实满盘 ⇒ 必须仍然回收（不能把"所有 0"都当错误）', async () => {
    const runner = await registerRunner()
    seedReclaimableWorkspace(runner.runnerId)

    const body = await heartbeat(runner.runnerToken, 0, 1_000_000)

    expect(body.reclaimWanted).toBe(true)
    expect(body.reclaimTargets.length).toBeGreaterThan(0)
    // 真实满盘 0% 必须原样保留为 0（不是被抹成 NULL）。
    expect(runnerRow(runner.runnerId).diskFreePct).toBe(0)
  })

  test('注册后从未上报磁盘的 runner：库里磁盘列为 NULL（never-observed 的持久化形态）', async () => {
    const runner = await registerRunner()
    const row = runnerRow(runner.runnerId)
    expect(row.diskFreePct).toBeNull()
    expect(row.diskTotal).toBeNull()
  })
})
