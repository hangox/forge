// manager/src/__tests__/route-mounting.test.ts
//
// 回归测试：控制面端点的「完整挂载路径」可达性（防 #92 那类「文件内路径对、挂载点错」复发）。
//
// `schema/__tests__/protocol-coverage.test.ts` 只从 routes 源码里用正则抓相对路径（`/register`、
// `/heartbeat`、`/report` 这类），从不检查 `app.ts` 里的实际挂载前缀——所以哪怕路由挂错了地方
// （比如 workspaces/report 被塞进 `/v1/runners` 前缀、实际变成 `/v1/runners/workspaces/report`），
// 覆盖测试也测不出来，因为相对路径在文件里始终是对的。这种 bug 只有「走完整挂载后的 app 打一次
// 完整路径、断言不是 404」才能挡。
//
// 这里用 createApp() + app.request()（不起真实端口，:memory: db），对几个关键 runner 控制面端点
// 各打一次完整路径，断言不是 404——成本低，是唯一能防住「挂载前缀错」复发的手段。

import type Database from 'better-sqlite3'
import type { Hono } from 'hono'
import { afterEach, beforeEach, describe, expect, test } from 'vitest'
import { createApp } from '../app.ts'
import { closeDb, openDb, type Db } from '../db/client.ts'
import type { Config } from '../lib/config.ts'

const BOOTSTRAP_KEY = 'test-bootstrap-key'

let sqlite: Database.Database
let db: Db
let app: Hono

beforeEach(() => {
  const opened = openDb(':memory:')
  sqlite = opened.sqlite
  db = opened.db
  const config: Config = { port: 0, dbPath: ':memory:', bootstrapKey: BOOTSTRAP_KEY, protocolCompatibility: 'observe' }
  ;({ app } = createApp(db, config))
})

afterEach(() => {
  closeDb(sqlite)
})

/** 注册一个 runner 拿 runnerToken（heartbeat/workspaces/report 都是 runnerAuth）。 */
async function registerRunner() {
  const res = await app.request('/v1/runners/register', {
    method: 'POST',
    headers: { Authorization: `Bearer ${BOOTSTRAP_KEY}`, 'Content-Type': 'application/json' },
    body: JSON.stringify({
      name: 'r1',
      hostname: 'h',
      httpUrl: 'http://127.0.0.1:7979',
      labels: [],
      maxConcurrent: 1,
      workspaceRoot: '/srv/forge',
    }),
  })
  return (await res.json()) as { runnerId: string; runnerToken: string }
}

describe('runner 控制面端点的完整挂载路径可达（不是 404）', () => {
  // 反证 #92：workspaces/report 曾被错误挂在 /v1/runners 前缀下、实际路径变成
  // /v1/runners/workspaces/report，runner 调的 /v1/workspaces/report 404。撤销 app.ts 里
  // `app.route('/v1/workspaces', workspacesReportRoute(deps))` → 这里变 404。
  test('POST /v1/workspaces/report 不是 404', async () => {
    const { runnerToken } = await registerRunner()
    const res = await app.request('/v1/workspaces/report', {
      method: 'POST',
      headers: { Authorization: `Bearer ${runnerToken}`, 'Content-Type': 'application/json' },
      body: JSON.stringify({
        projectId: 'prj_abc',
        project: 'p',
        // bytes=0 走「回收后上报删除」分支（DELETE 是 no-op，不 insert），避免 deviceId 外键
        // 约束——这里只测「路径挂对、不是 404」，不测 workspaces 表的写入语义（那在别处覆盖）。
        bytes: 0,
        lastBuildAt: 0,
        manifestVersion: 1,
        syncRulesHash: 'h',
      }),
    })
    expect(res.status).not.toBe(404)
  })

  test('POST /v1/runners/register 不是 404', async () => {
    const res = await app.request('/v1/runners/register', {
      method: 'POST',
      headers: { Authorization: `Bearer ${BOOTSTRAP_KEY}`, 'Content-Type': 'application/json' },
      body: JSON.stringify({
        name: 'r1',
        hostname: 'h',
        httpUrl: 'http://127.0.0.1:7979',
        labels: [],
        maxConcurrent: 1,
        workspaceRoot: '/srv/forge',
      }),
    })
    expect(res.status).not.toBe(404)
  })

  test('POST /v1/runners/heartbeat 不是 404', async () => {
    const { runnerToken } = await registerRunner()
    const res = await app.request('/v1/runners/heartbeat', {
      method: 'POST',
      headers: { Authorization: `Bearer ${runnerToken}`, 'Content-Type': 'application/json' },
      body: JSON.stringify({ epoch: 0, activeJobs: [], diskFreePct: 50, diskTotalBytes: 1000000 }),
    })
    expect(res.status).not.toBe(404)
  })
})
