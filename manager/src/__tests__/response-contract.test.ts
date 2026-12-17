// manager/src/__tests__/response-contract.test.ts
//
// 【为什么需要这一层，先讲意图】2026-08-27 生产缺陷：心跳响应的 `reclaimTargets` 契约声明
// `deviceId`、实现发 `projectId`，runner 的类型是从契约生成的 ⇒ **整个响应解析失败**，
// 生产上刷了 353 次，回收指令 / `cancelJobIds` / `activeReservations` 三样一起静默失效。
//
// 事后追问"契约测试为什么没抓住"，答案是一个结构性缺口：
//
//   fixture ↔ schema        ✅ schema/__tests__/fixtures.test.ts
//   Rust 类型 ↔ schema      ✅ 生成的（typify 从 JSON Schema 生），必然一致
//   **manager 实际返回的 JSON ↔ schema**   🔴 **零覆盖**
//
// ⇒ runner 那侧不可能漂（类型是生成的），**唯一能漂的就是 TS 这边手写的响应对象字面量**，
// 而它此前没有任何东西盯着。本文件就是补这一层：**拿契约去 parse 真实响应**。
//
// 【两条设计约束，都是踩出来的】
//   ① **一个端点一个 test()**。第一版写成"一个 test 跑完所有端点"，结果中途某个端点抛异常
//      直接中止，后面的端点连跑都没跑到——而输出看起来只是"少了几行"，很容易被读成"通过了"。
//      拆开之后，一个端点坏不影响其余端点的结论。
//   ② 🔴 **`reclaimTargets` 必须构造成非空**。空数组对新旧两份 schema 都合法 ⇒ 只测默认路径
//      的话，这个判据对"字段名写错"**零鉴别力**——生产上那个缺陷正是只在磁盘水位触发、
//      数组非空时才显形，所以它能潜伏两天。见 `docs/testing/09` §㊸。

import type Database from 'better-sqlite3'
import type { Hono } from 'hono'
import { afterEach, beforeEach, describe, expect, test } from 'vitest'
import { createApp } from '../app.ts'
import { closeDb, openDb, type Db } from '../db/client.ts'
import { projects as projectsTable, tokens as tokensTable, workspaces as workspacesTable } from '../db/schema.ts'
import * as api from '../../schema/api.ts'
import type { Config } from '../lib/config.ts'
import { WORKSPACE_MIN_AGE_MS } from '../lib/constants.ts'
import { hashToken } from '../lib/token.ts'
import { now } from '../lib/time.ts'

const BOOTSTRAP_KEY = 'test-bootstrap-key'
const PROJECT_TOKEN = 'fgp_contract'

let sqlite: Database.Database
let db: Db
let app: Hono

beforeEach(() => {
  const opened = openDb(':memory:')
  sqlite = opened.sqlite
  db = opened.db
  const config: Config = { port: 0, dbPath: ':memory:', bootstrapKey: BOOTSTRAP_KEY, protocolCompatibility: 'observe' }
  ;({ app } = createApp(db, config))
  db.insert(projectsTable).values({ id: 'prj_contract', name: 'p', state: 'active', createdAt: now() }).run()
  db.insert(tokensTable)
    .values({ id: 'tok_contract', kind: 'project', role: 'admin', hash: hashToken(PROJECT_TOKEN), projectId: 'prj_contract', createdAt: now() })
    .run()
})

afterEach(() => closeDb(sqlite))

async function call(method: string, path: string, opts: { token?: string; body?: unknown } = {}) {
  const headers: Record<string, string> = {}
  if (opts.token) headers.Authorization = `Bearer ${opts.token}`
  if (opts.body !== undefined) headers['Content-Type'] = 'application/json'
  const res = await app.request(path, { method, headers, body: opts.body !== undefined ? JSON.stringify(opts.body) : undefined })
  const text = await res.text()
  return { status: res.status, json: text.length > 0 ? JSON.parse(text) : null }
}

/** 断言"真实响应符合契约"，失败时把 zod 的 issue 路径原样打出来（`reclaimTargets.0.deviceId:
 *  Required` 这种，一眼看出是哪个字段漂了，不用再去 diff 两个大对象）。 */
function expectMatchesContract(schema: { safeParse: (v: unknown) => { success: boolean; error?: { issues: { path: (string | number)[]; message: string }[] } } }, body: unknown, label: string) {
  const parsed = schema.safeParse(body)
  if (!parsed.success) {
    const detail = (parsed.error?.issues ?? []).map((i) => `${i.path.join('.') || '(root)'}: ${i.message}`).join('；')
    throw new Error(`${label} 的真实响应不符合契约 —— ${detail}\n实际响应：${JSON.stringify(body)}`)
  }
  expect(parsed.success).toBe(true)
}

async function registerRunner(name = 'r1') {
  const { json } = await call('POST', '/v1/runners/register', {
    token: BOOTSTRAP_KEY,
    body: { name, hostname: 'h', httpUrl: 'http://127.0.0.1:7979', labels: [], maxConcurrent: 1, workspaceRoot: '/srv/forge' },
  })
  return json as { runnerId: string; runnerToken: string }
}

const SAMPLE_CONFIG = {
  mounts: [],
  dockerArgs: {},
  env: {},
  sync: { exclude: [] },
  image: { source: 'registry' as const, image: 'img:latest' },
}

async function submitBuild() {
  const { json } = await call('POST', '/v1/builds', {
    token: PROJECT_TOKEN,
    body: { project: 'p', command: ['gradle', 'build'], artifacts: [], imageTag: 'img:tag', config: SAMPLE_CONFIG },
  })
  return json as { jobId: string; jobSecret: string }
}

describe('契约一致性：manager 实际返回的响应必须能被契约 schema 解析', () => {
  test('POST /v1/runners/register', async () => {
    const { json } = await call('POST', '/v1/runners/register', {
      token: BOOTSTRAP_KEY,
      body: { name: 'r1', hostname: 'h', httpUrl: 'http://127.0.0.1:7979', labels: [], maxConcurrent: 1, workspaceRoot: '/srv/forge' },
    })
    expectMatchesContract(api.registerRunner.res, json, 'registerRunner')
  })

  test('🔴 POST /v1/runners/heartbeat —— reclaimTargets **非空**（2026-08-27 生产缺陷的回归）', async () => {
    const runner = await registerRunner()

    // 造出"水位触发 + 有可回收 workspace"：磁盘 5% 远低于回收阈值，workspace 超过 minAge
    // 且没有活跃 job。**这是让 reclaimTargets 非空的唯一途径**，也正是生产上那条心跳的形态。
    db.insert(workspacesTable)
      .values({
        runnerId: runner.runnerId,
        projectId: 'prj_contract',
        project: 'p',
        workspaceTag: 'wst_a195b2a32920',
        bytes: 1024,
        lastBuildAt: now() - WORKSPACE_MIN_AGE_MS - 60_000,
      })
      .run()

    const { json } = await call('POST', '/v1/runners/heartbeat', {
      token: runner.runnerToken,
      body: { epoch: 0, activeJobs: [], diskFreePct: 5, diskTotalBytes: 1_000_000 },
    })

    // 先钉住"这次真的非空"——否则下面那条断言会退化成"空数组符合契约"，等于没测（§㊸）。
    const body = json as { reclaimWanted: boolean; reclaimTargets: unknown[] }
    expect(body.reclaimWanted).toBe(true)
    expect(body.reclaimTargets.length).toBeGreaterThan(0)

    expectMatchesContract(api.heartbeat.res, json, 'heartbeat')

    // workspaceTag 必须原样带出来：少了它，runner 只能退回"无 tag"路径，而那个目录在真机上
    // 根本不存在（runner-linux-2 实测），回收会安静地删一个不存在的目录、不释放任何空间。
    expect(body.reclaimTargets[0]).toMatchObject({
      projectId: 'prj_contract',
      project: 'p',
      workspaceTag: 'wst_a195b2a32920',
    })
  })

  test('POST /v1/runners/heartbeat：磁盘测量失败的 (0, 0) 不触发 workspace 回收', async () => {
    const runner = await registerRunner('unknown-disk')

    db.insert(workspacesTable)
      .values({
        runnerId: runner.runnerId,
        projectId: 'prj_contract',
        project: 'p',
        workspaceTag: 'wst_unknown_disk',
        bytes: 1024,
        lastBuildAt: now() - WORKSPACE_MIN_AGE_MS - 60_000,
      })
      .run()

    const { json } = await call('POST', '/v1/runners/heartbeat', {
      token: runner.runnerToken,
      body: { epoch: 0, activeJobs: [], diskFreePct: 0, diskTotalBytes: 0 },
    })

    expect(json).toMatchObject({ reclaimWanted: false, reclaimTargets: [] })
  })

  test('POST /v1/builds', async () => {
    await registerRunner()
    const { json } = await call('POST', '/v1/builds', {
      token: PROJECT_TOKEN,
      body: { project: 'p', command: ['gradle', 'build'], artifacts: [], imageTag: 'img:tag', config: SAMPLE_CONFIG },
    })
    expectMatchesContract(api.createBuild.res, json, 'createBuild')
  })

  test('GET /v1/builds/:id（BuildSnapshot）', async () => {
    await registerRunner()
    const build = await submitBuild()
    const { json } = await call('GET', `/v1/builds/${build.jobId}`, { token: PROJECT_TOKEN })
    expectMatchesContract(api.buildSnapshot, json, 'buildSnapshot')
  })

  test('GET /v1/builds（列表）', async () => {
    await registerRunner()
    await submitBuild()
    const { json } = await call('GET', '/v1/builds?limit=5', { token: PROJECT_TOKEN })
    expectMatchesContract(api.listBuilds.res, json, 'listBuilds')
  })

  test('PUT /v1/builds/:id/lease', async () => {
    await registerRunner()
    const build = await submitBuild()
    const { json } = await call('PUT', `/v1/builds/${build.jobId}/lease`, { token: PROJECT_TOKEN })
    expectMatchesContract(api.putLease.res, json, 'putLease')
  })

  test('POST /v1/reservations/verify', async () => {
    const runner = await registerRunner()
    const build = await submitBuild()
    const { json } = await call('POST', '/v1/reservations/verify', {
      token: runner.runnerToken,
      body: { jobId: build.jobId, jobSecret: build.jobSecret, runnerId: runner.runnerId, manifestVersion: 1, reservationId: 'rsv_1' },
    })
    expectMatchesContract(api.verifyReservation.res, json, 'verifyReservation')
  })

  test('POST /v1/builds/:id/ready', async () => {
    const runner = await registerRunner()
    const build = await submitBuild()
    await call('POST', '/v1/reservations/verify', {
      token: runner.runnerToken,
      body: { jobId: build.jobId, jobSecret: build.jobSecret, runnerId: runner.runnerId, manifestVersion: 1, reservationId: 'rsv_1' },
    })
    const r = await call('POST', `/v1/builds/${build.jobId}/ready`, {
      token: PROJECT_TOKEN,
      body: { manifestVersion: 1, reservationId: 'rsv_1', syncStats: { mode: 'full', bytes: 0, files: 0 } },
    })
    expect(r.status).toBe(200)
    expectMatchesContract(api.postReady.res, r.json, 'postReady')
  })

  test('POST /v1/auth/verify', async () => {
    const runner = await registerRunner()
    const { json } = await call('POST', '/v1/auth/verify', { token: runner.runnerToken, body: { token: PROJECT_TOKEN } })
    expectMatchesContract(api.authVerify.res, json, 'authVerify')
  })

  test('POST /v1/workspaces/report', async () => {
    const runner = await registerRunner()
    const { json, status } = await call('POST', '/v1/workspaces/report', {
      token: runner.runnerToken,
      body: { projectId: 'prj_contract', project: 'p', workspaceTag: 'wst_x', bytes: 1, lastBuildAt: now(), manifestVersion: 1, syncRulesHash: 'h' },
    })
    expect(status).toBe(200)
    expectMatchesContract(api.reportWorkspace.res, json, 'reportWorkspace')
  })

  // `/healthz` 不在 `schema/api.ts` 里（它是运维向探测端点，没有走 zod→JSON Schema 那条管线），
  // 所以这两条不用 expectMatchesContract，直接钉四个字段。为什么要单独立两条：
  // version/commit 是**管理页会原样显示**的两个值（侧边栏底部 + job 详情页头部），少一个就只剩
  // 半行字、而且不报错——正是本仓库最想避免的静默形态。
  test('GET /healthz：version/commit 来自 Config（管理页 `manager <version> · <commit>` 的数据源）', async () => {
    const { app: appWithBuild } = createApp(db, {
      port: 0,
      dbPath: ':memory:',
      bootstrapKey: BOOTSTRAP_KEY,
      protocolCompatibility: 'observe',
      managerVersion: '0.14.1',
      managerCommit: 'a1b2c3d',
    })
    const res = await appWithBuild.request('/healthz')
    expect(res.status).toBe(200)
    expect(await res.json()).toEqual({ status: 'ok', db: 'ok', version: '0.14.1', commit: 'a1b2c3d' })
  })

  test('GET /healthz：Config 没给版本时落兜底值——字段不能消失（否则前端只能显示半行）', async () => {
    // beforeEach 里那个最小 Config（全仓 25 处测试都是这么搓的，都不关心构建信息）。
    const res = await app.request('/healthz')
    expect(await res.json()).toEqual({ status: 'ok', db: 'ok', version: 'dev', commit: 'local' })
  })
})
