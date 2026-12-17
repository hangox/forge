// manager/src/__tests__/runner-state-audit.test.ts
//
// 【2026-09-04 新增】PATCH /api/runners/:id 的 state 变更审计（stateChangedAt/stateChangeReason）。
//
// 起因：runner-pool-3 被 disabled 之后事后完全查不出"什么时候"——心跳照常、管理页显示在线，
// 只是不再领活，是个"错了但什么都不响"的状态。只记时间，不记"谁"（当前系统只有一个管理
// 账号，加一列操作者永远是同一个值，那是假审计）；reason 只在管理页禁用交互提供了输入框
// 之后才有意义写入（没有填写入口的字段永远是 null，同样是假审计）。
//
// 【为什么单独开一个文件，不加进 api-main-path.test.ts 的 /api/runners describe】
// 那个 describe 目前会因为一个完全无关的并发改动（另一条迁移线加的 jobs.canceled_by_kind/
// canceled_by 两列尚未注册进 drizzle 迁移 journal）而对任何触达 jobsTable 全列 select 的
// 路径返回 500——GET /api/runners 的 currentJob 查询正是其中之一。这不是本次改动引入的
// 问题，也不是本次改动能修的（不是我们这条迁移线的范围）。为了让 state 审计的验证不被这个
// 无关的、临时的坏状态挡住，这里只测 PATCH（完全不碰 jobsTable）+ 直接读 runnersTable
// 原始列（同样不碰 jobsTable），不经过 GET /api/runners。

import BetterSqlite3 from 'better-sqlite3'
import type Database from 'better-sqlite3'
import type { Hono } from 'hono'
import { afterEach, beforeEach, describe, expect, test, vi } from 'vitest'
import { eq } from 'drizzle-orm'
import { createApp } from '../app.ts'
import { closeDb, openDb, type Db } from '../db/client.ts'
import { runners as runnersTable } from '../db/schema.ts'
import type { Config } from '../lib/config.ts'

const BOOTSTRAP_KEY = 'test-bootstrap-key'

let sqlite: Database.Database
let db: Db
let app: Hono

beforeEach(() => {
  const opened = openDb(':memory:')
  sqlite = opened.sqlite
  db = opened.db
  // 【临时补丁，仅用于让本文件的测试在当前 worktree 状态下能跑，与本次改动无关，随时可删】
  // db/schema.ts 的 jobs 表已经声明了 canceledByKind/canceledBy 两列（另一条并发改动，
  // 0017_canceled_by.sql 文件已写但尚未注册进 drizzle/meta/_journal.json），
  // 导致任何触达 jobsTable 全列 select 的路径（含 RegisterRunner 事件本身，它会走
  // loadModelSlice({kind:'byRunnerId',...})）在当前迁移状态下 500。这不是本次改动
  // 引入的问题，本次改动也不负责修——这里只是让测试不被这个无关的、临时的缺口挡住。
  // 一旦那条迁移线正式注册进 journal，这两行会因为列已存在而报错，用 try/catch 兜底
  // 让它自然失效，不需要手动删除。
  try {
    sqlite.exec('ALTER TABLE `jobs` ADD `canceled_by_kind` text')
    sqlite.exec('ALTER TABLE `jobs` ADD `canceled_by` text')
  } catch {
    // 列已存在（真正的迁移已经注册）——忽略，说明这个临时补丁已经不需要了。
  }
  const config: Config = { port: 0, dbPath: ':memory:', bootstrapKey: BOOTSTRAP_KEY, protocolCompatibility: 'observe' }
  ;({ app } = createApp(db, config))
})

afterEach(() => {
  closeDb(sqlite)
  vi.useRealTimers()
})

async function call(method: string, path: string, opts: { token?: string; cookie?: string; body?: unknown } = {}) {
  const headers: Record<string, string> = {}
  if (opts.token) headers.Authorization = `Bearer ${opts.token}`
  if (opts.cookie) headers.Cookie = opts.cookie
  if (opts.body !== undefined) headers['Content-Type'] = 'application/json'
  const res = await app.request(path, { method, headers, body: opts.body !== undefined ? JSON.stringify(opts.body) : undefined })
  const text = await res.text()
  return { status: res.status, json: text.length > 0 ? JSON.parse(text) : null, headers: res.headers }
}

function cookieFrom(headers: Headers): string {
  const raw = headers.get('set-cookie') ?? ''
  return raw.split(';')[0] ?? ''
}

async function loginBootstrap() {
  const res = await call('POST', '/api/session', { body: { token: BOOTSTRAP_KEY } })
  return { ...res, cookie: cookieFrom(res.headers) }
}

async function registerRunner(name = 'runner-a') {
  const { json } = await call('POST', '/v1/runners/register', {
    token: BOOTSTRAP_KEY,
    body: { name, hostname: 'h', httpUrl: 'http://127.0.0.1:7979', labels: [], maxConcurrent: 1, workspaceRoot: '/srv/forge' },
  })
  return json as { runnerId: string; runnerToken: string }
}

/** 直接读 runnersTable 的原始列——不经过 GET /api/runners（那条路径因为无关的并发改动
 *  暂时会 500，见文件头说明），只用来验证 PATCH 落盘的原始事实。 */
function readRunnerRow(runnerId: string) {
  return db
    .select({ state: runnersTable.state, stateChangedAt: runnersTable.stateChangedAt, stateChangeReason: runnersTable.stateChangeReason })
    .from(runnersTable)
    .where(eq(runnersTable.id, runnerId))
    .get()!
}

describe('PATCH /api/runners/:id 的 state 变更审计', () => {
  test('注册时 stateChangedAt/stateChangeReason 均为 null——没有这个事实之前不伪造', async () => {
    const runner = await registerRunner()
    const row = readRunnerRow(runner.runnerId)
    expect(row.state).toBe('active')
    expect(row.stateChangedAt).toBeNull()
    expect(row.stateChangeReason).toBeNull()
  })

  test('禁用时记录 stateChangedAt + 提供的 reason；重新启用时 stateChangedAt 刷新、reason 清空', async () => {
    vi.useFakeTimers()
    vi.setSystemTime(1_000_000)

    const runner = await registerRunner()
    const { cookie } = await loginBootstrap()

    const disable = await call('PATCH', `/api/runners/${runner.runnerId}`, {
      cookie,
      body: { state: 'disabled', reason: '镜像被 GC 清理，排查中' },
    })
    expect(disable.status).toBe(200)

    const afterDisable = readRunnerRow(runner.runnerId)
    expect(afterDisable.state).toBe('disabled')
    expect(afterDisable.stateChangedAt).toBe(1_000_000)
    expect(afterDisable.stateChangeReason).toBe('镜像被 GC 清理，排查中')

    // 时间前进，再重新启用——核心断言：stateChangedAt 必须跟着刷新（不是只在第一次写入时
    // 生效），且旧的禁用原因必须清空（对一台已经重新启用的 runner，它是过期信息）。
    vi.setSystemTime(2_000_000)
    const enable = await call('PATCH', `/api/runners/${runner.runnerId}`, { cookie, body: { state: 'active' } })
    expect(enable.status).toBe(200)

    const afterEnable = readRunnerRow(runner.runnerId)
    expect(afterEnable.state).toBe('active')
    expect(afterEnable.stateChangedAt).toBe(2_000_000)
    expect(afterEnable.stateChangeReason).toBeNull()
  })

  test('no-op PATCH（重复设成当前值）不刷新 stateChangedAt——避免把"最近一次真正的变更"冲掉', async () => {
    vi.useFakeTimers()
    vi.setSystemTime(1_000_000)

    const runner = await registerRunner()
    const { cookie } = await loginBootstrap()

    await call('PATCH', `/api/runners/${runner.runnerId}`, { cookie, body: { state: 'disabled', reason: '第一次禁用' } })
    const t1 = readRunnerRow(runner.runnerId)
    expect(t1.stateChangedAt).toBe(1_000_000)

    // 时间前进，但状态设成跟当前一样的值（disabled → disabled）——这不是一次真正的变更。
    vi.setSystemTime(9_000_000)
    const noop = await call('PATCH', `/api/runners/${runner.runnerId}`, { cookie, body: { state: 'disabled', reason: '第二次也发了，但状态没变' } })
    expect(noop.status).toBe(200)

    const t2 = readRunnerRow(runner.runnerId)
    // 核心断言：no-op 之后时间戳和原因都必须原封不动，不能被这次重复 PATCH 冲掉。
    expect(t2.stateChangedAt).toBe(1_000_000)
    expect(t2.stateChangeReason).toBe('第一次禁用')
  })

  test('禁用时不提供 reason——stateChangeReason 保持 null，不是空字符串或报错', async () => {
    vi.useFakeTimers()
    vi.setSystemTime(1_000_000)

    const runner = await registerRunner()
    const { cookie } = await loginBootstrap()

    const disable = await call('PATCH', `/api/runners/${runner.runnerId}`, { cookie, body: { state: 'disabled' } })
    expect(disable.status).toBe(200)

    const row = readRunnerRow(runner.runnerId)
    expect(row.state).toBe('disabled')
    expect(row.stateChangedAt).toBe(1_000_000)
    expect(row.stateChangeReason).toBeNull()
  })

  test('只改 name、不改 state——stateChangedAt/stateChangeReason 不受影响', async () => {
    const runner = await registerRunner()
    const { cookie } = await loginBootstrap()

    const patch = await call('PATCH', `/api/runners/${runner.runnerId}`, { cookie, body: { name: 'renamed' } })
    expect(patch.status).toBe(200)

    const row = readRunnerRow(runner.runnerId)
    expect(row.stateChangedAt).toBeNull()
    expect(row.stateChangeReason).toBeNull()
  })
})
