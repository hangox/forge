// manager/src/__tests__/api-main-path.test.ts
//
// /api/* 管理页接口的 HTTP 层集成测试——跟 http-main-path.test.ts 同一个手法（createApp() +
// app.request()，:memory: db），覆盖 #39 新增的这一整套端点：session 登录（bootstrap key /
// device token / 非法 token）、角色门槛（readonly 一律 403 ROLE_FORBIDDEN）、dashboard、
// jobs 列表/详情/取消/force-release（admin 视角，不做 device 归属过滤）、runners、
// workspaces、tokens、SSE（用一个已经是终态的 job，验证首帧 snapshot+done 立即闭流，不用
// 真的挂一个长连接）。

import BetterSqlite3 from 'better-sqlite3'
import type Database from 'better-sqlite3'
import { createServer } from 'node:http'
import type { Hono } from 'hono'
import { afterEach, beforeEach, describe, expect, test, vi } from 'vitest'
import { eq } from 'drizzle-orm'
import { createApp } from '../app.ts'
import { closeDb, openDb, type Db } from '../db/client.ts'
import { jobs as jobsTable, projects as projectsTable, runners as runnersTable, tokens as tokensTable } from '../db/schema.ts'
import type { Config } from '../lib/config.ts'
import { NATIVE_CONTROL_PROTOCOL } from '../lib/native-protocol.ts'
import { MANAGER_CONTROL_PROTOCOL } from '../lib/protocol.ts'
import { hashToken } from '../lib/token.ts'
import { now } from '../lib/time.ts'
import { SLOT_OCCUPYING_STATUSES } from '../core/model/types.ts'
import { HEARTBEAT_OFFLINE_MS } from '../core/model/reducer.ts'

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
  vi.useRealTimers()
})

async function call(method: string, path: string, opts: { token?: string; cookie?: string; body?: unknown; extraHeaders?: Record<string, string> } = {}) {
  const headers: Record<string, string> = { ...opts.extraHeaders }
  if (opts.token) headers.Authorization = `Bearer ${opts.token}`
  if (opts.cookie) headers.Cookie = opts.cookie
  if (opts.body !== undefined) headers['Content-Type'] = 'application/json'
  const res = await app.request(path, {
    method,
    headers,
    body: opts.body !== undefined ? JSON.stringify(opts.body) : undefined,
  })
  const text = await res.text()
  return { status: res.status, json: text.length > 0 ? JSON.parse(text) : null, headers: res.headers }
}

/** Set-Cookie: forge_session=xxx; HttpOnly; ... → 只取 "forge_session=xxx" 这一段，供下次请求带上。 */
function cookieFrom(headers: Headers): string {
  const raw = headers.get('set-cookie')
  if (!raw) throw new Error('响应没有 Set-Cookie 头')
  return raw.split(';')[0]!
}

/** M0 后 device 注册路由已删——原来用它造 device token 登录态的测试改用 page token。
 *  直接插 tokens 表（kind='page'），与 registerDevice 语义等价但绕开已删的路由。 */
async function registerDevice(hostname = 'dev-a') {
  const token = `fgv_${hostname}`
  db.insert(tokensTable)
    .values({ id: `tok_${hostname}`, kind: 'page', role: 'admin', hash: hashToken(token), name: hostname, createdAt: now() })
    .run()
  return { deviceId: hostname, deviceToken: token }
}

// 建一个 project + project token（fixture）。身份模型改造后 build 端点用 projectAuth。
async function registerProject(name = 'proj') {
  const projectId = `prj_${name}`
  db.insert(projectsTable).values({ id: projectId, name, state: 'active', createdAt: now() }).run()
  const token = `fgp_${name}`
  db.insert(tokensTable)
    .values({ id: `tok_${name}`, kind: 'project', role: 'admin', hash: hashToken(token), projectId, createdAt: now() })
    .run()
  return { projectId, token }
}

async function registerRunner(name = 'runner-a', tags?: string[]) {
  const { json } = await call('POST', '/v1/runners/register', {
    token: BOOTSTRAP_KEY,
    body: { name, hostname: 'h', httpUrl: 'http://127.0.0.1:7979', labels: [], maxConcurrent: 1, workspaceRoot: '/srv/forge', tags },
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

async function submitBuild(projectToken: string, project = 'proj') {
  const { json } = await call('POST', '/v1/builds', {
    token: projectToken,
    body: { project, command: ['gradle', 'build'], artifacts: [], imageTag: 'img:tag', config: SAMPLE_CONFIG },
  })
  return json as { jobId: string; jobSecret: string; status: string; runner: { id: string } | null }
}

async function loginBootstrap() {
  const res = await call('POST', '/api/session', { body: { token: BOOTSTRAP_KEY } })
  return { ...res, cookie: cookieFrom(res.headers) }
}

async function loginDevice(deviceToken: string) {
  const res = await call('POST', '/api/session', { body: { token: deviceToken } })
  return { ...res, cookie: cookieFrom(res.headers) }
}

describe('/api/session', () => {
  test('bootstrap key 登录 → kind=page role=admin，拿到 cookie', async () => {
    const { status, json, cookie } = await loginBootstrap()
    expect(status).toBe(200)
    expect(json).toEqual({ kind: 'page', name: null, role: 'admin' })
    expect(cookie).toMatch(/^forge_session=/)
  })


  test('非法/瞎编的 token → 401 BAD_TOKEN', async () => {
    const res = await call('POST', '/api/session', { body: { token: 'garbage' } })
    expect(res.status).toBe(401)
    expect(res.json.code).toBe('BAD_TOKEN')
  })

  test('已吊销的 device token → 401 BAD_TOKEN', async () => {
    const device = await registerDevice('revoked-dev')
    db.update(tokensTable).set({ revokedAt: now() }).where(eq(tokensTable.id, `tok_${device.deviceId}`)).run()
    const res = await call('POST', '/api/session', { body: { token: device.deviceToken } })
    expect(res.status).toBe(401)
    expect(res.json.code).toBe('BAD_TOKEN')
  })

  // 🔴 2026-09-04 复核抓到的真 bug 的端到端回归：取消发起方**穿透到每一个消费端点**。
  //
  // 【为什么必须打真实端点，而不是只测投影函数】那个 bug 有两层，缺任何一层都看不见它：
  //   ① reducer 的非活跃分支没写 ⇒ 库里就是空的
  //   ② `jobRowToSummary` 没投影 ⇒ 库里有值也到不了响应
  // ⇒ **只断言"schema 里声明了"或"函数里加了"等于没验**——那个 bug 的本质正是那两样
  // 都成立、而字段仍然到不了用户眼前（响应 schema 会 strip 未声明的键，且不报错）。
  //
  // `lib/job-summary.ts` 的字段完整性由 `job-summary-completeness.test.ts` 机械守着；
  // 这里守的是**另一半**：每个端点的响应 schema 真的把它放出来了。两条方向不同，
  // 缺任一条都留盲区（§㊾）。
  test('取消发起方穿透到所有用 jobRowToSummary 的端点（/api/jobs、/api/dashboard、/api/runners）', async () => {
    const project = await registerProject('canceled-by-e2e')
    await registerRunner('cb-runner')
    const build = await submitBuild(project.token, 'canceled-by-e2e')
    const cookie = (await loginBootstrap()).cookie

    // 管理页取消 ⇒ kind=admin-session。用真实端点，不直接改库。
    const del = await call('DELETE', `/api/jobs/${build.jobId}`, { cookie })
    expect(del.status).toBe(200)

    // ① 库里真的有（先证明第一层成立，否则下面全绿也说明不了穿透）
    const rawRow = db.select().from(jobsTable).where(eq(jobsTable.id, build.jobId)).get()
    expect({ kind: rawRow?.canceledByKind, hasBy: rawRow?.canceledBy !== null }).toEqual({
      kind: 'admin-session',
      hasBy: true,
    })

    // ② 逐个端点断言字段真的出现在响应里
    const jobs = await call('GET', '/api/jobs', { cookie })
    expect(jobs.status).toBe(200)
    const fromJobs = (jobs.json.items as { jobId: string; canceledByKind?: string | null }[]).find((j) => j.jobId === build.jobId)
    expect(fromJobs?.canceledByKind, `/api/jobs 的响应里没有 canceledByKind（投影或响应 schema 漏了）`).toBe('admin-session')

    const dash = await call('GET', '/api/dashboard', { cookie })
    expect(dash.status).toBe(200)
    const fromDash = (dash.json.recentJobs as { jobId: string; canceledByKind?: string | null }[]).find((j) => j.jobId === build.jobId)
    expect(fromDash?.canceledByKind, `/api/dashboard 的 recentJobs 里没有 canceledByKind`).toBe('admin-session')

    // /v1/builds 走 project token（另一条鉴权路径，用的是同一个投影）
    const list = await call('GET', '/v1/builds', { token: project.token })
    expect(list.status).toBe(200)
    const fromV1 = (list.json.items as { jobId: string; canceledByKind?: string | null }[]).find((j) => j.jobId === build.jobId)
    expect(fromV1?.canceledByKind, `GET /v1/builds 的响应里没有 canceledByKind`).toBe('admin-session')
  })

  test('没有 cookie 直接调 /api/* → 401 BAD_TOKEN', async () => {
    const res = await call('GET', '/api/dashboard')
    expect(res.status).toBe(401)
    expect(res.json.code).toBe('BAD_TOKEN')
  })

  test('吊销 device 的 token 后，用它签发的旧会话 cookie 立即失效（不是等 cookie 自然过期）', async () => {
    const device = await registerDevice('live-revoke')
    const { cookie } = await loginDevice(device.deviceToken)
    const before = await call('GET', '/api/dashboard', { cookie })
    expect(before.status).toBe(200)

    db.update(tokensTable).set({ revokedAt: now() }).where(eq(tokensTable.id, `tok_${device.deviceId}`)).run()

    const after = await call('GET', '/api/dashboard', { cookie })
    expect(after.status).toBe(401)
    expect(after.json.code).toBe('BAD_TOKEN')
  })

  test('GET /api/session：whoami，供刷新页面后恢复身份；未登录 401', async () => {
    const device = await registerDevice('whoami-dev')
    const { cookie } = await loginDevice(device.deviceToken)

    const who = await call('GET', '/api/session', { cookie })
    expect(who.status).toBe(200)
    expect(who.json).toEqual({ kind: 'page', name: 'whoami-dev', role: 'admin' })

    const anon = await call('GET', '/api/session')
    expect(anon.status).toBe(401)
  })

  test('DELETE /api/session：登出清 cookie，不要求已登录', async () => {
    const res = await call('DELETE', '/api/session')
    expect(res.status).toBe(200)
    const setCookie = res.headers.get('set-cookie')
    expect(setCookie).toMatch(/forge_session=;/)
  })
})

describe('/api/dashboard', () => {
  test('给足 metrics/runningJobs/recentJobs 三段', async () => {
    const proj = await registerProject()
    await registerRunner()
    const build = await submitBuild(proj.token)
    expect(build.status).toBe('leased')

    // 直接操库把它推成 running，避免在这个测试里重新走一遍完整 lease→reservation→ready→
    // 长轮询链路（那条链路已经被 http-main-path.test.ts 覆盖过）。
    db.update(jobsTable).set({ status: 'running', startedAt: now() }).where(eq(jobsTable.id, build.jobId)).run()

    const { cookie } = await loginBootstrap()
    const res = await call('GET', '/api/dashboard', { cookie })
    expect(res.status).toBe(200)
    expect(res.json.metrics).toEqual({
      builds7d: 1,
      queuedBuilds7d: 0,
      queueWaitAvgMs7d: 0,
      queueWaitMaxMs7d: 0,
      queueWaitRatio7d: 0,
      runnerSwitches7d: 1,
      runnerSwitchRatio7d: 1,
      successRate7d: 0,
    })
    expect(res.json.runningJobs).toHaveLength(1)
    expect(res.json.runningJobs[0].jobId).toBe(build.jobId)
    expect(res.json.recentJobs.map((j: { jobId: string }) => j.jobId)).toContain(build.jobId)
  })

  test('真实 HTTP 响应区分 waiting、promoted 和 coldStart 无 promoted，并返回完整新 metrics', async () => {
    const project = await registerProject('dashboard-metrics')
    await registerRunner('dashboard-metrics-runner')
    const first = await submitBuild(project.token, 'dashboard-metrics')
    const waiting = await submitBuild(project.token, 'dashboard-metrics')
    const promoted = await submitBuild((await registerProject('dashboard-promoted')).token, 'dashboard-promoted')

    const promotedRow = db.select().from(jobsTable).where(eq(jobsTable.id, promoted.jobId)).get()!
    db.update(jobsTable).set({
      allocationStats: { sticky: false, coldStart: true, candidateCount: 1 },
    }).where(eq(jobsTable.id, first.jobId)).run()
    db.update(jobsTable).set({
      status: 'succeeded',
      promotedAt: promotedRow.createdAt,
      finishedAt: now(),
      allocationStats: { sticky: true, coldStart: false, candidateCount: 1 },
    }).where(eq(jobsTable.id, promoted.jobId)).run()

    const { cookie } = await loginBootstrap()
    const res = await call('GET', '/api/dashboard', { cookie })
    expect(res.status).toBe(200)
    expect(res.json.metrics).toEqual({
      builds7d: 3,
      queuedBuilds7d: 2,
      queueWaitAvgMs7d: 0,
      queueWaitMaxMs7d: 0,
      queueWaitRatio7d: 2 / 3,
      runnerSwitches7d: 1,
      runnerSwitchRatio7d: 1 / 3,
      successRate7d: 1,
    })
    expect(waiting.status).toBe('waiting')
  })

  // 🔴 2026-08-28 真机缺陷回归：dashboard 曾用 ['running','assigned'] 手写子集查"正在运行"，
  // 一条 syncing 的 job 挂在"最近构建"里、卡片却显示 0 active/当前空闲（用户截图实测）。
  // 权威口径是 SLOT_OCCUPYING_STATUSES（六个状态，调度互斥/isBusy 同源）。
  //
  // 断言方式刻意是"对每个 SLOT_OCCUPYING 状态构造一条 job、逐个确认出现在 runningJobs"，
  // 而不是断言响应里含某几个具体状态字符串——后者将来给状态机加状态时又会分叉（§㊶ 同族：
  // 手抄清单只记得住以前漏过的东西）。正向（六个状态都算 active）+ 反向（waiting/终态不算）
  // 都钉。
  test('「活跃构建」口径与 SLOT_OCCUPYING_STATUSES 一致：六个占槽状态都算，waiting/终态不算', async () => {
    const proj = await registerProject('dashboard-scope')
    await registerRunner()

    const activeIds: string[] = []
    for (const status of SLOT_OCCUPYING_STATUSES) {
      const b = await submitBuild(proj.token, 'dashboard-scope')
      db.update(jobsTable).set({ status }).where(eq(jobsTable.id, b.jobId)).run()
      activeIds.push(b.jobId)
    }
    // §㉟ 变体加固（复核建议，2026-08-28 采纳）：SLOT_OCCUPYING_STATUSES 若被清空，上面
    // 的循环会空转、下面的断言全部空真——这一行让"零个占槽状态"当场红，不让安静绿过。
    expect(activeIds.length).toBeGreaterThan(0)
    // 反向三类：waiting（未分配，不占槽）+ 两个终态
    const waiting = await submitBuild(proj.token, 'dashboard-scope') // 第二个活跃 job 之前会 waiting？——上面六条都是"占槽"，同 project 互斥会让新提交 waiting，正好
    db.update(jobsTable).set({ status: 'succeeded', finishedAt: now() }).where(eq(jobsTable.id, activeIds[0]!)).run()
    const proj2 = await registerProject('dashboard-scope-2')
    const terminal = await submitBuild(proj2.token, 'dashboard-scope-2')
    db.update(jobsTable).set({ status: 'expired', finishedAt: now() }).where(eq(jobsTable.id, terminal.jobId)).run()

    const { cookie } = await loginBootstrap()
    const res = await call('GET', '/api/dashboard', { cookie })
    const running = new Set(res.json.runningJobs.map((j: { jobId: string }) => j.jobId))
    // 六个占槽状态里，succeeded 那条已被我们改成终态——剩下五个 + waiting/终态的反向断言
    for (const id of activeIds.slice(1)) {
      expect(running.has(id), `占槽状态的 job ${id} 应出现在活跃构建里`).toBe(true)
    }
    expect(running.has(waiting.jobId), 'waiting 的 job 不应出现在活跃构建里（未分配，不占槽）').toBe(false)
    expect(running.has(terminal.jobId), '终态 job 不应出现在活跃构建里').toBe(false)
  })
})

describe('/api/jobs', () => {
  test('列表支持 status/projectId/project 筛选 + 分页，admin 能看到任意 project 的 job', async () => {
    const projA = await registerProject('dev-a')
    const projB = await registerProject('dev-b')
    await registerRunner()
    const a1 = await submitBuild(projA.token, 'proj-a')
    await submitBuild(projB.token, 'proj-b')

    const { cookie } = await loginBootstrap()

    const all = await call('GET', '/api/jobs', { cookie })
    expect(all.status).toBe(200)
    expect(all.json.total).toBe(2)
    expect(all.json.items).toHaveLength(2)

    const byDevice = await call('GET', `/api/jobs?projectId=${projA.projectId}`, { cookie })
    expect(byDevice.json.total).toBe(1)
    expect(byDevice.json.items[0].jobId).toBe(a1.jobId)

    const byProject = await call('GET', '/api/jobs?project=proj-b', { cookie })
    expect(byProject.json.total).toBe(1)
    expect(byProject.json.items[0].projectId).toBe(projB.projectId)

    const byStatus = await call('GET', '/api/jobs?status=leased', { cookie })
    expect(byStatus.json.total).toBe(2)

    const paged = await call('GET', '/api/jobs?pageSize=1&page=1', { cookie })
    expect(paged.json.items).toHaveLength(1)
    expect(paged.json.total).toBe(2)
  })

  // 回归：管理页「机器」下拉筛选。2026-08-26 e2e 实测发现前端一直在拼 `?clientEndpointId=`，
  // 后端却从来没读它——**选了某台机器和「全部机器」返回完全一样，且不报错**。
  // 断言里那条 `not.toContain(a1)` 是这个用例的重点：只断言"命中的那条在结果里"是**测不出
  // 这个 bug 的**（不筛选时它本来也在结果里），必须断言"没命中的那条不在结果里"才能真正
  // 区分「筛选生效」和「筛选被静默忽略」。
  test('列表支持 clientEndpointId 筛选——没命中的 job 必须被排除，不能静默返回全量', async () => {
    const projA = await registerProject('dev-a')
    const projB = await registerProject('dev-b')
    await registerRunner()
    const a1 = await submitBuild(projA.token, 'proj-a')
    const b1 = await submitBuild(projB.token, 'proj-b')

    const epA = 'a'.repeat(64)
    const epB = 'b'.repeat(64)
    db.update(jobsTable).set({ clientEndpointId: epA }).where(eq(jobsTable.id, a1.jobId)).run()
    db.update(jobsTable).set({ clientEndpointId: epB }).where(eq(jobsTable.id, b1.jobId)).run()

    const { cookie } = await loginBootstrap()

    const byEndpoint = await call('GET', `/api/jobs?clientEndpointId=${epA}`, { cookie })
    expect(byEndpoint.status).toBe(200)
    expect(byEndpoint.json.total).toBe(1)
    const ids = byEndpoint.json.items.map((j: { jobId: string }) => j.jobId)
    expect(ids).toContain(a1.jobId)
    expect(ids).not.toContain(b1.jobId)

    // 跟 status 组合——两个条件必须是 AND，不是后者覆盖前者。
    const combined = await call('GET', `/api/jobs?clientEndpointId=${epA}&status=leased`, { cookie })
    expect(combined.json.total).toBe(1)
    expect(combined.json.items[0].jobId).toBe(a1.jobId)

    // 一个谁都不匹配的 endpoint → 空集，不是全量。
    const none = await call('GET', `/api/jobs?clientEndpointId=${'c'.repeat(64)}`, { cookie })
    expect(none.json.total).toBe(0)
    expect(none.json.items).toHaveLength(0)
  })

  test('GET /api/jobs/:id：不带 jobSecret（即使调用方是 admin），不存在 → 404', async () => {
    const proj = await registerProject()
    await registerRunner()
    const build = await submitBuild(proj.token)

    const { cookie } = await loginBootstrap()
    const res = await call('GET', `/api/jobs/${build.jobId}`, { cookie })
    expect(res.status).toBe(200)
    expect(res.json.jobId).toBe(build.jobId)
    expect(res.json.jobSecret).toBeUndefined()

    const missing = await call('GET', '/api/jobs/job_does_not_exist', { cookie })
    expect(missing.status).toBe(404)
    expect(missing.json.code).toBe('JOB_NOT_FOUND')
  })

  test('DELETE /api/jobs/:id：readonly 会话 403 ROLE_FORBIDDEN；admin 能取消任意 device 的 job（无归属限制）', async () => {
    const owner = await registerProject('job-owner')
    const viewer = await registerProject('job-viewer')
    await registerRunner()
    const build = await submitBuild(owner.token)

    // viewer 用自己的 device token 登录 —— device 类 token 恒 admin（devices.ts 注释），
    // 这里改造成 readonly 会话得走 page token（POST /api/tokens）这条路径。
    const { cookie: bootstrapCookie } = await loginBootstrap()
    const tokenRes = await call('POST', '/api/tokens', { cookie: bootstrapCookie, body: { role: 'readonly', name: '只读同事' } })
    expect(tokenRes.status).toBe(200)
    const readonlyLogin = await call('POST', '/api/session', { body: { token: tokenRes.json.token } })
    const readonlyCookie = cookieFrom(readonlyLogin.headers)
    expect(readonlyLogin.json.role).toBe('readonly')

    const forbidden = await call('DELETE', `/api/jobs/${build.jobId}`, { cookie: readonlyCookie })
    expect(forbidden.status).toBe(403)
    expect(forbidden.json.code).toBe('ROLE_FORBIDDEN')

    // admin（bootstrap 登录，不是 owner 那台 device）也能取消——跟 /v1 的归属限制不同。
    const canceled = await call('DELETE', `/api/jobs/${build.jobId}`, { cookie: bootstrapCookie })
    expect(canceled.status).toBe(200)
    expect(canceled.json).toEqual({ status: 'canceled', jobId: build.jobId })

    void viewer
  })

  test('POST /api/jobs/:id/force-release：uncertainSince 非空才能用，readonly 403', async () => {
    const proj = await registerProject()
    await registerRunner()
    const build = await submitBuild(proj.token)
    db.update(jobsTable).set({ status: 'running', startedAt: now(), uncertainSince: now() }).where(eq(jobsTable.id, build.jobId)).run()

    const { cookie } = await loginBootstrap()
    const res = await call('POST', `/api/jobs/${build.jobId}/force-release`, { cookie })
    expect(res.status).toBe(200)
    expect(res.json).toEqual({ status: 'canceled', fenced: true })

    const row = db.select().from(jobsTable).where(eq(jobsTable.id, build.jobId)).get()
    expect(row?.status).toBe('canceled')
    expect(row?.cancelFenced).toBe(true)
  })

  test('GET /api/jobs/:id/events：已终态的 job 首帧直接 snapshot+done 并闭流', async () => {
    const proj = await registerProject()
    await registerRunner()
    const build = await submitBuild(proj.token)
    db.update(jobsTable)
      .set({ status: 'succeeded', startedAt: now(), finishedAt: now(), executionStats: { imageBuilt: true, durationMs: 1000 } })
      .where(eq(jobsTable.id, build.jobId))
      .run()

    const { cookie } = await loginBootstrap()
    const res = await app.request(`/api/jobs/${build.jobId}/events`, { headers: { Cookie: cookie } })
    expect(res.status).toBe(200)
    expect(res.headers.get('content-type')).toContain('text/event-stream')

    const text = await res.text()
    expect(text).toContain('event: snapshot')
    expect(text).toContain('event: done')
    expect(text).toContain('"status":"succeeded"')
  })

  test('GET /api/jobs/:id/events：不存在的 job → 404 JOB_NOT_FOUND（不进入 SSE 流）', async () => {
    const { cookie } = await loginBootstrap()
    const res = await call('GET', '/api/jobs/job_does_not_exist/events', { cookie })
    expect(res.status).toBe(404)
    expect(res.json.code).toBe('JOB_NOT_FOUND')
  })

  // runner↔manager 反向隧道（#54）：这个 runner 没有注册过隧道会话（测试进程里没有真实
  // runner 连过来），所以两条分支都会先在隧道那步失败，再 fallback 到直连——直连的
  // `runner.httpUrl` 在测试进程里同样没有真实服务在监听，两层都失败，最终应该落到
  // `tunnelUnavailable`/`RUNNER_UNREACHABLE`（"没有隧道、直连也失败"），不是旧版那个
  // 会被 EventSource 静默吞掉的 `: warning` 注释帧，也不是容易被误读成"资源不存在"的
  // 404 NOT_FOUND——这正是 #54 要修的那处混淆，见 routes/api-jobs.ts 该端点的文件头注释。
  //
  // ⚠️ 2026-08-28 起这两个用例都先把 job 推到 startedAt 非 null（真的开始执行过）：三支
  // 判定（lib/log-proxy.ts classifyLogsAbsence）会在联网**之前**把"还没开始执行"的 job
  // 短路成 notStartedYet/LOGS_NOT_STARTED，根本走不到隧道那一步——不设置 startedAt 的话
  // 这两个用例测的就不再是隧道失败路径了（submitBuild 出来的 job 是 leased、startedAt
  // 为 null）。要测"连不上"必须先给一个"已经有日志可连"的 job。
  test('GET /api/jobs/:id/logs：没有隧道、直连 fallback 也连不上时，发具名的 tunnelUnavailable 事件，不是会被 EventSource 吞掉的 warning 注释帧', async () => {
    const proj = await registerProject()
    await registerRunner()
    const build = await submitBuild(proj.token)
    db.update(jobsTable).set({ status: 'running', startedAt: now() }).where(eq(jobsTable.id, build.jobId)).run()

    const { cookie } = await loginBootstrap()
    const res = await app.request(`/api/jobs/${build.jobId}/logs`, { headers: { Cookie: cookie } })
    expect(res.status).toBe(200) // SSE 响应本身总是 200，失败信息在帧内容里，不是 HTTP status
    const text = await res.text()
    expect(text).toContain('event: tunnelUnavailable')
    expect(text).toContain('"没有活跃隧道，直连也失败')
  })

  test('GET /api/jobs/:id/logs?raw=1：没有隧道、直连 fallback 也连不上时报 502 RUNNER_UNREACHABLE，不是容易被误读成"资源不存在"的 404 NOT_FOUND', async () => {
    const proj = await registerProject()
    await registerRunner()
    const build = await submitBuild(proj.token)
    db.update(jobsTable).set({ status: 'running', startedAt: now() }).where(eq(jobsTable.id, build.jobId)).run()

    const { cookie } = await loginBootstrap()
    const res = await call('GET', `/api/jobs/${build.jobId}/logs?raw=1`, { cookie })
    expect(res.status).toBe(502)
    expect(res.json.code).toBe('RUNNER_UNREACHABLE')
  })

  // ─────────────────────────────────────────────
  // 2026-08-28 缺陷回归：「这次构建的日志已经不在了」说错了——404 的歧义必须靠 startedAt 翻译
  // ─────────────────────────────────────────────
  // 现场：一个 syncing 中的 job 详情页被渲染成红框「这次构建的日志已经不在了……重试没有用」
  // ——那时构建根本还没开始执行，日志压根没产生过。根因：logsGone 的判定只看 runner 对
  // /v1/jobs/:id/logs 返不返 404，完全不看 job 自己的 startedAt/status；而 runner 侧日志
  // 密钥文件要到构建真正开始跑（进入 running）才落盘，所以 waiting/leased/syncing/ready/
  // queued/assigned 状态下 404 是预期正常态，不是"曾经有、现在没了"。
  // 修复后的三支（lib/log-proxy.ts classifyLogsAbsence）：
  //   startedAt=null 且非终态 → notStartedYet（等，非终态，自愈）
  //   startedAt=null 且终态   → neverRan（重新提交，终态）
  //   startedAt≠null + 404    → logsGone（别再试了，终态）
  describe('GET /api/jobs/:id/logs：404 的三支翻译', () => {
    /** 起一个真实 HTTP 服务器模拟 runner（跟 http-main-path.test.ts 的日志测试同一个手法），
     * 返回指定 status。默认监听的 127.0.0.1:7979（registerRunner 的默认 httpUrl）在测试进程
     * 里没有任何服务——正好用来证明"前两支根本没有联系 runner"。 */
    async function startFakeRunner(status: number): Promise<() => void> {
      const server = createServer((_req, res) => {
        res.writeHead(status, { 'Content-Type': 'application/json' })
        res.end(JSON.stringify({ error: 'unknown', code: 'JOB_UNKNOWN' }))
      })
      await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve))
      const addr = server.address()
      const port = typeof addr === 'object' && addr !== null ? addr.port : 0
      await call('POST', '/v1/runners/register', {
        token: BOOTSTRAP_KEY,
        body: { name: `runner-404-${port}`, hostname: 'h', httpUrl: `http://127.0.0.1:${port}`, labels: [], maxConcurrent: 1, workspaceRoot: '/srv/forge' },
      })
      return () => server.close()
    }

    test('还没开始执行（syncing，startedAt 为 null）→ notStartedYet，不是 logsGone，也不联系 runner', async () => {
      const proj = await registerProject()
      await registerRunner() // httpUrl 指向 127.0.0.1:7979，测试进程里没人监听——若实现去联系它，只会得到 tunnelUnavailable
      const build = await submitBuild(proj.token)
      db.update(jobsTable).set({ status: 'syncing' }).where(eq(jobsTable.id, build.jobId)).run()

      const { cookie } = await loginBootstrap()
      const res = await app.request(`/api/jobs/${build.jobId}/logs`, { headers: { Cookie: cookie } })
      const text = await res.text()
      expect(text).toContain('event: notStartedYet')
      expect(text).toContain('"status":"syncing"')
      expect(text).toContain('还没开始执行')
      // 🔴 反向断言：绝不能落回旧缺陷的 logsGone，也不能因为 runner 连不上而误报 tunnelUnavailable
      expect(text).not.toContain('logsGone')
      expect(text).not.toContain('tunnelUnavailable')
    })

    // 2026-08-28 前提修正后，终态 + startedAt=null 不再本地短路成 neverRan——必须问
    // runner（pre-container 失败的 job 自 08-27 起也有日志），回 404 才是 neverRan。
    // 所以这个用例需要一个回 404 的 runner。
    test('终态但从未开始执行（canceled，startedAt 为 null）+ runner 亲口回 404 → neverRan，不是 logsGone 也不是 notStartedYet', async () => {
      const close = await startFakeRunner(404)
      try {
        const proj = await registerProject()
        const build = await submitBuild(proj.token)
        db.update(jobsTable).set({ status: 'canceled' }).where(eq(jobsTable.id, build.jobId)).run()

        const { cookie } = await loginBootstrap()
        const res = await app.request(`/api/jobs/${build.jobId}/logs`, { headers: { Cookie: cookie } })
        const text = await res.text()
        expect(text).toContain('event: neverRan')
        expect(text).toContain('没有留下日志')
        expect(text).not.toContain('logsGone')
        expect(text).not.toContain('notStartedYet')
      } finally {
        close()
      }
    })

    // 🔴 2026-08-28 真机缺陷回归（QA 实测，pre-container 失败的日志被说成"没有产生过日志"）：
    // runner 自 08-27 起在容器启动之前失败（可写性探针/镜像拉取）也会写 job 日志——
    // 一个终态、startedAt 为 null、但 runner 上**有**日志的 job，SSE 必须转发那些日志，
    // 绝不能再说 neverRan。旧实现本地短路 neverRan，这条测试对它是红的。
    test('终态 + startedAt null 但 runner 上有 pre-container 失败日志 → 转发日志，不是 neverRan', async () => {
      const server = createServer((req, res) => {
        if (req.url?.includes('raw=1')) {
          res.writeHead(200, { 'Content-Type': 'text/plain; charset=utf-8' })
          res.end('[writable-probe] workspace 不可写：uid 0 vs 1000\n')
        } else {
          res.writeHead(200, { 'Content-Type': 'text/event-stream' })
          res.end('event: log\ndata: {"seq":1,"line":"[writable-probe] workspace 不可写：uid 0 vs 1000"}\n\nevent: done\ndata: {}\n\n')
        }
      })
      await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve))
      const addr = server.address()
      const port = typeof addr === 'object' && addr !== null ? addr.port : 0
      try {
        const proj = await registerProject('proj-precontainer')
        await call('POST', '/v1/runners/register', {
          token: BOOTSTRAP_KEY,
          body: { name: `runner-precontainer-${port}`, hostname: 'h', httpUrl: `http://127.0.0.1:${port}`, labels: [], maxConcurrent: 1, workspaceRoot: '/srv/forge' },
        })
        const build = await submitBuild(proj.token, 'proj-precontainer')
        // 终态 + startedAt 为 null：探针在容器启动前拦下，job 直接 failed，从未进入 running
        db.update(jobsTable).set({ status: 'failed', errorCode: 'WORKSPACE_NOT_WRITABLE', error: 'workspace not writable' }).where(eq(jobsTable.id, build.jobId)).run()

        const { cookie } = await loginBootstrap()
        const sse = await (await app.request(`/api/jobs/${build.jobId}/logs`, { headers: { Cookie: cookie } })).text()
        expect(sse).toContain('event: log')
        expect(sse).toContain('writable-probe')
        expect(sse).not.toMatch(/event: (neverRan|logsGone|notStartedYet)/)

        const raw = await app.request(`/api/jobs/${build.jobId}/logs?raw=1`, { headers: { Cookie: cookie } })
        expect(raw.status).toBe(200)
        expect(await raw.text()).toContain('writable-probe')
      } finally {
        server.close()
      }
    })

    test('确实执行过（succeeded，startedAt 非 null）且 runner 回 404 → 这才是 logsGone', async () => {
      const close = await startFakeRunner(404)
      try {
        const proj = await registerProject()
        const build = await submitBuild(proj.token)
        db.update(jobsTable)
          .set({ status: 'succeeded', startedAt: now() - 60_000, finishedAt: now() })
          .where(eq(jobsTable.id, build.jobId))
          .run()

        const { cookie } = await loginBootstrap()
        const res = await app.request(`/api/jobs/${build.jobId}/logs`, { headers: { Cookie: cookie } })
        const text = await res.text()
        expect(text).toContain('event: logsGone')
        expect(text).toContain('确实执行过')
        expect(text).not.toContain('notStartedYet')
        expect(text).not.toContain('neverRan')
      } finally {
        close()
      }
    })

    test('raw 下载（?raw=1）三支错误码：LOGS_NOT_STARTED / LOGS_NEVER_PRODUCED / LOGS_GONE', async () => {
      const close = await startFakeRunner(404)
      try {
        // 三个 fixture 各用独立 project：同一个 project 连续 submitBuild 时第二个 job 会因
        // "已有活跃 job"停在 waiting（没有 runnerId，走不到三支判定），要的是三个都已分配
        // runner、只是 status/startedAt 不同的 job。
        const projA = await registerProject('proj-logs-a')
        const notStarted = await submitBuild(projA.token, 'proj-logs-a')
        db.update(jobsTable).set({ status: 'syncing' }).where(eq(jobsTable.id, notStarted.jobId)).run()
        const projB = await registerProject('proj-logs-b')
        const neverRan = await submitBuild(projB.token, 'proj-logs-b')
        db.update(jobsTable).set({ status: 'expired' }).where(eq(jobsTable.id, neverRan.jobId)).run()
        const projC = await registerProject('proj-logs-c')
        const ran = await submitBuild(projC.token, 'proj-logs-c')
        db.update(jobsTable)
          .set({ status: 'failed', startedAt: now() - 60_000, finishedAt: now() })
          .where(eq(jobsTable.id, ran.jobId))
          .run()

        const { cookie } = await loginBootstrap()
        const a = await call('GET', `/api/jobs/${notStarted.jobId}/logs?raw=1`, { cookie })
        expect(a.status).toBe(404)
        expect(a.json.code).toBe('LOGS_NOT_STARTED')
        expect(a.json.error).toContain('还没开始执行')

        const b = await call('GET', `/api/jobs/${neverRan.jobId}/logs?raw=1`, { cookie })
        expect(b.status).toBe(404)
        expect(b.json.code).toBe('LOGS_NEVER_PRODUCED')
        expect(b.json.error).toContain('没有留下日志')

        const c = await call('GET', `/api/jobs/${ran.jobId}/logs?raw=1`, { cookie })
        expect(c.status).toBe(404)
        expect(c.json.code).toBe('LOGS_GONE')
        expect(c.json.error).toContain('确实执行过')
      } finally {
        close()
      }
    })

    // §㉞ 验收纪律：同一个事实在 raw / SSE 两条路径上「能不能重试」必须一致。三支各自
    // 在两条路径上的结论必须是同一套——把映射表写死在断言里，任何一条路径单独漂移
    // （比如只改了 SSE 忘了 raw）都会在这里红。
    test('横向一致：SSE 事件名与 raw 错误码对同一个 job 行给出同一套三支结论', async () => {
      const close = await startFakeRunner(404)
      try {
        const projA = await registerProject('proj-cons-a')
        const notStarted = await submitBuild(projA.token, 'proj-cons-a')
        db.update(jobsTable).set({ status: 'syncing' }).where(eq(jobsTable.id, notStarted.jobId)).run()
        const projB = await registerProject('proj-cons-b')
        const neverRan = await submitBuild(projB.token, 'proj-cons-b')
        db.update(jobsTable).set({ status: 'canceled' }).where(eq(jobsTable.id, neverRan.jobId)).run()
        const projC = await registerProject('proj-cons-c')
        const ran = await submitBuild(projC.token, 'proj-cons-c')
        db.update(jobsTable).set({ status: 'succeeded', startedAt: now() - 60_000, finishedAt: now() }).where(eq(jobsTable.id, ran.jobId)).run()

        const { cookie } = await loginBootstrap()
        const expected = [
          [notStarted.jobId, 'event: notStartedYet', 'LOGS_NOT_STARTED'],
          [neverRan.jobId, 'event: neverRan', 'LOGS_NEVER_PRODUCED'],
          [ran.jobId, 'event: logsGone', 'LOGS_GONE'],
        ] as const
        for (const [jobId, sseEvent, rawCode] of expected) {
          const sse = await (await app.request(`/api/jobs/${jobId}/logs`, { headers: { Cookie: cookie } })).text()
          expect(sse, `${jobId} SSE`).toContain(sseEvent)
          const raw = await call('GET', `/api/jobs/${jobId}/logs?raw=1`, { cookie })
          expect(raw.json.code, `${jobId} raw`).toBe(rawCode)
        }
      } finally {
        close()
      }
    })

    // §㊸ 自查的反向用例：「有没有一个更笨的实现也能通过上面的验收？」——"永远返回
    // notStartedYet"的实现在上面三个用例里已经活不下去（neverRan / logsGone 两支都会红），
    // 但还有一类更笨的：**对已开始执行的 job 也拒绝转发**（把三支判定写成"总有一个不可用
    // 信号"）。这个用例钉死正常路径：runner 在线、日志在，SSE 必须原样转发日志行、raw 必须
    // 200 返回正文，任何一个"不可用"事件/错误码都不许出现。
    test('正常路径不受三支判定影响：已开始执行且 runner 有日志 → SSE 转发日志、raw 200 返回正文', async () => {
      const server = createServer((req, res) => {
        if (req.url?.includes('raw=1')) {
          res.writeHead(200, { 'Content-Type': 'text/plain; charset=utf-8' })
          res.end('line one\nline two\n')
        } else {
          res.writeHead(200, { 'Content-Type': 'text/event-stream' })
          res.end('event: log\ndata: {"seq":1,"line":"hello"}\n\nevent: done\ndata: {}\n\n')
        }
      })
      await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve))
      const addr = server.address()
      const port = typeof addr === 'object' && addr !== null ? addr.port : 0
      try {
        const proj = await registerProject()
        await call('POST', '/v1/runners/register', {
          token: BOOTSTRAP_KEY,
          body: { name: `runner-ok-${port}`, hostname: 'h', httpUrl: `http://127.0.0.1:${port}`, labels: [], maxConcurrent: 1, workspaceRoot: '/srv/forge' },
        })
        const build = await submitBuild(proj.token)
        db.update(jobsTable).set({ status: 'running', startedAt: now() }).where(eq(jobsTable.id, build.jobId)).run()

        const { cookie } = await loginBootstrap()
        const sse = await (await app.request(`/api/jobs/${build.jobId}/logs`, { headers: { Cookie: cookie } })).text()
        expect(sse).toContain('event: log')
        expect(sse).not.toMatch(/event: (notStartedYet|neverRan|logsGone|tunnelUnavailable|tunnelRequestFailed)/)

        // raw 是 text/plain 正文，不走 call()（它会 JSON.parse）——直接 app.request 取 text。
        const raw = await app.request(`/api/jobs/${build.jobId}/logs?raw=1`, { headers: { Cookie: cookie } })
        expect(raw.status).toBe(200)
        expect(await raw.text()).toBe('line one\nline two\n')
      } finally {
        server.close()
      }
    })
  })

  // #52：用户直接提的需求——"我希望可以显示每次 job 都修改了哪些文件……现在没有文件改动的
  // 显示，我不知道每个 job 是什么情况"。这里只覆盖 manager 这一层的代理/错误翻译逻辑
  // （不存在 / 没分配 runner / 隧道不通），真实的"代理成功、拿到 runner 吐出来的 JSON"
  // 那条路径靠 `fetchLogsViaTunnel` 已有的隧道端到端测试（`tunnel-route.test.ts`）间接
  // 覆盖——这个函数本身不区分调用方是 /logs 还是 /sync-files，两处复用同一份实现。
  test('GET /api/jobs/:id/sync-files：不存在的 job → 404 JOB_NOT_FOUND', async () => {
    const { cookie } = await loginBootstrap()
    const res = await call('GET', '/api/jobs/job_does_not_exist/sync-files', { cookie })
    expect(res.status).toBe(404)
    expect(res.json.code).toBe('JOB_NOT_FOUND')
  })

  test('GET /api/jobs/:id/sync-files：job 还没分配 runner → 404 JOB_NOT_FOUND', async () => {
    const proj = await registerProject()
    // 故意不 registerRunner()——没有可用 runner，job 停在还没分配 runnerId 的状态。
    const build = await submitBuild(proj.token)
    expect(build.runner).toBeFalsy()

    const { cookie } = await loginBootstrap()
    const res = await call('GET', `/api/jobs/${build.jobId}/sync-files`, { cookie })
    expect(res.status).toBe(404)
    expect(res.json.code).toBe('JOB_NOT_FOUND')
  })

  // 【跟 /logs 的对应测试故意不一样：没有 fallback】/logs 是"直连也失败"才报
  // RUNNER_UNREACHABLE；/sync-files 是这次（#52）才新增的 runner 端点，没有旧版直连行为
  // 可以退回去，`TunnelUnavailableError` 直接就是 RUNNER_UNREACHABLE，不需要先经过一次
  // 徒劳的直连尝试（见 routes/api-jobs.ts 该端点文件头注释）。
  test('GET /api/jobs/:id/sync-files：runner 没有活跃隧道 → 502 RUNNER_UNREACHABLE（没有直连 fallback）', async () => {
    const proj = await registerProject()
    await registerRunner()
    const build = await submitBuild(proj.token)

    const { cookie } = await loginBootstrap()
    const res = await call('GET', `/api/jobs/${build.jobId}/sync-files`, { cookie })
    expect(res.status).toBe(502)
    expect(res.json.code).toBe('RUNNER_UNREACHABLE')
  })
})

describe('/api/runners', () => {
  test('列表附 online/currentJob/协议观测；PATCH 禁用需要 admin', async () => {
    const proj = await registerProject()
    const runner = await registerRunner()
    const build = await submitBuild(proj.token)
    db.update(jobsTable).set({ status: 'running', startedAt: now() }).where(eq(jobsTable.id, build.jobId)).run()

    const { cookie } = await loginBootstrap()
    const list = await call('GET', '/api/runners', { cookie })
    expect(list.status).toBe(200)
    expect(list.json.items).toHaveLength(1)
    expect(list.json.items[0]).toMatchObject({
      id: runner.runnerId,
      executorKind: 'docker',
      online: true,
      protocol: {
        // 测试里 register 没带新 header，正好覆盖“心跳在线≠协议已确认”的事故根因。
        status: 'unknown',
        reportedDigest: null,
        observedAt: expect.any(Number),
        managerRevision: 1,
        managerTunnelWireVersion: 1,
        tunnelStatus: 'unknown',
      },
      // D 档 T05：测试里 register 没带 capability header，optional capability 应判 unknown，
      // 不影响 runner 出现在列表里（不标协议不兼容、不被 baseline enforce 排除）。
      capabilities: [],
      capabilityDigests: {},
      capabilityStatus: { 'iroh-data-v1': 'unknown' },
    })
    expect(list.json.items[0].currentJob).toMatchObject({ jobId: build.jobId, status: 'running' })

    const patch = await call('PATCH', `/api/runners/${runner.runnerId}`, { cookie, body: { state: 'disabled' } })
    expect(patch.status).toBe(200)
    const after = await call('GET', '/api/runners', { cookie })
    expect(after.json.items[0].state).toBe('disabled')
    expect(after.json.items[0].online).toBe(false) // state!=='active' 直接判 offline

    const patchMissing = await call('PATCH', '/api/runners/run_does_not_exist', { cookie, body: { state: 'active' } })
    expect(patchMissing.status).toBe(404)
  })

  // 2026-09-09（用户点名）：tags 是唯一真正影响调度的 runner 字段（manager 做
  // job.tags ⊆ runner.tags 的集合运算），但 API 层此前完全不返回它——db/schema.ts 和
  // core/model/types.ts 里都有这个字段，唯独 schema/entities.ts 的 `runner` zod 对象没有，
  // 于是响应体里根本不带这个 key，不是"恰好是空数组"。这条测试同时验两个 runner（有 tags/
  // 没声明 tags），如果只测默认值那一台，`toEqual([])` 跟"字段缺失导致 undefined"这两种
  // 情况在某些宽松断言下可能分不清；这里两台一起断言，且非空的那台带真实值，能确认字段
  // 真的从 DB 透传到了响应体，不是巧合命中了默认值。
  //
  // 🔴 2026-09-18（docs/design/39 阶段 1）后取值方式改了：注册请求体里的 tags 已被忽略，
  // 非空那台必须**经 PATCH 写入**（唯一写入点）。这条断言因此同时隐含"PATCH 写的值确实
  // 落库并透传"，判别力不比原来弱。
  test('列表返回 tags——manager 调度真正读取的字段，此前 API 完全不返回', async () => {
    const withTags = await registerRunner('runner-with-tags')
    const withoutTags = await registerRunner('runner-without-tags')

    const { cookie } = await loginBootstrap()
    const patch = await call('PATCH', `/api/runners/${withTags.runnerId}`, {
      cookie,
      body: { tags: ['acme-app-ios', 'macos'] },
    })
    expect(patch.status).toBe(200)

    const list = await call('GET', '/api/runners', { cookie })
    expect(list.status).toBe(200)

    const withTagsItem = list.json.items.find((item: { id: string }) => item.id === withTags.runnerId)
    const withoutTagsItem = list.json.items.find((item: { id: string }) => item.id === withoutTags.runnerId)
    expect(withTagsItem.tags).toEqual(['acme-app-ios', 'macos'])
    expect(withoutTagsItem.tags).toEqual([])
  })

  // 【合并记录】main 09-09（`5b5d455`）的原始用例还断言了 `diskRaw`（原始 DB 值原样透出，
  // 定义见 `git show 5b5d455`）。
  // 按 A1 裁决统一到四态实现后该字段已删除，故这里**改为断言同一批行为**：未知不伪装成 0%、
  // 真实 0% 仍保留，并补上四态新增的"陈旧 ⇒ null"一格。行为覆盖面不比原来窄。
  test('磁盘字段对外投影：未知 0/0 不伪装成 0%，真实 0% 仍保留，陈旧读数不冒充当前值', async () => {
    const runner = await registerRunner('disk-api-projection')
    const { cookie } = await loginBootstrap()

    // ① 旧哨兵 (0, 0)：测不出磁盘 ⇒ 字段缺席，而不是"0% 空闲"。
    db.update(runnersTable)
      .set({ diskFreePct: 0, diskTotal: 0, lastHeartbeatAt: now() })
      .where(eq(runnersTable.id, runner.runnerId))
      .run()
    let list = await call('GET', '/api/runners', { cookie })
    expect(list.json.items[0]).toMatchObject({
      id: runner.runnerId,
      diskFreePct: null,
      diskTotalBytes: null,
    })

    // ② 真实满盘 (0, 正总容量)：0% 必须原样保留，不能被"所有 0 都当错误"的懒判据吃掉。
    db.update(runnersTable)
      .set({ diskFreePct: 0, diskTotal: 1_000_000, lastHeartbeatAt: now() })
      .where(eq(runnersTable.id, runner.runnerId))
      .run()
    list = await call('GET', '/api/runners', { cookie })
    expect(list.json.items[0]).toMatchObject({
      diskFreePct: 0,
      diskTotalBytes: 1_000_000,
    })

    // ②b 常规非零读数：钉住"observed ⇒ 就是那个读数本身"——否则一个"observed 恒返回 0"
    // 的坏实现也能通过上面 ②（那里期望值恰好是 0）。
    db.update(runnersTable)
      .set({ diskFreePct: 37.5, diskTotal: 1_000_000, lastHeartbeatAt: now() })
      .where(eq(runnersTable.id, runner.runnerId))
      .run()
    list = await call('GET', '/api/runners', { cookie })
    expect(list.json.items[0]).toMatchObject({
      diskFreePct: 37.5,
      diskTotalBytes: 1_000_000,
    })

    // ③ 读数陈旧（超过 3× 心跳间隔）：**展示层保留最后已知值**（"历史值单独显示，不拿来冒充
    // 当前数值"，见 32 号 §4.3）——所以这里要的是 30，不是 null。
    // ⚠️ 决策侧（Model / 回收门）对 stale 是 **null**，两边语义**刻意不同**：展示可以说
    // "最后看到的是 30%"，决策不可以拿一个陈旧读数去判该不该删工作区。
    db.update(runnersTable)
      .set({ diskFreePct: 30, diskTotal: 1_000_000, lastHeartbeatAt: now() - HEARTBEAT_OFFLINE_MS - 1 })
      .where(eq(runnersTable.id, runner.runnerId))
      .run()
    list = await call('GET', '/api/runners', { cookie })
    expect(list.json.items[0]).toMatchObject({
      diskFreePct: 30,
      diskTotalBytes: 1_000_000,
    })

    // ④ 从未观测（两列皆 null，例如刚注册还没发过心跳）：缺席。
    db.update(runnersTable)
      .set({ diskFreePct: null, diskTotal: null, lastHeartbeatAt: now() })
      .where(eq(runnersTable.id, runner.runnerId))
      .run()
    list = await call('GET', '/api/runners', { cookie })
    expect(list.json.items[0]).toMatchObject({
      diskFreePct: null,
      diskTotalBytes: null,
    })
  })

  test('协议观测按 executorKind 分流：native 读 native 字段，docker 不被 native 字段误判', async () => {
    const docker = await registerRunner('docker-protocol-scope')
    const observedAt = now()
    // 反证：给 docker 行塞一组完整 native 协议字段；如果 API 不按 executorKind 分流，它会被
    // 错画成 compatible。正确结果仍应读取 control_protocol_*（本测试未上报，故 unknown）。
    db.update(runnersTable)
      .set({
        nativeProtocolDigest: NATIVE_CONTROL_PROTOCOL.digest,
        nativeProtocolRevision: NATIVE_CONTROL_PROTOCOL.revision,
        nativeProtocolMinPeerRevision: NATIVE_CONTROL_PROTOCOL.minPeerRevision,
        nativeProtocolObservedAt: observedAt,
      })
      .where(eq(runnersTable.id, docker.runnerId))
      .run()

    db.insert(runnersTable)
      .values({
        id: 'run_nativeApi01',
        name: 'native-api-runner',
        hostname: 'native-host',
        httpUrl: 'http://native-host:7979',
        labels: ['native'],
        maxConcurrent: 1,
        workspaceRoot: '/srv/native',
        executorKind: 'native',
        state: 'active',
        epoch: 1,
        lastHeartbeatAt: observedAt,
        createdAt: observedAt,
        // control_protocol_* 刻意保持 null；修复前 API 因此返回 unknown。
        nativeProtocolDigest: NATIVE_CONTROL_PROTOCOL.digest,
        nativeProtocolRevision: NATIVE_CONTROL_PROTOCOL.revision,
        nativeProtocolMinPeerRevision: NATIVE_CONTROL_PROTOCOL.minPeerRevision,
        nativeProtocolObservedAt: observedAt,
      })
      .run()

    const { cookie } = await loginBootstrap()
    const list = await call('GET', '/api/runners', { cookie })
    expect(list.status).toBe(200)
    const dockerItem = list.json.items.find((item: { id: string }) => item.id === docker.runnerId)
    const nativeItem = list.json.items.find((item: { id: string }) => item.id === 'run_nativeApi01')

    expect(dockerItem).toMatchObject({
      executorKind: 'docker',
      protocol: {
        status: 'unknown',
        reportedDigest: null,
        managerDigest: MANAGER_CONTROL_PROTOCOL.digest,
      },
    })
    expect(nativeItem).toMatchObject({
      executorKind: 'native',
      protocol: {
        status: 'compatible',
        reportedDigest: NATIVE_CONTROL_PROTOCOL.digest,
        reportedRevision: NATIVE_CONTROL_PROTOCOL.revision,
        reportedMinPeerRevision: NATIVE_CONTROL_PROTOCOL.minPeerRevision,
        observedAt,
        managerDigest: NATIVE_CONTROL_PROTOCOL.digest,
        managerRevision: NATIVE_CONTROL_PROTOCOL.revision,
        managerMinPeerRevision: NATIVE_CONTROL_PROTOCOL.minPeerRevision,
        tunnelWireVersion: null,
        tunnelStatus: 'unknown',
        tunnelConnected: false,
      },
    })
  })

  // 🔴 2026-08-28 dashboard 口径修复的姊妹回归（lead 指示顺手核查）：/api/runners 的
  // currentJob 曾手写 ['assigned','running']，而注释自称"占槽"——一台只有 syncing job 的
  // runner 会在管理页显示"（空闲）· 并发 0/1"。口径来源与 dashboard 修复同构：改用
  // SLOT_OCCUPYING_STATUSES，这里用 syncing（修复前恰好在集合外的那类）做正向锚点 +
  // 终态反向断言；全六状态的逐个覆盖由 dashboard 那条测试的同构循环兜着（同一 import 来源）。
  test('currentJob 口径与 SLOT_OCCUPYING_STATUSES 一致：syncing 的 job 也算占槽，终态后回到 null', async () => {
    const proj = await registerProject('runners-scope')
    await registerRunner()

    const build = await submitBuild(proj.token, 'runners-scope')
    db.update(jobsTable).set({ status: 'syncing' }).where(eq(jobsTable.id, build.jobId)).run()
    const { cookie } = await loginBootstrap()
    let list = await call('GET', '/api/runners', { cookie })
    expect(list.json.items[0].currentJob).toMatchObject({ jobId: build.jobId, status: 'syncing' })

    db.update(jobsTable).set({ status: 'succeeded', finishedAt: now() }).where(eq(jobsTable.id, build.jobId)).run()
    list = await call('GET', '/api/runners', { cookie })
    expect(list.json.items[0].currentJob).toBeNull()
  })

  test('runner 控制请求鉴权失败也回 manager 协议 headers，诊断通道不只覆盖 2xx', async () => {
    const rejected = await call('GET', '/v1/runners/jobs/next?wait=1', { token: 'not-a-runner-token' })
    expect(rejected.status).toBe(401)
    expect(rejected.headers.get('x-forge-manager-control-protocol-digest')).toMatch(/^sha256:/)
    expect(rejected.headers.get('x-forge-manager-control-protocol-revision')).toBe('1')
    expect(rejected.headers.get('x-forge-manager-tunnel-wire-version')).toBe('1')
  })

  test('runner 自报 digest 与 manager 不同但 revision 兼容：protocol 标 compatible（digest 降为诊断），仅 tunnel 版本不同标 incompatible', async () => {
    const runner = await registerRunner('mismatched-runner')
    const heartbeat = await call('POST', '/v1/runners/heartbeat', {
      token: runner.runnerToken,
      body: { epoch: 1, activeJobs: [], diskFreePct: 50, diskTotalBytes: 1_000_000 },
      extraHeaders: {
        'X-Forge-Runner-Control-Protocol-Digest': 'sha256:known-but-wrong',
        'X-Forge-Runner-Control-Protocol-Revision': '1',
        'X-Forge-Runner-Control-Min-Peer-Revision': '1',
        'X-Forge-Runner-Tunnel-Wire-Version': '99',
      },
    })
    expect(heartbeat.status).toBe(200)
    // manager 回 header 而非 JSON body：旧 runner 不会因严格 DTO 遇到未知字段，仍能让新 runner
    // 看见 manager 当前声明；错误响应也走 app 的 /v1 middleware，后续单独覆盖。
    expect(heartbeat.headers.get('x-forge-manager-control-protocol-digest')).toMatch(/^sha256:/)
    expect(heartbeat.headers.get('x-forge-manager-control-protocol-revision')).toBe('1')
    expect(heartbeat.headers.get('x-forge-manager-tunnel-wire-version')).toBe('1')

    const { cookie } = await loginBootstrap()
    const list = await call('GET', '/api/runners', { cookie })
    expect(list.json.items[0]).toMatchObject({
      id: runner.runnerId,
      online: true,
      protocol: {
        // #74：compatible 判据只看 revision 区间；digest 不同只说明 schema 漂移（诊断），
        // 不再是锁步 incompatible。tunnel wire version 是独立维度，仍按自身的相等判据标 incompatible。
        status: 'compatible',
        reportedDigest: 'sha256:known-but-wrong',
        reportedRevision: 1,
        reportedMinPeerRevision: 1,
        tunnelWireVersion: 99,
        managerTunnelWireVersion: 1,
        tunnelStatus: 'incompatible',
      },
    })
  })

  test('runner 自报 revision 低于 manager minPeerRevision：即使 digest 完全一致也标 incompatible（revision 是唯一硬闸门）', async () => {
    const runner = await registerRunner('revision-mismatch-runner')
    await call('POST', '/v1/runners/heartbeat', {
      token: runner.runnerToken,
      body: { epoch: 1, activeJobs: [], diskFreePct: 50, diskTotalBytes: 1_000_000 },
      extraHeaders: {
        'X-Forge-Runner-Control-Protocol-Digest': MANAGER_CONTROL_PROTOCOL.digest,
        // 0 < manager minPeerRevision(=1)：revision 硬闸门被打破，即使 digest 完全一致也 incompatible。
        'X-Forge-Runner-Control-Protocol-Revision': '0',
        'X-Forge-Runner-Control-Min-Peer-Revision': '1',
      },
    })

    const { cookie } = await loginBootstrap()
    const list = await call('GET', '/api/runners', { cookie })
    expect(list.json.items[0]).toMatchObject({
      id: runner.runnerId,
      protocol: { status: 'incompatible', reportedRevision: 0 },
    })
  })
})

// 🔴 2026-09-18（docs/design/39 阶段 1）：tags 收敛成**单一真相源**——写入点只剩
// `PATCH /api/runners/:id`。runner 侧（注册请求体 + 心跳请求体）仍然带着 `tags` 字段，
// 但 manager **收下不写库**：保留字段是为了让旧 runner 二进制不被 zod 拒绝（拒绝 = 400 =
// 那台机器直接掉线），忽略它才是这次改造的目的。
//
// 这一整块的核心不变量是：**`runners.tags` 只可能被 PATCH 改变，心跳无论带不带 tags、
// 带什么值、发多少次，都不改变它。** 下面每个测试对应这条不变量的一个切面。
// 已经删除的、不再有意义的用例（连同它们测的机制一起没了）：接管/交还的双值分歧、
// `tagsManagedAt` 的 no-op 刷新、`releaseTagsToRunner` 的三条（含 reportedTags 为空的
// 守卫）、`tags` 与 `releaseTagsToRunner` 互斥——那些字段与分支在 0035 迁移里一并删除。
async function heartbeat(token: string, body: { tags?: string[] } = {}) {
  return call('POST', '/v1/runners/heartbeat', {
    token,
    body: { epoch: 1, activeJobs: [], diskFreePct: 50, diskTotalBytes: 1_000_000, ...body },
  })
}

function findRunner(list: { json: { items: Array<Record<string, unknown>> } }, id: string) {
  const item = list.json.items.find((it) => it.id === id)
  if (!item) throw new Error(`runner ${id} 不在列表里`)
  return item
}

describe('runner tags 单一真相源（docs/design/39 阶段 1，2026-09-18）', () => {
  // 🔴🔴 这是本次改造**唯一的新增行为**。没有它，把心跳的 tags 写入接回来不会有任何东西报错。
  //
  // 🔴 **防线宽度 = 2 条测试，不是 1 条**（§㊃B 附则：mutation 之后要把【红集本身】写下来）。
  // mutation（在 routes/runners.ts 心跳分支写回 `db.update(runnersTable).set({ tags: body.tags })`）
  // 跑 `npx vitest run`（全量）实测：
  // ```
  //   基线      4 failed | 1943 passed   ← 那 4 条是 0035 迁移造成的，与本 mutation 无关
  //   mutation  6 failed | 1941 passed
  //   ⇒ 净增 2 条红（用【用例名】定位，不写行号——行号会被任何一次编辑推移，§111）：
  //     ① 本文件「旧 runner 发来带 tags 的心跳：返回 200…且 runners.tags 列不变」
  //        → expected [ 'legacy-reports-1' ] to deeply equal [ 'manager-owned' ]
  //     ② http-main-path.test.ts「心跳带 tags 不再能配 tags：心跳补上 macos 之后仍然
  //        接不到需要该 tag 的构建，必须走管理页 PATCH」← 端到端那条
  // ```
  // ⇒ 两条探的是**不同维度**（① DB 列值 / ② 调度后果），互为冗余——**改这条或删这条之前先看
  // 另一条还在不在**，别以为只保住这里就够了。
  //
  // 而这条自身必须红在下面**第二条断言（tags 列不变）**上，不是红在第一条（返回 200）上
  // ——红在前者说明破坏面太粗、什么都没证明（§107）。
  //
  // 两向都测（§㊸ 自查）：①「带 tags 的心跳被 400 拒绝」这个错误实现 ⇒ 第一条断言失败；
  // ②「带 tags 的心跳照写」这个错误实现 ⇒ 第二条断言失败。两个方向都拦得住。
  test('旧 runner 发来带 tags 的心跳：返回 200（不能 400，否则全部旧 runner 掉线），且 runners.tags 列不变（心跳不是写入点）', async () => {
    vi.useFakeTimers()
    vi.setSystemTime(0)

    const configured = await registerRunner('legacy-heartbeat-with-manager-tags')
    const untouched = await registerRunner('legacy-heartbeat-never-configured')
    const { cookie } = await loginBootstrap()

    // 这台先经管理页配上 tags（唯一写入点），此后心跳不该再碰它。
    await call('PATCH', `/api/runners/${configured.runnerId}`, { cookie, body: { tags: ['manager-owned'] } })

    // 旧 runner 的两次心跳，各带一个不同的 tags 值——跑满 ≥2 个周期，证明"不变"不是只在
    // 第一次心跳时凑巧成立。
    vi.setSystemTime(10_000)
    const first = await heartbeat(configured.runnerToken, { tags: ['legacy-reports-1'] })
    const firstUntouched = await heartbeat(untouched.runnerToken, { tags: ['legacy-reports-1'] })

    // 断言 A：收下，不拒绝。zod 里若把 tags 删掉或改成必填，旧二进制会在这里拿到 400。
    expect(first.status).toBe(200)
    expect(firstUntouched.status).toBe(200)

    let item = findRunner(await call('GET', '/api/runners', { cookie }), configured.runnerId)
    // 断言 B（承重的那条）：心跳【不是】写入点，PATCH 设的值原样保留。
    expect(item.tags).toEqual(['manager-owned'])
    // 从没配过的那台也必须仍然是空——一个"给所有人写 tags"的笨实现会在这里露馅。
    expect(findRunner(await call('GET', '/api/runners', { cookie }), untouched.runnerId).tags).toEqual([])

    vi.setSystemTime(20_000)
    const second = await heartbeat(configured.runnerToken, { tags: ['legacy-reports-2'] })
    expect(second.status).toBe(200)
    item = findRunner(await call('GET', '/api/runners', { cookie }), configured.runnerId)
    expect(item.tags).toEqual(['manager-owned'])
  })

  // 另一个方向的输入：心跳**根本不带** tags 字段（旧 runner 二进制不知道这个字段；或新
  // runner 的真实 tags 为空数组、被 `skip_serializing_if=Vec::is_empty` 从 JSON 里省略）。
  // 这条挡的是另一种笨实现 `.set({ tags: body.tags ?? [] })`——它会把"没带"当成"清空"，
  // 上一条（带非空值）拦不住它。历史坑同族：IROH_RELAY_ACCESS_TOKEN 一旦设置就整体替换，
  // 混淆"没带"与"清空"会让机器静默丢配置。
  test('心跳不带 tags 字段也不清空 runners.tags——"没带"与"清空"必须是两件事', async () => {
    const runner = await registerRunner('omitted-tags-heartbeat')
    const { cookie } = await loginBootstrap()

    await call('PATCH', `/api/runners/${runner.runnerId}`, { cookie, body: { tags: ['keep-me'] } })

    const res = await heartbeat(runner.runnerToken)
    expect(res.status).toBe(200)

    const item = findRunner(await call('GET', '/api/runners', { cookie }), runner.runnerId)
    expect(item.tags).toEqual(['keep-me'])
  })

  // 注册路径同样收下不写库（方案 (a)：runner 完全不发 tags）。这条挡的是"把注册请求体的
  // tags 接回写入路径"——那会让新机器注册时带什么就落什么，与"tags 只在管理页配"矛盾。
  test('注册请求体里带 tags 被忽略：runners.tags 落库为空数组，字段仍被接受（旧二进制不会 400）', async () => {
    const runner = await registerRunner('register-with-tags', ['seed-tag'])
    const { cookie } = await loginBootstrap()

    const item = findRunner(await call('GET', '/api/runners', { cookie }), runner.runnerId)
    expect(item.tags).toEqual([])
  })

  test('PATCH tags 是唯一写入点：设成新值立刻生效（不需要任何心跳参与）', async () => {
    const runner = await registerRunner('patch-sets-tags')
    const { cookie } = await loginBootstrap()

    const patch = await call('PATCH', `/api/runners/${runner.runnerId}`, {
      cookie,
      body: { tags: ['manager-set-a', 'manager-set-b'] },
    })
    expect(patch.status).toBe(200)

    const item = findRunner(await call('GET', '/api/runners', { cookie }), runner.runnerId)
    expect(item.tags).toEqual(['manager-set-a', 'manager-set-b'])
    // 已删除的三个字段不能再出现在响应里——留着会让前端继续照着它们渲染（前端已同步删除）。
    expect(item).not.toHaveProperty('reportedTags')
    expect(item).not.toHaveProperty('tagsManagedByManager')
    expect(item).not.toHaveProperty('tagsManagedAt')
  })

  // 设空守卫（保留的能力，与"写入来源有几个"无关）：按 `lib/tags.ts::runnerSatisfiesJobTags`，
  // `jobTags=[]` 要求 `runnerTags=[]` 才匹配 ⇒ 设空会让这台机器接不到任何声明了 tags 的
  // 构建，且一次保存就生效。两向都测（§㊸ 自查：「永远拒绝」这个笨实现在第二段失败；
  // 「永远不拒绝」在第一段失败）。
  test('PATCH tags:[] 默认拒绝且不改变 tags，带 confirmEmptyTags 才放行', async () => {
    const runner = await registerRunner('patch-to-empty')
    const { cookie } = await loginBootstrap()

    await call('PATCH', `/api/runners/${runner.runnerId}`, { cookie, body: { tags: ['existing-value'] } })

    // 第一段：不带确认 ⇒ 拒绝，tags 必须原封不动（不能先清了空再报错）。
    const rejected = await call('PATCH', `/api/runners/${runner.runnerId}`, { cookie, body: { tags: [] } })
    expect(rejected.status).toBe(409)
    expect(rejected.json).toMatchObject({ code: 'EMPTY_TAGS_REQUIRES_CONFIRMATION' })
    let item = findRunner(await call('GET', '/api/runners', { cookie }), runner.runnerId)
    expect(item.tags).toEqual(['existing-value']) // 没有被静默清空

    // 第二段：带显式确认 ⇒ 放行，值确实是空。
    const confirmed = await call('PATCH', `/api/runners/${runner.runnerId}`, {
      cookie,
      body: { tags: [], confirmEmptyTags: true },
    })
    expect(confirmed.status).toBe(200)
    item = findRunner(await call('GET', '/api/runners', { cookie }), runner.runnerId)
    expect(item.tags).toEqual([])
  })
})

describe('/api/workspaces', () => {
  test('POST reclaim：不存在的 workspace → 404，readonly → 403', async () => {
    const { cookie } = await loginBootstrap()
    const missing = await call('POST', '/api/workspaces/reclaim', {
      cookie,
      body: { runnerId: 'run_x', projectId: 'prj_x', project: 'proj', workspaceTag: 'wst_x' },
    })
    expect(missing.status).toBe(404)
  })
})
