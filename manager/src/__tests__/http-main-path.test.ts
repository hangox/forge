// manager/src/__tests__/http-main-path.test.ts
//
// HTTP 层的集成测试：createApp() 装出的真实 Hono app，用 Hono 自带的 app.request() 直接喂
// 请求（不起真实端口），配 :memory: SQLite——跟 scripts/smoke-main-path.ts 覆盖同一条主链路，
// 但这份是 CI 里能跑、能挡回归的版本；smoke 脚本是给人手动跑、验证"真的能监听端口/收发
// JSON"的版本，两者互补，不是重复。
//
// 额外覆盖两处从文档推导、不是照抄伪代码就能写对的分支（写在 src/lib/job-rejection.ts 头部
// 的那个理由）：
//   1. 续租/ready 撞上"这次 reduce() 内部先被判过期"时，HTTP 层要把 WRONG_STATE 细分成
//      410 LEASE_EXPIRED，不能直接吐 409。
//   2. RunnerResult 对"内容不同的重复终态上报"要给 409 ALREADY_TERMINAL，对"内容相同的
//      重复上报"要幂等 200——两者都从同一个 rejected/idempotent 分支来，容易混。

import BetterSqlite3 from 'better-sqlite3'
import type Database from 'better-sqlite3'
import { createServer } from 'node:http'
import type { Hono } from 'hono'
import { afterEach, beforeEach, describe, expect, test } from 'vitest'
import { createApp } from '../app.ts'
import { closeDb, openDb, type Db } from '../db/client.ts'
import { jobs as jobsTable, projects as projectsTable, tokens as tokensTable } from '../db/schema.ts'
import { eq } from 'drizzle-orm'
import type { Config } from '../lib/config.ts'
import { hashToken } from '../lib/token.ts'
import { now } from '../lib/time.ts'
import { MANAGER_CONTROL_PROTOCOL, TUNNEL_WIRE_VERSION } from '../lib/protocol.ts'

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

async function call(method: string, path: string, opts: { token?: string; body?: unknown; extraHeaders?: Record<string, string> } = {}) {
  const headers: Record<string, string> = { ...opts.extraHeaders }
  if (opts.token) headers.Authorization = `Bearer ${opts.token}`
  if (opts.body !== undefined) headers['Content-Type'] = 'application/json'
  const res = await app.request(path, {
    method,
    headers,
    body: opts.body !== undefined ? JSON.stringify(opts.body) : undefined,
  })
  const text = await res.text()
  return { status: res.status, json: text.length > 0 ? JSON.parse(text) : null }
}

async function registerDevice(hostname = 'dev-a') {
  const token = `fgv_${hostname}`
  db.insert(tokensTable)
    .values({ id: `tok_${hostname}`, kind: 'page', role: 'admin', hash: hashToken(token), name: hostname, createdAt: now() })
    .run()
  return { deviceId: hostname, deviceToken: token }
}

// 建一个 project + project token（fixture）。身份模型改造后 build 端点用 projectAuth，
// 建 project 的 route 是 infra 步骤 5 的活、尚未落地，测试直接 insert 两行。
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

// 🔴 docs/design/39 阶段 1：tags 的唯一写入点是 `PATCH /api/runners/:id`——注册请求体与心跳
// 请求体里的 `tags` 都被 manager 收下但不写库。所以测试里"给一台 runner 配 tags"必须走这条
// 真实路径（顺带证明这条路径在 HTTP 层真的通）。`registerRunner(name, tags)` 的第二参保留，
// 但它如今只用于验证"注册时带的 tags 被忽略"，不再具备配 tags 的效果。
async function configureRunnerTags(runnerId: string, tags: string[]) {
  const login = await app.request('/api/session', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ token: BOOTSTRAP_KEY }),
  })
  const cookie = login.headers.get('set-cookie')!.split(';')[0]!
  const res = await call('PATCH', `/api/runners/${runnerId}`, { body: { tags }, extraHeaders: { Cookie: cookie } })
  expect(res.status, `配 tags 失败（PATCH /api/runners/${runnerId}）: ${JSON.stringify(res.json)}`).toBe(200)
}

const SAMPLE_CONFIG = {
  mounts: [],
  dockerArgs: {},
  env: {},
  sync: { exclude: [] },
  image: { source: 'registry' as const, image: 'img:latest' },
}

async function submitBuild(projectToken: string, project = 'proj', tags?: string[]) {
  const { json } = await call('POST', '/v1/builds', {
    token: projectToken,
    body: { project, command: ['gradle', 'build'], artifacts: [], imageTag: 'img:tag', config: { ...SAMPLE_CONFIG, tags } },
  })
  return json as {
    jobId: string
    jobSecret: string
    status: string
    runner: { id: string } | null
    // 调度可观测性（2026-08-28）：leased 响应带 allocationStats（waiting 分支没有）。
    allocationStats?: { allocationReason?: string | null; preferredRunnerId?: string | null } | null
  }
}

describe('HTTP 主链路（app.request，:memory: db）', () => {
  test('注册设备 → 注册 runner → 提交（立即分配）→ 续租 → reservation 校验 → ready → 长轮询领活 → status → result', async () => {
    const proj = await registerProject()
    const runner = await registerRunner()

    const build = await submitBuild(proj.token)
    expect(build.status).toBe('leased')
    expect(build.runner?.id).toBe(runner.runnerId)
    // 调度可观测性（2026-08-28）：leased 响应带 allocationStats——这个测试的 project 没有
    // 历史分配，reason 应为 no-history、preferredRunnerId 为 null。
    expect(build.allocationStats?.allocationReason).toBe('no-history')
    expect(build.allocationStats?.preferredRunnerId).toBeNull()

    const lease = await call('PUT', `/v1/builds/${build.jobId}/lease`, { token: proj.token })
    expect(lease.status).toBe(200)
    expect(typeof lease.json.leaseUntil).toBe('number')

    const verify = await call('POST', '/v1/reservations/verify', {
      token: runner.runnerToken,
      body: { jobId: build.jobId, jobSecret: build.jobSecret, runnerId: runner.runnerId, manifestVersion: 1, reservationId: 'rsv_1' },
    })
    expect(verify.status).toBe(200)
    expect(verify.json).toMatchObject({ ok: true, projectId: proj.projectId, project: 'proj' })

    const ready = await call('POST', `/v1/builds/${build.jobId}/ready`, {
      token: proj.token,
      body: { manifestVersion: 1, reservationId: 'rsv_1', syncStats: { mode: 'full', bytes: 1, files: 1 } },
    })
    expect(ready.status).toBe(200)
    expect(ready.json.status).toBe('queued')

    const next = await call('GET', '/v1/runners/jobs/next?wait=1', { token: runner.runnerToken })
    expect(next.status).toBe(200)
    expect(next.json.jobId).toBe(build.jobId)
    expect(next.json.reservationId).toBe('rsv_1')
    const executionId: string = next.json.executionId

    const runningStatus = await call('POST', `/v1/jobs/${build.jobId}/status`, {
      token: runner.runnerToken,
      body: { executionId, status: 'running' },
    })
    expect(runningStatus.status).toBe(200)
    expect(runningStatus.json.stale).not.toBe(true)

    const result = await call('POST', `/v1/jobs/${build.jobId}/result`, {
      token: runner.runnerToken,
      body: {
        executionId,
        status: 'succeeded',
        artifacts: [],
        error: null,
        executionStats: { imageBuilt: true, durationMs: 1000 },
      },
    })
    expect(result.status).toBe(200)
    expect(result.json.accepted).toBe(true)
  })

  test('同一 (device,project) 已有活跃 job 时，第二次提交先 waiting，不占 runner 槽', async () => {
    // 注意：waiting 的触发条件是"已有活跃 job"（manager/01），不是"没有在线 runner"——
    // 没有活跃 job 又没有可用 runner 时，Submit 直接拒绝 503 NO_RUNNER（handleSubmit 的
    // pickRunner 分支），不会落 waiting。这里先让 runner 在线、submit 第一个占住槽位，
    // 再 submit 第二个，才是 waiting 语义真正的触发路径。
    const proj = await registerProject()
    await registerRunner()

    const first = await submitBuild(proj.token)
    expect(first.status).toBe('leased')

    const second = await submitBuild(proj.token)
    expect(second.status).toBe('waiting')
    expect(second.runner).toBeNull()
  })

  test('没有活跃 job 也没有在线 runner 时，提交落 waiting（不再 503 NO_RUNNER 拒绝）', async () => {
    const proj = await registerProject()
    // 故意不注册任何 runner——pick-first 拿不到 runner 就排队，不再拒绝（身份模型改造）。
    const { status, json } = await call('POST', '/v1/builds', {
      token: proj.token,
      body: { project: 'proj', command: ['gradle', 'build'], artifacts: [], imageTag: 'img:tag', config: SAMPLE_CONFIG },
    })
    expect(status).toBe(200)
    expect(json.status).toBe('waiting')
  })

  test('enforce：在线 runner 全部协议未知/不兼容时，提交返回 503 RUNNER_PROTOCOL_INCOMPATIBLE，不伪装成 NO_RUNNER', async () => {
    const proj = await registerProject()
    await registerRunner('legacy-runner') // 注册后尚未携带 #58 headers，online 但 protocol=unknown

    const config: Config = {
      port: 0,
      dbPath: ':memory:',
      bootstrapKey: BOOTSTRAP_KEY,
      protocolCompatibility: 'enforce',
    }
    ;({ app } = createApp(db, config))

    const { status, json } = await call('POST', '/v1/builds', {
      token: proj.token,
      body: { project: 'proj', command: ['gradle', 'build'], artifacts: [], imageTag: 'img:tag', config: SAMPLE_CONFIG },
    })
    expect(status).toBe(503)
    expect(json.code).toBe('RUNNER_PROTOCOL_INCOMPATIBLE')
  })

  test('enforce：即使同工程已有活跃 job，也不创建一个永远无法调度的 waiting job', async () => {
    const proj = await registerProject()
    await registerRunner('legacy-runner')
    const first = await submitBuild(proj.token)
    expect(first.status).toBe('leased') // observe 下已有的活跃 job，模拟切换前遗留状态

    const config: Config = {
      port: 0,
      dbPath: ':memory:',
      bootstrapKey: BOOTSTRAP_KEY,
      protocolCompatibility: 'enforce',
    }
    ;({ app } = createApp(db, config))

    const second = await call('POST', '/v1/builds', {
      token: proj.token,
      body: { project: 'proj', command: ['gradle', 'build'], artifacts: [], imageTag: 'img:tag', config: SAMPLE_CONFIG },
    })
    expect(second.status).toBe(503)
    expect(second.json.code).toBe('RUNNER_PROTOCOL_INCOMPATIBLE')
  })

  test('enforce：忽略不兼容 runner，但可向 compatible runner 正常 leased', async () => {
    const proj = await registerProject()
    const oldRunner = await registerRunner('old-runner')
    const compatibleRunner = await registerRunner('compatible-runner')
    const headers = {
      'X-Forge-Runner-Control-Protocol-Digest': MANAGER_CONTROL_PROTOCOL.digest,
      'X-Forge-Runner-Control-Protocol-Revision': String(MANAGER_CONTROL_PROTOCOL.revision),
      'X-Forge-Runner-Control-Min-Peer-Revision': String(MANAGER_CONTROL_PROTOCOL.minPeerRevision),
      'X-Forge-Runner-Tunnel-Wire-Version': String(TUNNEL_WIRE_VERSION),
    }
    const heartbeat = await call('POST', '/v1/runners/heartbeat', {
      token: compatibleRunner.runnerToken,
      body: { epoch: 1, activeJobs: [], diskFreePct: 50, diskTotalBytes: 1_000_000 },
      extraHeaders: headers,
    })
    expect(heartbeat.status).toBe(200)

    const config: Config = {
      port: 0,
      dbPath: ':memory:',
      bootstrapKey: BOOTSTRAP_KEY,
      protocolCompatibility: 'enforce',
    }
    ;({ app } = createApp(db, config))

    const build = await submitBuild(proj.token)
    expect(build.status).toBe('leased')
    expect(build.runner?.id).toBe(compatibleRunner.runnerId)
    expect(build.runner?.id).not.toBe(oldRunner.runnerId)
  })

  test('#111：job 声明 relay 能力但所有在线 runner 都没报该能力 → 503 RUNNER_CAPABILITY_UNSUPPORTED，不伪装成 NO_RUNNER', async () => {
    const proj = await registerProject()
    const runner = await registerRunner('no-relay-runner')
    // 心跳让它 online，但不带 X-Forge-Runner-Capabilities header——capabilities 为空。
    await call('POST', '/v1/runners/heartbeat', {
      token: runner.runnerToken,
      body: { epoch: 1, activeJobs: [], diskFreePct: 50, diskTotalBytes: 1_000_000 },
    })

    const { status, json } = await call('POST', '/v1/builds', {
      token: proj.token,
      body: {
        project: 'proj',
        command: ['gradle', 'build'],
        artifacts: [],
        imageTag: 'img:tag',
        
        config: { ...SAMPLE_CONFIG, relay: { enabled: true, role: 'client' as const } },
      },
    })
    expect(status).toBe(503)
    expect(json.code).toBe('RUNNER_CAPABILITY_UNSUPPORTED')
  })

  test('租约已过期时 PUT lease 返回 410 LEASE_EXPIRED，不是 409 WRONG_STATE', async () => {
    const proj = await registerProject()
    await registerRunner()
    const build = await submitBuild(proj.token)
    expect(build.status).toBe('leased')

    // 直接改库把 leaseExpiresAt 拨到过去——模拟"没人在 60s 内来续租"，不依赖真实时间流逝。
    db.update(jobsTable).set({ leaseExpiresAt: Date.now() - 1000 }).where(eq(jobsTable.id, build.jobId)).run()

    const lease = await call('PUT', `/v1/builds/${build.jobId}/lease`, { token: proj.token })
    expect(lease.status).toBe(410)
    expect(lease.json.code).toBe('LEASE_EXPIRED')
  })

  test('result 上报内容不同的重复终态 → 409 ALREADY_TERMINAL；内容相同 → 幂等 200', async () => {
    const proj = await registerProject()
    const runner = await registerRunner()
    const build = await submitBuild(proj.token)
    await call('PUT', `/v1/builds/${build.jobId}/lease`, { token: proj.token })
    await call('POST', '/v1/reservations/verify', {
      token: runner.runnerToken,
      body: { jobId: build.jobId, jobSecret: build.jobSecret, runnerId: runner.runnerId, manifestVersion: 1, reservationId: 'rsv_1' },
    })
    await call('POST', `/v1/builds/${build.jobId}/ready`, {
      token: proj.token,
      body: { manifestVersion: 1, reservationId: 'rsv_1', syncStats: { mode: 'full', bytes: 1, files: 1 } },
    })
    const next = await call('GET', '/v1/runners/jobs/next?wait=1', { token: runner.runnerToken })
    const executionId: string = next.json.executionId

    // 合法迁移矩阵（reducer.ts handleRunnerResult 注释）：assigned 行没有 succeeded 这条边——
    // 容器还没启动就不可能"成功"，succeeded 只能从 running 到达，先把它推到 running。
    await call('POST', `/v1/jobs/${build.jobId}/status`, { token: runner.runnerToken, body: { executionId, status: 'running' } })

    const firstResult = {
      executionId,
      status: 'succeeded' as const,
      artifacts: [],
      error: null,
      executionStats: { imageBuilt: true, durationMs: 1000 },
    }
    const ok = await call('POST', `/v1/jobs/${build.jobId}/result`, { token: runner.runnerToken, body: firstResult })
    expect(ok.status).toBe(200)

    const sameAgain = await call('POST', `/v1/jobs/${build.jobId}/result`, { token: runner.runnerToken, body: firstResult })
    expect(sameAgain.status).toBe(200)
    expect(sameAgain.json.accepted).toBe(true)

    // resultFingerprint（core/model/reducer.ts）只取 status/error/errorCode/artifacts，
    // 刻意不含 executionStats（durationMs 这类天然会抖动的字段不该触发"内容不同"判定）——
    // 所以这里要改 fingerprint 真正覆盖的字段（artifacts）才能实测出 ALREADY_TERMINAL，
    // 只改 executionStats 会被正确判成幂等 200（已经单独验证过，见上面 sameAgain）。
    const differentContent = await call('POST', `/v1/jobs/${build.jobId}/result`, {
      token: runner.runnerToken,
      body: {
        ...firstResult,
        artifacts: [{ index: 0, name: 'x.apk', relativePath: 'x.apk', size: 1, sha256: 'b'.repeat(64) }],
      },
    })
    expect(differentContent.status).toBe(409)
    expect(differentContent.json.code).toBe('ALREADY_TERMINAL')
  })

  // 2026-08-30（m2 收尾，AS 插件 T7 依赖）：client-facing ArtifactInfo 此前只投影 basename
  // （name），CLI/插件拿不到真正的相对路径——多 APK 场景下两个模块各产出同名
  // `app-debug.apk` 时，basename 无法唯一标识产物身份。这条测试证明 GET /v1/builds/{id}
  // 的 artifacts[] 现在原样透出 runner 上报的 relativePath，且允许 name 相同、
  // relativePath 不同的两条产物同时存在（正是会撞车的那个场景）。
  test('GET /v1/builds/{id}：artifacts[].relativePath 原样透出，同名不同路径的两个产物不会被合并/覆盖', async () => {
    const proj = await registerProject()
    const runner = await registerRunner()
    const build = await submitBuild(proj.token)
    await call('PUT', `/v1/builds/${build.jobId}/lease`, { token: proj.token })
    await call('POST', '/v1/reservations/verify', {
      token: runner.runnerToken,
      body: { jobId: build.jobId, jobSecret: build.jobSecret, runnerId: runner.runnerId, manifestVersion: 1, reservationId: 'rsv_2' },
    })
    await call('POST', `/v1/builds/${build.jobId}/ready`, {
      token: proj.token,
      body: { manifestVersion: 1, reservationId: 'rsv_2', syncStats: { mode: 'full', bytes: 1, files: 1 } },
    })
    const next = await call('GET', '/v1/runners/jobs/next?wait=1', { token: runner.runnerToken })
    const executionId: string = next.json.executionId
    await call('POST', `/v1/jobs/${build.jobId}/status`, { token: runner.runnerToken, body: { executionId, status: 'running' } })

    const resultRes = await call('POST', `/v1/jobs/${build.jobId}/result`, {
      token: runner.runnerToken,
      body: {
        executionId,
        status: 'succeeded' as const,
        artifacts: [
          { index: 0, name: 'app-debug.apk', relativePath: 'flavorA/app-debug.apk', size: 1, sha256: 'a'.repeat(64) },
          { index: 1, name: 'app-debug.apk', relativePath: 'flavorB/app-debug.apk', size: 2, sha256: 'c'.repeat(64) },
        ],
        error: null,
        executionStats: { imageBuilt: true, durationMs: 1000 },
      },
    })
    expect(resultRes.status).toBe(200)

    const res = await call('GET', `/v1/builds/${build.jobId}`, { token: proj.token })
    expect(res.status).toBe(200)
    expect(res.json.artifacts).toHaveLength(2)
    expect(res.json.artifacts[0]).toMatchObject({ name: 'app-debug.apk', relativePath: 'flavorA/app-debug.apk' })
    expect(res.json.artifacts[1]).toMatchObject({ name: 'app-debug.apk', relativePath: 'flavorB/app-debug.apk' })
    // 两条 relativePath 必须不同——这才是"basename 会碰撞、relativePath 不会"这句话的实测证明。
    expect(res.json.artifacts[0].relativePath).not.toBe(res.json.artifacts[1].relativePath)
  })

  test('请求体超过全局上限 → 413 TOO_LARGE（reviewer 的失败路径审计发现：manager 原来对 body 大小完全没有限制）', async () => {
    // 造一个明显超过 MAX_REQUEST_BODY_BYTES（5 MiB）的 hostname——不需要真的模拟"artifacts
    // glob 意外匹配几十万文件"那种场景，只要证明 body-limit 中间件确实在最外层生效、
    // 请求根本进不到 zValidator/业务逻辑就已经被短路。
    const oversized = 'x'.repeat(6 * 1024 * 1024)
    const res = await call('POST', '/v1/devices/register', { token: BOOTSTRAP_KEY, body: { hostname: oversized, os: 'macos' } })
    expect(res.status).toBe(413)
    expect(res.json.code).toBe('TOO_LARGE')
  })

  // POST /v1/auth/verify —— client/runner 骨架批次回补的缺口（docs/manager/02:391）。
  // 这条端点是 runner 唯一能校验 device_token 的手段（runner 自己没有设备表），
  // crates/forge-runner 那半（DeviceAuth::verify()）已经在骨架批次实测过"manager 未实现时
  // 会硬失败"；这里反过来验证 manager 实现本身，两半合起来才是完整链路。

  // 2026-08-25 加：HTTP 数据面兜底路径（runner sync.rs/git.rs 的 ProjectAuth）鉴权靠这个口
  // 校验 client 发来的 project token——身份模型改造（457fc96）把 client 发的 Bearer token
  // 从 device token 换成了 project token，但这个端点当时漏改，一直只认 kind∈{device,page}，
  // 导致 HTTP 数据面全断（BAD_TOKEN）。撤销 inArray 里的 'project' 或响应里的 projectId 字段
  // → 这里退回 401/字段缺失。
  test('POST /v1/auth/verify：runner 校验一个有效的 project token（HTTP 数据面兜底路径）', async () => {
    const project = await registerProject()
    const runner = await registerRunner()

    const res = await call('POST', '/v1/auth/verify', { token: runner.runnerToken, body: { token: project.token } })
    expect(res.status).toBe(200)
    expect(res.json).toEqual({ kind: 'project', role: 'admin', projectId: project.projectId })
  })

  test('POST /v1/auth/verify：本身要求 runner token 鉴权，不是匿名开放', async () => {
    const device = await registerDevice()
    const res = await call('POST', '/v1/auth/verify', { body: { token: device.deviceToken } }) // 没带 token
    expect(res.status).toBe(401)
    expect(res.json.code).toBe('BAD_TOKEN')
  })

  test('POST /v1/auth/verify：一个不存在/瞎编的 token → 401 BAD_TOKEN', async () => {
    const runner = await registerRunner()
    const res = await call('POST', '/v1/auth/verify', { token: runner.runnerToken, body: { token: 'fgd_does-not-exist' } })
    expect(res.status).toBe(401)
    expect(res.json.code).toBe('BAD_TOKEN')
  })


  test('POST /v1/auth/verify：runner token 自己的 hash 命中表里一行，但 kind 不是 page/project → 401 BAD_TOKEN', async () => {
    // 这条对应 reviewer 在 Rust 侧要求的同一个性质："协议层能查到这一行"不等于"这个口该认它"。
    // runner token 真实存在于 tokens 表（kind='runner'），如果这里漏了 kind 过滤，会错误地
    // 把 runner token 当成一个合法的校验目标接受掉。
    const runner = await registerRunner()
    const res = await call('POST', '/v1/auth/verify', { token: runner.runnerToken, body: { token: runner.runnerToken } })
    expect(res.status).toBe(401)
    expect(res.json.code).toBe('BAD_TOKEN')
  })

  test('POST /v1/auth/verify：被吊销的 token（revokedAt 非空）→ 401 BAD_TOKEN', async () => {
    const device = await registerDevice('revoke-target')
    const runner = await registerRunner()
    // 直接操库吊销——manager 目前没有暴露"吊销 device token"的 endpoint（那是 /api/* 管理页
    // 的范围，不在这批），这里只是为了制造"row 存在但 revokedAt 非空"这个状态来验证过滤条件。
    db.update(tokensTable).set({ revokedAt: now() }).where(eq(tokensTable.hash, hashToken(device.deviceToken))).run()

    const res = await call('POST', '/v1/auth/verify', { token: runner.runnerToken, body: { token: device.deviceToken } })
    expect(res.status).toBe(401)
    expect(res.json.code).toBe('BAD_TOKEN')
  })

  // GET /v1/builds/{id} —— 归属校验（docs/manager/02#job-归属校验）+ jobSecret 独立第二层。
  test('GET /v1/builds/{id}：本机能看到完整 snapshot（含 jobSecret），非归属方/不存在的 id 一律 404', async () => {
    const proj = await registerProject()
    const other = await registerProject('dev-b')
    const runner = await registerRunner()
    const build = await submitBuild(proj.token)

    const own = await call('GET', `/v1/builds/${build.jobId}`, { token: proj.token })
    expect(own.status).toBe(200)
    expect(own.json).toMatchObject({
      jobId: build.jobId,
      status: 'leased',
      jobSecret: build.jobSecret,
      runner: { id: runner.runnerId },
    })

    // 非归属方：跟"不存在"报同一个码，不区分——总则的 job 归属校验。
    const notOwner = await call('GET', `/v1/builds/${build.jobId}`, { token: other.token })
    expect(notOwner.status).toBe(404)
    expect(notOwner.json.code).toBe('JOB_NOT_FOUND')
    // 归属校验挡在前面，非归属方的 404 响应体里不该出现任何 job 字段（包括 jobSecret）。
    expect(notOwner.json.jobSecret).toBeUndefined()

    const unknown = await call('GET', '/v1/builds/job_does_not_exist', { token: proj.token })
    expect(unknown.status).toBe(404)
    expect(unknown.json.code).toBe('JOB_NOT_FOUND')
  })

  test('GET /v1/builds/{id}：惰性过期——租约已过期时 GET 返回 expired 并把它落库，不是陈旧的 leased', async () => {
    const proj = await registerProject()
    await registerRunner()
    const build = await submitBuild(proj.token)
    // 同上面 LEASE_EXPIRED 那条测试的手法：直接改库把 leaseExpiresAt 拨到过去，
    // 不依赖真实时间流逝。
    db.update(jobsTable).set({ leaseExpiresAt: Date.now() - 1000 }).where(eq(jobsTable.id, build.jobId)).run()

    const res = await call('GET', `/v1/builds/${build.jobId}`, { token: proj.token })
    expect(res.status).toBe(200)
    expect(res.json.status).toBe('expired')
    expect(res.json.errorCode).toBe('LEASE_EXPIRED')
    // 【我一开始在这里断言错了，改正】runLazyChecks 的过期分支是 `{...j, status:'expired',
    // ...}`——spread 保留了 runnerId，不会清空它（这台 runner 确实是它到期前租的那台，
    // 语义上没理由抹掉）。buildSnapshot 的 zod schema 本来也要求非 waiting 状态 runner
    // 必须非空，null 反而会违反协议——runner 应该还在，只是两个队列位次不再有意义。
    expect(res.json.runner?.id).toBeDefined()
    expect(res.json.workspaceQueuePosition).toBeNull()
    expect(res.json.runnerQueuePosition).toBeNull()

    // 【这条区分"GET 只是现算了一下展示"和"GET 真的把惰性检查的结果落库了"】
    // 惰性过期必须挂在每一条会观察状态的路径上（design/03:358），且落库——否则下一次
    // 别的路径（比如列表）读到的还是过期前的旧状态。
    const row = db.select().from(jobsTable).where(eq(jobsTable.id, build.jobId)).get()
    expect(row?.status).toBe('expired')
  })

  // GET /v1/builds?limit= —— forge jobs 的数据源（docs/manager/02:247-249）。
  test('GET /v1/builds?limit=：只返回本 device 的、按 createdAt 倒序、limit 生效', async () => {
    const proj = await registerProject()
    const other = await registerProject('dev-list-b')
    await registerRunner()

    // 用不同 project 避免撞上"同一个 (device,project) 已有活跃 job 时新提交进 waiting"
    // 这条规则——这里只是想要 3 条互不相关的 job，不测排队。
    const jobIds: string[] = []
    for (let i = 0; i < 3; i++) {
      const b = await submitBuild(proj.token, `proj-list-${i}`)
      jobIds.push(b.jobId)
    }
    await submitBuild(other.token, 'proj-list-other')

    // 显式把 createdAt 拉开，不依赖测试运行速度——三次提交之间的真实间隔可能小于 1ms，
    // 系统时钟分辨率不保证严格递增，直接操库让排序结果确定性可断言。
    jobIds.forEach((id, i) => {
      db.update(jobsTable).set({ createdAt: 1_000_000 + i * 1000 }).where(eq(jobsTable.id, id)).run()
    })

    const limited = await call('GET', '/v1/builds?limit=2', { token: proj.token })
    expect(limited.status).toBe(200)
    expect(limited.json.items.map((it: { jobId: string }) => it.jobId)).toEqual([jobIds[2], jobIds[1]]) // 倒序，最新的在前
    expect(limited.json.items.every((it: { projectId: string }) => it.projectId === proj.projectId)).toBe(true)

    const defaultLimit = await call('GET', '/v1/builds', { token: proj.token })
    expect(defaultLimit.json.items).toHaveLength(3) // 默认 20，够装下这 3 条，且不包含 other 的那条

    // 非法 limit：回退默认值，不是 400——这是个宽松读端点（见 resolveLimit 的注释）。
    const badLimit = await call('GET', '/v1/builds?limit=not-a-number', { token: proj.token })
    expect(badLimit.status).toBe(200)
    expect(badLimit.json.items).toHaveLength(3)

    const negativeLimit = await call('GET', '/v1/builds?limit=-5', { token: proj.token })
    expect(negativeLimit.status).toBe(200)
    expect(negativeLimit.json.items).toHaveLength(3)
  })

  // ── 多客户端并存（2026-09-03 事故的回归测试组）─────────────────────────────────
  // 🔴 **此前全部测试都是单客户端**——没有任何一条构造过"两个不同 hostname / 不同工作目录的
  // 客户端共用同一个 project token"。而那正是事故的现场条件：project token 全项目共享、
  // `GET /v1/builds` 只按 projectId 过滤，于是列表里混着所有人的 job，用户挑错了行。
  //
  // 三条断言分别钉住：A 不带过滤时行为不变（别人的 job 仍然看得见，这是 `--all` 依赖的）；
  // B 带 workspaceTag 时只剩自己的；C 响应里真的有能区分两者的字段。
  // （第四条"CLI 渲染里真的打出来了"落在 `crates/forge-client/src/cli/jobs.rs` 的测试里
  // ——那是另一个语言/测试套件，这里测不到；这次事故的实际状态就是「API 带了、CLI 没渲染」，
  // 只测 A/B/C 会全绿而用户一个字都看不到。）
  async function submitBuildAs(
    projectToken: string,
    who: { hostname: string; workspaceTag: string; endpointId?: string },
  ) {
    const { json } = await call('POST', '/v1/builds', {
      token: projectToken,
      body: {
        project: 'proj',
        command: ['gradle', 'build'],
        artifacts: [],
        imageTag: 'img:tag',
        config: SAMPLE_CONFIG,
        submittedByHostname: who.hostname,
        workspaceTag: who.workspaceTag,
        clientEndpointId: who.endpointId ?? null,
      },
    })
    return json as { jobId: string }
  }

  test('多客户端：两个 hostname/workspaceTag 不同的客户端共用一个 project token，各自提交一个 job', async () => {
    const proj = await registerProject()
    await registerRunner()

    // 事故当天的真实形状：同 project、command 逐字相同、只差几十秒，靠 hostname/workspaceTag
    // 才能区分。两个 endpointId 也故意设成同一个——实测里它们真的相同（一次 pull 会把这一列
    // 改写成拉取方的值），所以它不能用来区分归属。
    const mine = await submitBuildAs(proj.token, {
      hostname: 'mac-host-01.local',
      workspaceTag: 'wst_2adbf0d8fc27',
      endpointId: 'a'.repeat(64),
    })
    const theirs = await submitBuildAs(proj.token, {
      hostname: 'dev-workstation-01.local',
      workspaceTag: 'wst_3132fceed98b',
      endpointId: 'a'.repeat(64),
    })

    // ── A：不带过滤 ⇒ 两条都在（现有行为不变，`forge jobs --all` 依赖这个）
    const all = await call('GET', '/v1/builds', { token: proj.token })
    expect(all.status).toBe(200)
    const allIds = all.json.items.map((it: { jobId: string }) => it.jobId)
    expect(allIds).toContain(mine.jobId)
    expect(allIds).toContain(theirs.jobId)

    // ── B：带 workspaceTag ⇒ 只剩对应那条
    const filtered = await call('GET', '/v1/builds?workspaceTag=wst_2adbf0d8fc27', { token: proj.token })
    expect(filtered.status).toBe(200)
    expect(filtered.json.items.map((it: { jobId: string }) => it.jobId)).toEqual([mine.jobId])

    // 反向也验一次：换成对方的 tag 就只剩对方那条。只验一边的话，"永远返回第一条"这种
    // 笨实现也能过（§㊸：先问「有没有一个更笨的实现也能通过我这条验收」）。
    const theirFiltered = await call('GET', '/v1/builds?workspaceTag=wst_3132fceed98b', { token: proj.token })
    expect(theirFiltered.json.items.map((it: { jobId: string }) => it.jobId)).toEqual([theirs.jobId])

    // 不存在的 tag ⇒ 空数组 + 200（不是 404，也不是"退回全部"——后者会静默把别人的 job
    // 当成自己的返回，正是这次事故的形状）。
    const none = await call('GET', '/v1/builds?workspaceTag=wst_doesnotexist', { token: proj.token })
    expect(none.status).toBe(200)
    expect(none.json.items).toEqual([])

    // ── C：响应里存在能区分两者的字段
    const byId = new Map(all.json.items.map((it: { jobId: string }) => [it.jobId, it]))
    const mineRow = byId.get(mine.jobId) as { submittedByHostname: string; workspaceTag: string; clientEndpointId: string }
    const theirsRow = byId.get(theirs.jobId) as { submittedByHostname: string; workspaceTag: string; clientEndpointId: string }
    expect(mineRow.workspaceTag).toBe('wst_2adbf0d8fc27')
    expect(theirsRow.workspaceTag).toBe('wst_3132fceed98b')
    expect(mineRow.submittedByHostname).toBe('mac-host-01.local')
    expect(theirsRow.submittedByHostname).toBe('dev-workstation-01.local')
    // 🔴 而 clientEndpointId **区分不了**——这条断言是防止以后有人拿它当归属依据：
    // 它会被任何一次 pull 改写成拉取方的值，事故当天两个 job 的这一列就是相同的。
    expect(mineRow.clientEndpointId).toBe(theirsRow.clientEndpointId)

    // projectTotal 不受过滤影响 ⇒ CLI 才能说「仅显示本工作目录的 1 条；--all 查看全部 2 条」。
    // 没有它，用户在另一个 worktree 里看到列表变短会以为数据丢了。
    expect(filtered.json.projectTotal).toBe(2)
    expect(all.json.projectTotal).toBe(2)
  })

  // 迁移 0016（2026-09-04）：`submittedByEndpointId` 的 **INSERT 侧**契约。
  //
  // 【为什么单独一条，不并进上面那个用例】上面那条刻意让两个客户端**自报同一个** endpointId
  // ——那是事故当天的真实形状（一次 pull 会把 clientEndpointId 改写成拉取方的值，所以两行
  // 相同）。要证明新列**能区分机器**，必须让两边自报不同的值，否则"能区分"和"两边恰好一样"
  // 无法分辨（§㊸：有没有一个更笨的实现也能通过？——把两列都写成常量的实现能通过前一条）。
  //
  // 【它跟 network-capabilities.test.ts 那条的分工】那条测**改写侧**（capability 签发不许碰
  // 它）；这条测**写入侧**（提交时必须真的落下来，而且落的是各自的值）。少任何一半，
  // "这一列永远是 null" 这个实现都能通过剩下那一半。
  test('多客户端：submittedByEndpointId 在提交时写入，且能区分不同机器（迁移 0016）', async () => {
    const proj = await registerProject()
    await registerRunner()

    const machineA = 'a'.repeat(64)
    const machineB = 'b'.repeat(64)
    const mine = await submitBuildAs(proj.token, {
      hostname: 'mac-host-01.local',
      workspaceTag: 'wst_2adbf0d8fc27',
      endpointId: machineA,
    })
    const theirs = await submitBuildAs(proj.token, {
      hostname: 'dev-workstation-01.local',
      workspaceTag: 'wst_3132fceed98b',
      endpointId: machineB,
    })

    const all = await call('GET', '/v1/builds', { token: proj.token })
    expect(all.status).toBe(200)
    const byId = new Map(all.json.items.map((it: { jobId: string }) => [it.jobId, it]))
    const mineRow = byId.get(mine.jobId) as { submittedByEndpointId: string; clientEndpointId: string }
    const theirsRow = byId.get(theirs.jobId) as { submittedByEndpointId: string; clientEndpointId: string }

    // 原始事实并排断言（不是只断言"两者不等"——那样一个"写反了"的实现也能通过）。
    expect({ mine: mineRow.submittedByEndpointId, theirs: theirsRow.submittedByEndpointId }).toEqual({
      mine: machineA,
      theirs: machineB,
    })
    // 提交这一刻两列同值——它们**之后**才分叉（capability 签发只改 clientEndpointId）。
    // 把这条写下来，是为了让"分叉"成为一个有意的契约，而不是大家默认的事实。
    expect(mineRow.clientEndpointId).toBe(machineA)
    expect(theirsRow.clientEndpointId).toBe(machineB)
  })

  // 迁移 0032（2026-09-16）：**客户端环境诊断六列**的 INSERT 侧契约。
  //
  // 【为什么直接读库行，而不是读 API 响应】这六列是**详情页**的字段，列表投影
  // （`lib/job-summary.ts`）刻意没有它们；详情页那条投影（`lib/build-snapshot.ts`）的透传是
  // 另一条独立的改动。这条测试要钉的是**提交这一刻有没有真的写进库**——那是这一侧唯一的
  // 契约，读库行是最直接的观测点，也不会因为另一条改动还没落地而红。
  //
  // 【两个提交刻意一有一无】：
  //   ① 新 client：六个字段全带；
  //   ② 旧 client：一个都不带（旧版本 CLI 的真实请求体）。
  // 只测 ① 的话，一个"永远写 NULL"的实现也能通过；只测 ② 的话，一个"永远写死值"的实现也能
  // 通过（§㊸：有没有一个更笨的实现也能通过我这条验收）。
  test('客户端环境诊断六列：提交时原样入库，旧 client 不传则全为 NULL（迁移 0032）', async () => {
    const proj = await registerProject()
    await registerRunner()

    const full = await call('POST', '/v1/builds', {
      token: proj.token,
      body: {
        project: 'proj',
        command: ['gradle', 'build'],
        artifacts: [],
        imageTag: 'img:tag',
        config: SAMPLE_CONFIG,
        clientVersion: 'v0.14.1-3-gabc1234',
        clientPlatform: 'macos-arm64',
        clientOsVersion: 'macOS 14.5 (23F79)',
        // 完整 40 位 sha（协议里存全量，截断是展示端的事）。
        clientGitCommit: '3fc1f217c14a'.padEnd(40, '0'),
        // 🔴 这次最容易写错的取值：`false`。写 `|| null` 而不是 `?? null` 的实现会把它变成
        // NULL ⇒ 详情页上"代码干净"与"没测出来"就再也分不开了。
        clientGitDirty: false,
        clientInvokedVia: 'cli',
      },
    })
    // 旧 client：请求体里一个诊断字段都没有（这是它跟新 client 的唯一差别）。
    const legacy = await call('POST', '/v1/builds', {
      token: proj.token,
      body: { project: 'proj', command: ['gradle', 'build'], artifacts: [], imageTag: 'img:tag', config: SAMPLE_CONFIG },
    })
    expect([full.status, legacy.status]).toEqual([200, 200])

    const rowOf = (jobId: string) => db.select().from(jobsTable).where(eq(jobsTable.id, jobId)).get()!
    const fullRow = rowOf(full.json.jobId)
    const legacyRow = rowOf(legacy.json.jobId)

    // 原始事实并排打出来（探针坏了才看得出来）。
    console.log('新 client 落库的六列:', {
      clientVersion: fullRow.clientVersion,
      clientPlatform: fullRow.clientPlatform,
      clientOsVersion: fullRow.clientOsVersion,
      clientGitCommit: fullRow.clientGitCommit,
      clientGitDirty: fullRow.clientGitDirty,
      clientInvokedVia: fullRow.clientInvokedVia,
    })
    expect({
      clientVersion: fullRow.clientVersion,
      clientPlatform: fullRow.clientPlatform,
      clientOsVersion: fullRow.clientOsVersion,
      clientGitCommit: fullRow.clientGitCommit,
      clientGitDirty: fullRow.clientGitDirty,
      clientInvokedVia: fullRow.clientInvokedVia,
    }).toEqual({
      clientVersion: 'v0.14.1-3-gabc1234',
      clientPlatform: 'macos-arm64',
      clientOsVersion: 'macOS 14.5 (23F79)',
      clientGitCommit: '3fc1f217c14a'.padEnd(40, '0'),
      clientGitDirty: false,
      clientInvokedVia: 'cli',
    })
    // 🔴 `false` 必须落成 `false`，不能是 null：这两者在详情页上是「干净」与「未记录」——
    // 两句不同的话。`toBe(false)` 对 `null`/`undefined` 都会失败，正是这里要的判别力。
    expect(fullRow.clientGitDirty).toBe(false)

    // 旧 client 一个字段都没传 ⇒ 六列全 NULL（**是"没记录"，不是"客户端说自己没有版本号"**）。
    expect({
      clientVersion: legacyRow.clientVersion,
      clientPlatform: legacyRow.clientPlatform,
      clientOsVersion: legacyRow.clientOsVersion,
      clientGitCommit: legacyRow.clientGitCommit,
      clientGitDirty: legacyRow.clientGitDirty,
      clientInvokedVia: legacyRow.clientInvokedVia,
    }).toEqual({
      clientVersion: null,
      clientPlatform: null,
      clientOsVersion: null,
      clientGitCommit: null,
      clientGitDirty: null,
      clientInvokedVia: null,
    })
  })

  // ── GET /v1/builds 的**机器维度**过滤（2026-09-04，A1：`?submittedByEndpointId=`）───────
  //
  // 🔴 **这一组每条断言都是按"有没有一个更笨的实现也能通过"设计的**（§㊸）。上一轮线上独立
  // 验收实测：forge-ci-smoke 最近 20 条**恰好全是同一台机器**提交的 ⇒ "返回的都是我的机器"
  // 这一条对「列全项目」「只按 workspaceTag 筛」「取回来再本地筛」三个笨实现**同样成立**。
  // 所以样本里刻意放了「同目录、别的机器的新 job」和「同机器、别的目录的新 job」两类
  // 反例，每格注明它区分掉的是哪个错误实现。
  const EP_A = 'a'.repeat(64)
  const EP_B = 'b'.repeat(64)
  const TAG_MINE = 'wst_2adbf0d8fc27'
  const TAG_OTHER = 'wst_3132fceed98b'
  const idsOf = (json: { items: { jobId: string }[] }) => json.items.map((it) => it.jobId).sort()

  /**
   * 五个样本：
   * - `mineNew`         机器 A + 我的目录（新 job，有 endpoint 归属）
   * - `otherNewSameTag` **机器 B** + 我的目录 ← 区分"只按目录筛"
   * - `otherNewOtherTag` 机器 B + 别的目录
   * - `histMineTag`     endpoint 为 **NULL** + 我的目录 ← 区分"历史行整批丢弃"
   * - `histOtherTag`    endpoint 为 NULL + 别的目录     ← 区分"退化只看 ep IS NULL"
   */
  async function seedMachineFilterSamples(projectToken: string) {
    const mineNew = await submitBuildAs(projectToken, { hostname: 'mbp.local', workspaceTag: TAG_MINE, endpointId: EP_A })
    const otherNewSameTag = await submitBuildAs(projectToken, { hostname: 'mini.local', workspaceTag: TAG_MINE, endpointId: EP_B })
    const otherNewOtherTag = await submitBuildAs(projectToken, { hostname: 'mini.local', workspaceTag: TAG_OTHER, endpointId: EP_B })
    const histMineTag = await submitBuildAs(projectToken, { hostname: 'mbp.local', workspaceTag: TAG_MINE })
    const histOtherTag = await submitBuildAs(projectToken, { hostname: 'other.local', workspaceTag: TAG_OTHER })
    return { mineNew, otherNewSameTag, otherNewOtherTag, histMineTag, histOtherTag }
  }

  test('GET /v1/builds?submittedByEndpointId=+workspaceTag=：新 job 按机器、历史 NULL 行退化回目录，同目录的别的机器被排除', async () => {
    const proj = await registerProject()
    await registerRunner()
    const s = await seedMachineFilterSamples(proj.token)

    // ── 机器 A 问「我这一台机的、在这个目录的」：① 新 job 命中 ③ 历史行按目录退化命中
    const asA = await call('GET', `/v1/builds?submittedByEndpointId=${EP_A}&workspaceTag=${TAG_MINE}`, { token: proj.token })
    expect(asA.status).toBe(200)
    expect(idsOf(asA.json)).toEqual([s.mineNew.jobId, s.histMineTag.jobId].sort())
    // 🔴 ② 同目录、**别的机器**的新 job 必须在外面。上一轮线上实测的行为（只按 workspaceTag
    // 筛）会把这条算进来，于是它能通过上面那格却过不了这一格——这条就是为它准备的。
    expect(idsOf(asA.json)).not.toContain(s.otherNewSameTag.jobId)
    // 🔴 别的目录的历史行也不能靠"ep IS NULL"就混进来（区分"退化条件漏掉 workspaceTag"的写法）。
    expect(idsOf(asA.json)).not.toContain(s.histOtherTag.jobId)

    // ── 机器 B 问同一个目录：**B 的全部新 job（含它在别的目录的那条）+ 该目录的历史行**。
    // 🔴 机器分支不受 workspaceTag 约束——两个参数**不是取交集**：tag 唯一的用途是把
    // `submitted_by_endpoint_id IS NULL` 的历史行捞回来。这正是需求要的行为（同一台机器
    // 换个 worktree 不看不见自己上周的构建），但反直觉，所以写成断言而不是留给注释。
    // 另外：历史行只按目录认领 ⇒ 同目录的**另一台机器**也认领得到——这是"退化"的既定代价，
    // 写在这里防止下一个人把它"修"成按 hostname 猜机器（那才是造伪归属）。
    const asB = await call('GET', `/v1/builds?submittedByEndpointId=${EP_B}&workspaceTag=${TAG_MINE}`, { token: proj.token })
    expect(idsOf(asB.json)).toEqual([s.otherNewSameTag.jobId, s.otherNewOtherTag.jobId, s.histMineTag.jobId].sort())

    // ── 机器 A 问**别的目录**：仍然拿到自己在任何目录的新 job（机器分支不带 tag），
    // 加上那个目录的历史行。⇒ 两参数**不是交集**，tag 只负责捞 `ep IS NULL` 的历史行
    // （team-lead 2026-09-04 定 B：语义就是 spec 那条 OR）。这条断言故意写成"看起来违反
    // 直觉"的样子，是为了让下一个人改交集实现时必炸——交集版本会把 mineNew 漏掉。
    const asAOtherTag = await call('GET', `/v1/builds?submittedByEndpointId=${EP_A}&workspaceTag=${TAG_OTHER}`, { token: proj.token })
    expect(idsOf(asAOtherTag.json)).toEqual([s.mineNew.jobId, s.histOtherTag.jobId].sort())

    // ── 两个参数都传空串 = 不过滤（照抄 workspaceTag 的宽松约定，不做 400）
    const emptyBoth = await call('GET', '/v1/builds?submittedByEndpointId=&workspaceTag=', { token: proj.token })
    expect(emptyBoth.status).toBe(200)
    expect(idsOf(emptyBoth.json)).toHaveLength(5)
  })

  test('GET /v1/builds 单参数：只给 workspaceTag 时行为与加机器维度之前逐字相同（向后兼容），只给 endpoint 时按机器', async () => {
    const proj = await registerProject()
    await registerRunner()
    const s = await seedMachineFilterSamples(proj.token)

    // 只给 workspaceTag ⇒ 就是上一轮线上实测的那个集合（同目录全部，不管哪台机器）。
    // 这条是**向后兼容守卫**：新参数不能把老调用方的结果改掉。
    const byTag = await call('GET', `/v1/builds?workspaceTag=${TAG_MINE}`, { token: proj.token })
    expect(idsOf(byTag.json)).toEqual([s.mineNew.jobId, s.otherNewSameTag.jobId, s.histMineTag.jobId].sort())

    // 只给 endpoint ⇒ 真·按机器，历史 NULL 行一条都不算（没有目录可退化）。
    const byEpA = await call('GET', `/v1/builds?submittedByEndpointId=${EP_A}`, { token: proj.token })
    expect(idsOf(byEpA.json)).toEqual([s.mineNew.jobId])
    const byEpB = await call('GET', `/v1/builds?submittedByEndpointId=${EP_B}`, { token: proj.token })
    expect(idsOf(byEpB.json)).toEqual([s.otherNewSameTag.jobId, s.otherNewOtherTag.jobId].sort())

    // 一个都不给 = 全项目（`forge jobs --all` 依赖的语义，没动）
    const all = await call('GET', '/v1/builds', { token: proj.token })
    expect(idsOf(all.json)).toHaveLength(5)

    // projectTotal 不受任何过滤影响 ⇒ CLI 还能写「仅显示 N 条；全项目共 M 条」。
    expect(byTag.json.projectTotal).toBe(5)
    expect(byEpA.json.projectTotal).toBe(5)
    // 原始事实：历史行这一列确实是 NULL（退化分支判的东西就在这儿）
    const histRow = all.json.items.find((it: { jobId: string }) => it.jobId === s.histMineTag.jobId) as {
      submittedByEndpointId: string | null
      workspaceTag: string
    }
    expect({ ep: histRow.submittedByEndpointId, tag: histRow.workspaceTag }).toEqual({ ep: null, tag: TAG_MINE })
  })

  test('GET /v1/builds?submittedByEndpointId=：过滤在 SQL 的 WHERE 里做——limit 之前的窗口没有我的 job 时仍要返回它', async () => {
    const proj = await registerProject()
    await registerRunner()
    const mine = await submitBuildAs(proj.token, { hostname: 'mbp.local', workspaceTag: TAG_MINE, endpointId: EP_A })
    const others = []
    for (let i = 0; i < 3; i++) {
      others.push(await submitBuildAs(proj.token, { hostname: 'mini.local', workspaceTag: TAG_OTHER, endpointId: EP_B }))
    }
    // 把 createdAt 拉开：mine 刻意做成**最旧**的一条，且比 limit(2) 的窗口更旧。
    // 「先取前 2 条回来再本地筛」这个实现因此返回**空**，而 SQL 侧过滤返回 mine——
    // 这正是 builds.ts 上面注释要求必须在 WHERE 里过滤的原因（用户会把空读成"我没构建过"）。
    db.update(jobsTable).set({ createdAt: 1_000_000 }).where(eq(jobsTable.id, mine.jobId)).run()
    others.forEach((o, i) => {
      db.update(jobsTable).set({ createdAt: 2_000_000 + i * 1000 }).where(eq(jobsTable.id, o.jobId)).run()
    })

    const res = await call('GET', `/v1/builds?submittedByEndpointId=${EP_A}&limit=2`, { token: proj.token })
    expect(res.status).toBe(200)
    expect(idsOf(res.json)).toEqual([mine.jobId]) // 空数组 = 实现退成了"拿回来再筛"
  })

  test('GET /v1/builds?submittedByEndpointId=：退化分支仍在 projectId 之内，不把他租户同 tag 的 job 发出去', async () => {
    const projA = await registerProject('proj-machine-a')
    const projB = await registerProject('proj-machine-b')
    await registerRunner()
    // 同一个 endpoint、同一个 workspaceTag，但分属两个 project（tag 只是路径哈希，跨租户
    // 撞值是可造的）。B 侧那条 job 必须**只**出现在 B 的响应里。
    const inB = await submitBuildAs(projB.token, { hostname: 'mbp.local', workspaceTag: TAG_MINE, endpointId: EP_A })

    const asA = await call('GET', `/v1/builds?submittedByEndpointId=${EP_A}&workspaceTag=${TAG_MINE}`, { token: projA.token })
    expect(asA.json.items).toEqual([])
    // 并排放一条"同一条查询在 B 的 token 下有结果"——少了这条，上面的空数组可能只是因为
    // 参数名写错，什么也证明不了（§⊟：探针在错误的目标上也会给出正常格式的输出）。
    const asB = await call('GET', `/v1/builds?submittedByEndpointId=${EP_A}&workspaceTag=${TAG_MINE}`, { token: projB.token })
    expect(idsOf(asB.json)).toEqual([inB.jobId])
  })

  test('waiting 响应的位次：只数自己 projectId 的排队 job——同名已归档项目的不算，自己项目的照算（A2 接线）', async () => {
    // 复现"归档 → 同名重建"后的库形状（0017 之后 `projects_name` 唯一索引只约束
    // state='active' 的行）：两行 projects 同名不同 id。projectAuth 是按 token 行解
    // projectId 的（权威、不按名字查），所以这条走的是真实鉴权路径，不是绕过。
    const archivedId = 'prj_a2_archived'
    db.insert(projectsTable).values({ id: archivedId, name: 'a2-shared', state: 'archived', createdAt: now() }).run()
    const archivedToken = 'fgp_a2_archived'
    db.insert(tokensTable)
      .values({ id: 'tok_a2_archived', kind: 'project', role: 'admin', hash: hashToken(archivedToken), projectId: archivedId, createdAt: now() })
      .run()

    // 归档租户先排 2 条 waiting（createdAt 显式设成过去，不靠测试运行速度）。
    for (const [i, t] of [await submitBuild(archivedToken, 'a2-shared'), await submitBuild(archivedToken, 'a2-shared')].entries()) {
      db.update(jobsTable).set({ createdAt: 1_000_000 + i * 1000 }).where(eq(jobsTable.id, t.jobId)).run()
    }

    // 新项目（同名、另一个 projectId）先排 2 条自己的 waiting —— 🔴 这一半是让"参数传反"的
    // 写法露出来用的：`workspaceQueuePosition(db, body.project, projectId, …)` 两个实参都是
    // string，typecheck 抓不到，但它会把两列对调成查不到任何行 ⇒ 位次 0。只有"自己的也算"
    // 这一半能把这个缺陷从静默变成红。（第一版我只放了归档租户的 2 条，实测这个变异**通过**了
    // ——44 条全绿；补上自己这 2 条后同一个变异转红。）
    const fresh = await registerProject('a2-shared')
    for (const [i, t] of [await submitBuild(fresh.token, 'a2-shared'), await submitBuild(fresh.token, 'a2-shared')].entries()) {
      db.update(jobsTable).set({ createdAt: 1_100_000 + i * 1000 }).where(eq(jobsTable.id, t.jobId)).run()
    }

    const res = await call('POST', '/v1/builds', {
      token: fresh.token,
      body: { project: 'a2-shared', command: ['gradle', 'build'], artifacts: [], imageTag: 'img:tag', config: SAMPLE_CONFIG },
    })
    expect(res.status).toBe(200)
    expect(res.json.status).toBe('waiting')
    // 三种实现给出的三个数并排列出来，谁在骗人一眼可见：
    //   正确 (projectId ∧ project) = 2；只按名字 = 4（把归档租户算进来）；参数传反 = 0（谁的都没算）。
    expect({
      实测位次: res.json.workspaceQueuePosition,
      只按名字会得到的值: 4,
      'projectId 与名字传反会得到的值': 0,
    }).toEqual({ 实测位次: 2, 只按名字会得到的值: 4, 'projectId 与名字传反会得到的值': 0 })
  })

  test('GET /v1/builds?limit=：超过上限（100）会被截断，不报错', async () => {
    const proj = await registerProject()
    const res = await call('GET', '/v1/builds?limit=999999', { token: proj.token })
    expect(res.status).toBe(200) // 没有任何 job 也是 200 + 空数组，这里只验证大 limit 不触发报错
    expect(res.json.items).toEqual([])
  })

  test('DELETE /v1/builds/{id}：无 runner 在执行的状态（leased）直接置 canceled，重复 DELETE 幂等 200', async () => {
    const proj = await registerProject()
    await registerRunner()
    const build = await submitBuild(proj.token)
    expect(build.status).toBe('leased') // 刚 leased，还没进 assigned/running——docs 表里"无 runner 在执行"那一类

    const first = await call('DELETE', `/v1/builds/${build.jobId}`, { token: proj.token })
    expect(first.status).toBe(200)
    expect(first.json).toEqual({ status: 'canceled', jobId: build.jobId })

    const row = db.select().from(jobsTable).where(eq(jobsTable.id, build.jobId)).get()
    expect(row?.status).toBe('canceled')

    // 重复 DELETE 同一个已 canceled 的 job：docs 明确要求幂等友好，200 而不是 409。
    const second = await call('DELETE', `/v1/builds/${build.jobId}`, { token: proj.token })
    expect(second.status).toBe(200)
    expect(second.json).toEqual({ status: 'canceled', jobId: build.jobId })
  })

  test('DELETE /v1/builds/{id}：assigned/running 状态写 cancel_requested，不立刻终态；重复 DELETE 仍是 cancel_requested', async () => {
    const proj = await registerProject()
    const runner = await registerRunner()
    const build = await submitBuild(proj.token)

    await call('PUT', `/v1/builds/${build.jobId}/lease`, { token: proj.token })
    await call('POST', '/v1/reservations/verify', {
      token: runner.runnerToken,
      body: { jobId: build.jobId, jobSecret: build.jobSecret, runnerId: runner.runnerId, manifestVersion: 1, reservationId: 'rsv_1' },
    })
    await call('POST', `/v1/builds/${build.jobId}/ready`, {
      token: proj.token,
      body: { manifestVersion: 1, reservationId: 'rsv_1', syncStats: { mode: 'full', bytes: 1, files: 1 } },
    })
    const next = await call('GET', '/v1/runners/jobs/next?wait=1', { token: runner.runnerToken })
    const executionId: string = next.json.executionId
    await call('POST', `/v1/jobs/${build.jobId}/status`, { token: runner.runnerToken, body: { executionId, status: 'running' } })

    const first = await call('DELETE', `/v1/builds/${build.jobId}`, { token: proj.token })
    expect(first.status).toBe(200)
    expect(first.json).toEqual({ status: 'cancel_requested', jobId: build.jobId })

    // 【强核验，不信响应体】job 的真实状态机 status 应该仍然是 running（还没有 runner
    // 回报 result），只是 cancelRequestedAt 被写入——docs 明确"状态保持不变"，指令随下次
    // 心跳下发，不是当场终态。
    const row = db.select().from(jobsTable).where(eq(jobsTable.id, build.jobId)).get()
    expect(row?.status).toBe('running')
    // ✅ 保持 `.not.toBeNull()`、**别"统一形态"改成 toBeDefined**：上一行已断言 `row` 存在
    // （`row` 为 undefined 时 `expect(undefined).toBe('running')` 会红）。
    // ⚠️ 判据：`not.toBeNull()` 只在静态类型不含 `undefined` 时才成立；本行是靠**上一行兜住**的，
    // 不属于类型安全 —— 动上面那行时要连这里一起复核。
    expect(row?.cancelRequestedAt).not.toBeNull()

    // 重复 DELETE：handleCancel 的 idempotent 分支（accepted:true），响应仍然是
    // cancel_requested（因为 job 事实上仍不是 canceled），不是 409。
    const second = await call('DELETE', `/v1/builds/${build.jobId}`, { token: proj.token })
    expect(second.status).toBe(200)
    expect(second.json).toEqual({ status: 'cancel_requested', jobId: build.jobId })
  })

  test('DELETE /v1/builds/{id}：已在终态但不是 canceled（succeeded）→ 409 ALREADY_TERMINAL；非归属方/不存在 → 404', async () => {
    const proj = await registerProject()
    const other = await registerProject('dev-b')
    const runner = await registerRunner()
    const build = await submitBuild(proj.token)

    await call('PUT', `/v1/builds/${build.jobId}/lease`, { token: proj.token })
    await call('POST', '/v1/reservations/verify', {
      token: runner.runnerToken,
      body: { jobId: build.jobId, jobSecret: build.jobSecret, runnerId: runner.runnerId, manifestVersion: 1, reservationId: 'rsv_1' },
    })
    await call('POST', `/v1/builds/${build.jobId}/ready`, {
      token: proj.token,
      body: { manifestVersion: 1, reservationId: 'rsv_1', syncStats: { mode: 'full', bytes: 1, files: 1 } },
    })
    const next = await call('GET', '/v1/runners/jobs/next?wait=1', { token: runner.runnerToken })
    const executionId: string = next.json.executionId
    // 合法迁移矩阵（reducer.ts handleRunnerResult 注释）：assigned 行没有 succeeded 这条边，
    // 必须先推到 running——漏了这一步的话 result 会被静默拒绝、job 停在 assigned，
    // 这条测试就测不出 ALREADY_TERMINAL（会落进"还是活跃 job"的 cancel_requested 分支）。
    await call('POST', `/v1/jobs/${build.jobId}/status`, { token: runner.runnerToken, body: { executionId, status: 'running' } })
    const resultRes = await call('POST', `/v1/jobs/${build.jobId}/result`, {
      token: runner.runnerToken,
      body: { executionId, status: 'succeeded', artifacts: [], error: null, executionStats: { imageBuilt: true, durationMs: 1000 } },
    })
    expect(resultRes.status).toBe(200) // 前置条件必须先成立，不然下面的 409 断言测的是别的东西

    const terminal = await call('DELETE', `/v1/builds/${build.jobId}`, { token: proj.token })
    expect(terminal.status).toBe(409)
    expect(terminal.json.code).toBe('ALREADY_TERMINAL')

    const notOwner = await call('DELETE', `/v1/builds/${build.jobId}`, { token: other.token })
    expect(notOwner.status).toBe(404)
    expect(notOwner.json.code).toBe('JOB_NOT_FOUND')

    const unknown = await call('DELETE', '/v1/builds/job_does_not_exist', { token: proj.token })
    expect(unknown.status).toBe(404)
    expect(unknown.json.code).toBe('JOB_NOT_FOUND')
  })

  test('POST /v1/builds/{id}/force-release：uncertainSince 为空 → 409 NOT_UNCERTAIN；非归属方/不存在 → 404', async () => {
    const proj = await registerProject()
    const other = await registerProject('dev-b')
    await registerRunner()
    const build = await submitBuild(proj.token)
    expect(build.status).toBe('leased') // 刚提交，uncertainSince 天然是 null

    const notUncertain = await call('POST', `/v1/builds/${build.jobId}/force-release`, { token: proj.token })
    expect(notUncertain.status).toBe(409)
    expect(notUncertain.json.code).toBe('NOT_UNCERTAIN')

    const notOwner = await call('POST', `/v1/builds/${build.jobId}/force-release`, { token: other.token })
    expect(notOwner.status).toBe(404)
    expect(notOwner.json.code).toBe('JOB_NOT_FOUND')

    const unknown = await call('POST', '/v1/builds/job_does_not_exist/force-release', { token: proj.token })
    expect(unknown.status).toBe(404)
    expect(unknown.json.code).toBe('JOB_NOT_FOUND')
  })

  test('POST /v1/builds/{id}/force-release：uncertainSince 非空的 job → 置 canceled + cancelFenced，迟到 result 被 fence 丢弃', async () => {
    const proj = await registerProject()
    const runner = await registerRunner()
    const build = await submitBuild(proj.token)

    await call('PUT', `/v1/builds/${build.jobId}/lease`, { token: proj.token })
    await call('POST', '/v1/reservations/verify', {
      token: runner.runnerToken,
      body: { jobId: build.jobId, jobSecret: build.jobSecret, runnerId: runner.runnerId, manifestVersion: 1, reservationId: 'rsv_1' },
    })
    await call('POST', `/v1/builds/${build.jobId}/ready`, {
      token: proj.token,
      body: { manifestVersion: 1, reservationId: 'rsv_1', syncStats: { mode: 'full', bytes: 1, files: 1 } },
    })
    const next = await call('GET', '/v1/runners/jobs/next?wait=1', { token: runner.runnerToken })
    const executionId: string = next.json.executionId
    await call('POST', `/v1/jobs/${build.jobId}/status`, { token: runner.runnerToken, body: { executionId, status: 'running' } })

    // 模拟"心跳超时、状态未知"：跟 LEASE_EXPIRED 那组测试同一个手法，直接改库种状态，
    // 不依赖真实等 30 秒心跳超时。
    db.update(jobsTable).set({ uncertainSince: now() }).where(eq(jobsTable.id, build.jobId)).run()

    const res = await call('POST', `/v1/builds/${build.jobId}/force-release`, { token: proj.token })
    expect(res.status).toBe(200)
    expect(res.json).toEqual({ status: 'canceled', fenced: true })

    // 【强核验】直接读库，不信响应体：真的置了 canceled + cancelFenced，uncertainSince
    // 被清空（不是继续"未知"下去）。
    const row = db.select().from(jobsTable).where(eq(jobsTable.id, build.jobId)).get()
    expect(row?.status).toBe('canceled')
    expect(row?.cancelFenced).toBe(true)
    expect(row?.uncertainSince).toBeNull()

    // 迟到的 result 上报必须被 fence 丢弃——不能把 canceled 改回 succeeded（docs/manager/02
    // 「cancelFenced=true 之后，任何该 executionId 的 result 一律返回 {"stale":true} 并丢弃」）。
    const lateResult = await call('POST', `/v1/jobs/${build.jobId}/result`, {
      token: runner.runnerToken,
      body: { executionId, status: 'succeeded', artifacts: [], error: null, executionStats: { imageBuilt: true, durationMs: 1000 } },
    })
    expect(lateResult.json.stale).toBe(true)
    const rowAfter = db.select().from(jobsTable).where(eq(jobsTable.id, build.jobId)).get()
    expect(rowAfter?.status).toBe('canceled') // 没有被迟到的 succeeded 改回去
  })
})

describe('GET /v1/builds/:id/logs（forge logs 数据源）', () => {
  test('归属校验：非归属方/不存在的 id 一律 404 JOB_NOT_FOUND，不泄露 jobId 存在性', async () => {
    const proj = await registerProject()
    const other = await registerProject('dev-logs-b')
    await registerRunner()
    const build = await submitBuild(proj.token)
    expect(build.runner?.id).toBeDefined()

    // 非归属方：跟"不存在"报同一个码，不区分——总则的 job 归属校验，防"任何 project token
    // 都能读别人构建日志"这个真实越权缺口。
    const notOwner = await call('GET', `/v1/builds/${build.jobId}/logs`, { token: other.token })
    expect(notOwner.status).toBe(404)
    expect(notOwner.json.code).toBe('JOB_NOT_FOUND')

    const unknown = await call('GET', '/v1/builds/job_does_not_exist/logs', { token: proj.token })
    expect(unknown.status).toBe(404)
    expect(unknown.json.code).toBe('JOB_NOT_FOUND')
  })

  test('job 还没分配 runner（waiting）时 404，说明没有日志可看', async () => {
    const proj = await registerProject()
    await registerRunner()
    const first = await submitBuild(proj.token)
    expect(first.status).toBe('leased')
    const second = await submitBuild(proj.token) // 同 device+project 已有活跃 job → 第二个 waiting
    expect(second.status).toBe('waiting')

    const res = await call('GET', `/v1/builds/${second.jobId}/logs`, { token: proj.token })
    expect(res.status).toBe(404)
    expect(res.json.code).toBe('JOB_NOT_FOUND')
  })

  test('没有隧道时走直连 fallback，把 jobSecret 透传给 runner、把日志正文流式取回（真实 HTTP 端点）', async () => {
    // 起一个真实 HTTP 服务器模拟 runner 的 `GET /v1/jobs/:id/logs?raw=1`——不是只 mock 请求
    // 体，是真的发起了一次网络请求、解析了响应（team-lead 要求的集成测试形态）。
    const seenSecrets: string[] = []
    const seenPaths: string[] = []
    const server = createServer((req, res) => {
      seenSecrets.push((req.headers['x-forge-job-secret'] as string) ?? '')
      seenPaths.push(req.url ?? '')
      res.writeHead(200, { 'Content-Type': 'text/plain; charset=utf-8' })
      res.end('line one\nline two\n')
    })
    await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve))
    const addr = server.address()
    const port = typeof addr === 'object' && addr !== null ? addr.port : 0

    try {
      const proj = await registerProject()
      // 直接操库不行（runner 注册没有"改 httpUrl"的入口），用一个自定义 httpUrl 重新注册。
      const runnerReg = await call('POST', '/v1/runners/register', {
        token: BOOTSTRAP_KEY,
        body: { name: 'runner-logs', hostname: 'h', httpUrl: `http://127.0.0.1:${port}`, labels: [], maxConcurrent: 1, workspaceRoot: '/srv/forge' },
      })
      const build = await submitBuild(proj.token)
      expect(build.runner?.id).toBe(runnerReg.json.runnerId)
      // ⚠️ 三支判定（log-proxy.ts classifyLogsAbsence）会在联网之前把"还没开始执行"的 job
      // 短路成 LOGS_NOT_STARTED——这个用例要测的是直连 fallback 的转发，先把 job 推到
      // 真的开始执行过（startedAt 非 null）。
      db.update(jobsTable).set({ status: 'running', startedAt: now() }).where(eq(jobsTable.id, build.jobId)).run()

      const res = await app.request(`/v1/builds/${build.jobId}/logs`, {
        method: 'GET',
        headers: { Authorization: `Bearer ${proj.token}` },
      })
      expect(res.status).toBe(200)
      expect(await res.text()).toBe('line one\nline two\n')

      // jobSecret 透传给了 runner，且请求的是 raw=1 的非 SSE 形态。
      expect(seenSecrets).toEqual([build.jobSecret])
      expect(seenPaths).toEqual([`/v1/jobs/${build.jobId}/logs?raw=1`])
    } finally {
      server.close()
    }
  })

  // 【2026-08-28 语义修正】这个用例以前断言"runner 回 404 → JOB_NOT_FOUND"——但 submitBuild
  // 出来的 job 是 leased、startedAt 为 null（**还没开始执行**），把它和"跑过但日志被清理"
  // 混在同一个错误码里正是这次修的缺陷（syncing job 被管理页渲染成"日志已经不在了"）。
  // 现在拆成三支：LOGS_NOT_STARTED / LOGS_NEVER_PRODUCED / LOGS_GONE（判定的单一真相源
  // 在 lib/log-proxy.ts classifyLogsAbsence，与 Web 管理页 SSE 路径共用——§㉞ 两条路径
  // 「能不能重试」必须一致；完整的三支 + 横向一致性测试见 api-main-path.test.ts）。
  test('runner 上没有这个 job 的日志：还没开始执行 → LOGS_NOT_STARTED；执行过才 → LOGS_GONE；终态未执行 → LOGS_NEVER_PRODUCED', async () => {
    const server = createServer((_req, res) => {
      res.writeHead(404, { 'Content-Type': 'application/json' })
      res.end(JSON.stringify({ error: 'unknown', code: 'JOB_UNKNOWN' }))
    })
    await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve))
    const addr = server.address()
    const port = typeof addr === 'object' && addr !== null ? addr.port : 0

    try {
      // 三个 fixture 各用独立 project（同一个 project 连续 submitBuild 时第二个 job 会停在
      // waiting、没有 runnerId，走不到三支判定）。
      const projA = await registerProject('dev-logs-404-a')
      await call('POST', '/v1/runners/register', {
        token: BOOTSTRAP_KEY,
        body: { name: 'runner-logs-gone', hostname: 'h', httpUrl: `http://127.0.0.1:${port}`, labels: [], maxConcurrent: 1, workspaceRoot: '/srv/forge' },
      })
      const notStarted = await submitBuild(projA.token, 'dev-logs-404-a')
      db.update(jobsTable).set({ status: 'syncing' }).where(eq(jobsTable.id, notStarted.jobId)).run()
      const resA = await call('GET', `/v1/builds/${notStarted.jobId}/logs`, { token: projA.token })
      expect(resA.status).toBe(404)
      expect(resA.json.code).toBe('LOGS_NOT_STARTED')
      expect(resA.json.error).toContain('还没开始执行')

      const projB = await registerProject('dev-logs-404-b')
      const neverRan = await submitBuild(projB.token, 'dev-logs-404-b')
      db.update(jobsTable).set({ status: 'expired' }).where(eq(jobsTable.id, neverRan.jobId)).run()
      const resB = await call('GET', `/v1/builds/${neverRan.jobId}/logs`, { token: projB.token })
      expect(resB.status).toBe(404)
      expect(resB.json.code).toBe('LOGS_NEVER_PRODUCED')
      expect(resB.json.error).toContain('没有留下日志')

      const projC = await registerProject('dev-logs-404-c')
      const ran = await submitBuild(projC.token, 'dev-logs-404-c')
      db.update(jobsTable)
        .set({ status: 'succeeded', startedAt: now() - 60_000, finishedAt: now() })
        .where(eq(jobsTable.id, ran.jobId))
        .run()
      const resC = await call('GET', `/v1/builds/${ran.jobId}/logs`, { token: projC.token })
      expect(resC.status).toBe(404)
      expect(resC.json.code).toBe('LOGS_GONE')
      expect(resC.json.error).toContain('确实执行过')
    } finally {
      server.close()
    }
  })

  // 🔴 2026-08-28 真机缺陷回归（QA 用 `forge logs` 实测）：一个终态、startedAt 为 null、
  // 但 runner 上**有** pre-container 失败日志（可写性探针 614 字节）的 job，被回答
  // 404 LOGS_NEVER_PRODUCED「从头到尾没有产生过日志」——说了，但说错了。根因是
  // classifyLogsAbsence 曾按"runner 只在开始执行后写日志"的过时前提本地短路；修复后
  // 终态 + startedAt=null 必须问 runner：有日志就转发。这正是 `forge logs` 走的路径。
  test('终态 + startedAt null 但 runner 上有 pre-container 失败日志 → 200 返回正文，不是 LOGS_NEVER_PRODUCED', async () => {
    const server = createServer((_req, res) => {
      res.writeHead(200, { 'Content-Type': 'text/plain; charset=utf-8' })
      res.end('[writable-probe] workspace 不可写：uid 0 vs 1000\n')
    })
    await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve))
    const addr = server.address()
    const port = typeof addr === 'object' && addr !== null ? addr.port : 0
    try {
      const proj = await registerProject('dev-precontainer')
      await call('POST', '/v1/runners/register', {
        token: BOOTSTRAP_KEY,
        body: { name: `runner-precontainer-${port}`, hostname: 'h', httpUrl: `http://127.0.0.1:${port}`, labels: [], maxConcurrent: 1, workspaceRoot: '/srv/forge' },
      })
      const build = await submitBuild(proj.token, 'dev-precontainer')
      // 探针在容器启动前拦下：job 直接 failed、从未进入 running（startedAt 保持 null）
      db.update(jobsTable)
        .set({ status: 'failed', errorCode: 'WORKSPACE_NOT_WRITABLE', error: 'workspace not writable' })
        .where(eq(jobsTable.id, build.jobId))
        .run()

      const res = await app.request(`/v1/builds/${build.jobId}/logs`, {
        method: 'GET',
        headers: { Authorization: `Bearer ${proj.token}` },
      })
      expect(res.status).toBe(200)
      const body = await res.text()
      expect(body).toContain('writable-probe') // 探针写的日志必须原样回到用户手里——它在 runner 磁盘上真实存在
    } finally {
      server.close()
    }
  })
})

// ─────────────────────────────────────────────
// 2026-08-27 生产事故：syncing 僵尸——心跳推不动过期租约
// ─────────────────────────────────────────────
// 现场：三个 job 停在 `syncing`、租约过期 7~8 分钟不动，QA 盯了 15 分钟毫无变化；同时四台
// runner 一直在正常心跳。根因**不是**"惰性检查没跑到"（`runLazyChecks` 每次心跳都跑），是它
// 跑在一个结构上不可能包含 leased/syncing 的 slice 上——`byRunnerId` 当时只加载
// queued/assigned/running，而过期租约的判据只认 leased/syncing，**两者交集恒为空**。
//
// 🔴 **这条路径此前零覆盖，这正是它能静默存在到今天的原因**：既有测试全都在"客户端还活着、
// 会继续发 byJobId 事件"的前提下跑，而这个 bug 只在"客户端死了、只剩心跳"时才显形。
describe('过期租约的兜底：只靠 runner 心跳也必须能推进（生产事故回归）', () => {
  test('客户端死在 syncing 阶段 → runner 心跳把它推成 expired（不需要任何人来查这个 job）', async () => {
    const proj = await registerProject()
    const runner = await registerRunner()
    const build = await submitBuild(proj.token)

    // leased → syncing（客户端续租一次），然后客户端"死掉"：此后不再有任何 byJobId 事件。
    await call('PUT', `/v1/builds/${build.jobId}/lease`, { token: proj.token })
    expect(db.select().from(jobsTable).where(eq(jobsTable.id, build.jobId)).get()!.status).toBe('syncing')

    // 租约到期（直接改库，等价于"过了 60 秒没人续租"，不用真的等）
    db.update(jobsTable).set({ leaseExpiresAt: now() - 60_000 }).where(eq(jobsTable.id, build.jobId)).run()

    // 🔴 只发心跳，**不碰这个 job**——不查它、不续租、不提交新构建。
    // 生产上就是这个形态：客户端已死、容器从没启动，除了心跳没有任何事件会到达。
    const hb = await call('POST', '/v1/runners/heartbeat', {
      token: runner.runnerToken,
      body: { epoch: 0, activeJobs: [], diskFreePct: 50, diskTotalBytes: 1_000_000 },
    })
    expect(hb.status).toBe(200)

    const after = db.select().from(jobsTable).where(eq(jobsTable.id, build.jobId)).get()!
    expect(after.status).toBe('expired')
    expect(after.errorCode).toBe('LEASE_EXPIRED')
    // ✅ **保持 `.not.toBeNull()`**：`after` 由 `get()!` 断言存在，`finishedAt` 列类型是
    // `number | null`（**不含 `undefined`**）⇒ 这里本来就对，不是漏改
    // （判据：`not.toBeNull()` 只在静态类型含 `undefined` 时才失效，而 `undefined !== null`）。
    expect(after.finishedAt).not.toBeNull()
  })

  test('leased 阶段（还没续过租）同样能被心跳推进', async () => {
    const proj = await registerProject()
    const runner = await registerRunner()
    const build = await submitBuild(proj.token)
    expect(build.status).toBe('leased')

    db.update(jobsTable).set({ leaseExpiresAt: now() - 60_000 }).where(eq(jobsTable.id, build.jobId)).run()
    await call('POST', '/v1/runners/heartbeat', {
      token: runner.runnerToken,
      body: { epoch: 0, activeJobs: [], diskFreePct: 50, diskTotalBytes: 1_000_000 },
    })
    expect(db.select().from(jobsTable).where(eq(jobsTable.id, build.jobId)).get()!.status).toBe('expired')
  })

  test('租约没过期的 job，心跳不会误伤（反向断言：这个兜底不能变成"心跳杀 job"）', async () => {
    const proj = await registerProject()
    const runner = await registerRunner()
    const build = await submitBuild(proj.token)
    await call('PUT', `/v1/builds/${build.jobId}/lease`, { token: proj.token })

    await call('POST', '/v1/runners/heartbeat', {
      token: runner.runnerToken,
      body: { epoch: 0, activeJobs: [], diskFreePct: 50, diskTotalBytes: 1_000_000 },
    })
    expect(db.select().from(jobsTable).where(eq(jobsTable.id, build.jobId)).get()!.status).toBe('syncing')
  })
})

// docs/design/26 阶段 1（2026-09-06）：调度按 tag 匹配，端到端。这组测试打真实端点
// （register → submit → 轮询领活），跟 picker.test.ts 那组纯函数测试互补——那组验证的是
// "选择逻辑对"，这组验证的是"接线接上了"：请求体里的 tags 真的流到了 picker 手里，
// picker 的决策真的反映在响应里。同样的坑（§㊸）在别处出现过：一个"选择逻辑写对了但没
// 接到请求处理链路里"的实现，picker.test.ts 单独一份是拦不住的。
describe('调度按 tag 匹配（docs/design/26 准则 3，端到端）', () => {
  test('job 声明的 tags，只有具备它的 runner 才会接到——立即分配、不是排队等一个不存在的匹配', async () => {
    const proj = await registerProject('ios-proj')
    const dockerRunner = await registerRunner('runner-linux-1') // 不配 tags，默认 []
    const macRunner = await registerRunner('runner-mac-2-mac')
    await configureRunnerTags(macRunner.runnerId, ['macos', 'acme-app-ios'])

    const build = await submitBuild(proj.token, 'ios-proj', ['macos'])
    expect(build.status).toBe('leased')
    expect(build.runner?.id).toBe(macRunner.runnerId)
    expect(build.runner?.id).not.toBe(dockerRunner.runnerId)
  })

  // 🔴 2026-09-06 更正（③，team-lead 拍板）：这条原来断言"提交成功但排队"——那正是要修的
  // 那个缺陷本身。有在线 runner，但没有一台具备所需 tag，跟"runner 暂时都在忙/离线"（会
  // 自愈）在用户看来是同一个现象（提交后一直卡在 waiting）——用户会去等一个永远不会发生的
  // "自愈"。现在必须是 503 RUNNER_TAG_UNSATISFIED，跟 #111 的 RUNNER_CAPABILITY_UNSUPPORTED
  // 同一个形状（builds.ts 的 hasOnlineButNoTagCapableRunner）。
  test('有在线 runner，但没有一台具备所需 tag ⇒ 503 RUNNER_TAG_UNSATISFIED，不是静默排队', async () => {
    const proj = await registerProject('ios-proj-2')
    await registerRunner('only-docker') // 在线，但没有 macos tag

    const res = await call('POST', '/v1/builds', {
      token: proj.token,
      body: { project: 'ios-proj-2', command: ['gradle', 'build'], artifacts: [], imageTag: 'img:tag', config: { ...SAMPLE_CONFIG, tags: ['macos'] } },
    })
    expect(res.status).toBe(503)
    expect(res.json.code).toBe('RUNNER_TAG_UNSATISFIED')
    // 🔴 报错必须点名是哪个 tag——"tags 校验失败"这种笼统说法等于没说清楚该配哪台机器。
    expect(res.json.error).toContain('macos')
  })

  test('没有任何在线 runner（不管有没有声明 tag）⇒ 仍然是排队，不是 RUNNER_TAG_UNSATISFIED', async () => {
    // 反向边界：这条防的是"有 tags 声明就一律报 RUNNER_TAG_UNSATISFIED"这种过度实现——
    // 闸门必须先看"有没有在线 runner"，跟 #111 的 hasOnlineButNoCapableRunner 同一个前提。
    const proj = await registerProject('ios-proj-no-runner')
    const build = await submitBuild(proj.token, 'ios-proj-no-runner', ['macos'])
    expect(build.status).toBe('waiting')
    expect(build.runner).toBeNull()
  })

  test('每个 tag 都能在某台在线 runner 上单独找到，但没有一台同时具备全部 ⇒ 消息说清楚这一点，不是误点名某个 tag "不存在"', async () => {
    const proj = await registerProject('ios-proj-3')
    await configureRunnerTags((await registerRunner('has-macos-only')).runnerId, ['macos'])
    await configureRunnerTags((await registerRunner('has-ios-only')).runnerId, ['acme-app-ios'])

    const res = await call('POST', '/v1/builds', {
      token: proj.token,
      body: { project: 'ios-proj-3', command: ['gradle', 'build'], artifacts: [], imageTag: 'img:tag', config: { ...SAMPLE_CONFIG, tags: ['macos', 'acme-app-ios'] } },
    })
    expect(res.status).toBe(503)
    expect(res.json.code).toBe('RUNNER_TAG_UNSATISFIED')
    // 两个 tag 各自都能找到，不该被说成"不存在"；应该说清楚是"没有一台同时具备"。
    expect(res.json.error).toContain('同时')
    expect(res.json.error).toContain('macos')
    expect(res.json.error).toContain('acme-app-ios')
  })

  // 🔴 2026-09-08 语义收紧（用户拍板，止血旧 client 空 tags 落到"归属完全不同"的机器）：
  // 下面这条原来断言"不声明 tags 的 job 继续派给任何在线 runner，包括带 tags 的那台"——
  // 那正是要堵住的洞本身（runner-mac-1 只该接 iOS 活，老 client 提交的 Android job 因为
  // 没发 tags，理论上能被派过去）。旧断言已删除，改成下面两条：一条钉住新的拒绝行为，
  // 一条保留唯一还站得住的向后兼容场景（job 和 runner 都没配 tags）。
  // 🔴 2026-09-08 二次更正（用户拍板否决了 team-lead 最初的"猜测原因"设计）：这条最初的
  // 版本断言错误消息要点名"client 版本过旧"——那是把一个 manager 无法证实的**推断**当成
  // **事实**发给用户（jobTags 为空既可能是老 client 不认识 tags 字段，也可能是新 client
  // 但工程 `.forge/config.toml` 压根没配 tags，manager 分不清是哪一种）。现在只断言
  // manager 真正核实过的事实：job 没声明 tags + 在线 runner 都已声明 tags + 无匹配，
  // 原因留给用户自己去查。
  test('🔴 空 tags 的 job，遇到已经配了 tags 的在线 runner ⇒ 503 RUNNER_TAG_UNSATISFIED，错误信息只陈述 manager 核实过的事实，不猜测原因', async () => {
    const proj = await registerProject('untagged-job-proj')
    await configureRunnerTags((await registerRunner('runner-linux-tagged')).runnerId, ['macos']) // 已经配了 tags 的机器

    const res = await call('POST', '/v1/builds', {
      token: proj.token,
      body: { project: 'untagged-job-proj', command: ['gradle', 'build'], artifacts: [], imageTag: 'img:tag', config: { ...SAMPLE_CONFIG, tags: [] } },
    })
    expect(res.status).toBe(503)
    expect(res.json.code).toBe('RUNNER_TAG_UNSATISFIED')
    // 消息必须点名"未声明 tags"这个事实，不能读起来像"这次构建声明的 tags 不匹配"。
    expect(res.json.error).toContain('未声明 tags')
    expect(res.json.error).toContain('无匹配目标')
    // 🔴 反向确认：不能出现 manager 无法证实的推断——它不知道这个 job 是"旧 client 不认识
    // tags 字段"还是"新 client 但工程没配 tags"，两种都真实存在，只字不提才是诚实的。
    expect(res.json.error).not.toContain('客户端')
    expect(res.json.error).not.toContain('过旧')
    expect(res.json.error).not.toContain('forge update')
    // 反向确认：不应该被误判成"这次构建声明的 tags 不匹配"那句文案（两句必须能区分开）。
    expect(res.json.error).not.toContain('本次构建要求')
  })

  test('保留的向后兼容：job 和在线 runner 都没配 tags 时，仍然正常派活（两边都是"未配置"，不是"job 没配、runner 配了"这种不对称）', async () => {
    const proj = await registerProject('both-untagged-proj')
    const runner = await registerRunner('runner-linux-untagged') // 注册时不传 tags，默认 []

    const build = await submitBuild(proj.token, 'both-untagged-proj') // 不传 tags
    expect(build.status).toBe('leased')
    expect(build.runner?.id).toBe(runner.runnerId)
  })

  // 🔴 2026-09-18（docs/design/39 阶段 1）**语义反转**：这条原来断言"配机器的人在
  // runner.toml 里补上 tags，下次心跳带上就能接到活"。心跳不再是写入点之后，这条路
  // 结构性不存在了——改成断言它的反面：**心跳带上 tags 也不会让这台机器接到活**，
  // 必须去管理页 PATCH 配一次。这是方案 (a) 的代价（"新机器/改配置要去管理页配一次"），
  // 用一条端到端用例把它钉住：如果哪天有人把心跳的 tags 写入接回来，这条会变红。
  test('心跳带 tags 不再能配 tags：心跳补上 macos 之后仍然接不到需要该 tag 的构建，必须走管理页 PATCH', async () => {
    const proj = await registerProject('heartbeat-tag-proj')
    const runner = await registerRunner('runner-needs-config') // 注册时 tags=[]

    // 🔴 2026-09-06 更正（③落地后）：此刻已有在线 runner（只是它没有 macos tag），
    // 所以不再是"排队"，而是跟上面那组测试同一个闸门——503 RUNNER_TAG_UNSATISFIED。
    // 这条断言曾经写的是 'waiting'，那正是③要修掉的旧行为本身。
    const beforeRes = await call('POST', '/v1/builds', {
      token: proj.token,
      body: { project: 'heartbeat-tag-proj', command: ['gradle', 'build'], artifacts: [], imageTag: 'img:tag', config: { ...SAMPLE_CONFIG, tags: ['macos'] } },
    })
    expect(beforeRes.status).toBe(503)
    expect(beforeRes.json.code).toBe('RUNNER_TAG_UNSATISFIED')

    // 旧 runner 在 runner.toml 里补上 tags、下次心跳带上——**现在这样配不再生效**。
    const hb = await call('POST', '/v1/runners/heartbeat', {
      token: runner.runnerToken,
      body: { epoch: 0, activeJobs: [], diskFreePct: 50, diskTotalBytes: 1_000_000, tags: ['macos'] },
    })
    expect(hb.status).toBe(200) // 收下，但忽略

    const stillDenied = await call('POST', '/v1/builds', {
      token: proj.token,
      body: { project: 'heartbeat-tag-proj-2', command: ['gradle', 'build'], artifacts: [], imageTag: 'img:tag', config: { ...SAMPLE_CONFIG, tags: ['macos'] } },
    })
    expect(stillDenied.status).toBe(503)
    expect(stillDenied.json.code).toBe('RUNNER_TAG_UNSATISFIED')

    // 走唯一写入点之后才接得到活。
    await configureRunnerTags(runner.runnerId, ['macos'])
    const after = await submitBuild(proj.token, 'heartbeat-tag-proj-3', ['macos'])
    expect(after.status).toBe('leased')
    expect(after.runner?.id).toBe(runner.runnerId)
  })

  test('心跳不带 tags 字段（旧 runner 二进制）不会清空已经配好的 tags', async () => {
    const proj = await registerProject('old-binary-proj')
    const runner = await registerRunner('runner-old-binary')
    await configureRunnerTags(runner.runnerId, ['macos'])

    // 心跳请求体完全不带 tags 字段——模拟还没升级的 runner 二进制。
    const hb = await call('POST', '/v1/runners/heartbeat', {
      token: runner.runnerToken,
      body: { epoch: 0, activeJobs: [], diskFreePct: 50, diskTotalBytes: 1_000_000 },
    })
    expect(hb.status).toBe(200)

    const build = await submitBuild(proj.token, 'old-binary-proj', ['macos'])
    expect(build.status).toBe('leased')
    expect(build.runner?.id).toBe(runner.runnerId)
  })
})

// 🔴 2026-09-06：这里曾经有一组"acceptedTags 回显"测试（docs/design/26 阶段 1 ②）——
// 用户拍板砍掉了整个 acceptedTags 机制（详见 schema/api.ts 里 `createBuild.res` 附近的
// 说明：生产 97.5% job 来自同一人控制的机器，可以一次性升级三端，不需要协议层回显兜底
// "新 client + 旧 manager"混部场景），这组测试随机制一起删除，不留存根。

// docs/design/26 backlog①：host executor 的 job 可能没有镜像——两道 `.refine()` 守卫
// （schema/api.ts::createBuild.req）都走真实 HTTP 路由，不是单独测 zod schema，理由是
// 这两条守卫要防的正是"请求体真的被 POST 上来"这件事，跳过路由直接测 schema 测不出
// zValidator 有没有真的接线。
describe('image.source==="none"（host executor 无镜像）的两道结构性守卫', () => {
  test('无镜像 + 非空 tags：合法，正常提交（imageTag 必须是 null，不是空字符串）', async () => {
    const proj = await registerProject('no-image-ok-proj')
    const { status, json } = await call('POST', '/v1/builds', {
      token: proj.token,
      body: {
        project: 'no-image-ok-proj',
        command: ['xcodebuild', 'build'],
        artifacts: [],
        imageTag: null,
        config: { ...SAMPLE_CONFIG, image: { source: 'none' }, tags: ['acme-app-ios'] },
      },
    })
    expect(status).toBe(200)
    expect(json.status).toBe('waiting') // 没注册 runner，落 waiting 是预期路径，这里只关心没被 400 拦下
  })

  test('无镜像 + 空 tags：必须 400，且报错文案指向"去配 tags"而不是"镜像缺失"', async () => {
    const proj = await registerProject('no-image-empty-tags-proj')
    const { status, json } = await call('POST', '/v1/builds', {
      token: proj.token,
      body: {
        project: 'no-image-empty-tags-proj',
        command: ['xcodebuild', 'build'],
        artifacts: [],
        imageTag: null,
        config: { ...SAMPLE_CONFIG, image: { source: 'none' }, tags: [] },
      },
    })
    expect(status).toBe(400)
    expect(JSON.stringify(json)).toMatch(/tags/)
  })

  test('无镜像 + 不声明 tags 字段（走 tags 的 default([])）：同样 400——default 不能悄悄绕过守卫', async () => {
    const proj = await registerProject('no-image-default-tags-proj')
    const { mounts, dockerArgs, env, sync } = SAMPLE_CONFIG
    const { status } = await call('POST', '/v1/builds', {
      token: proj.token,
      body: {
        project: 'no-image-default-tags-proj',
        command: ['xcodebuild', 'build'],
        artifacts: [],
        imageTag: null,
        config: { mounts, dockerArgs, env, sync, image: { source: 'none' } }, // 故意不传 tags
      },
    })
    expect(status).toBe(400)
  })

  test('无镜像但 imageTag 不是 null：必须 400（两个字段必须同步表达"没有镜像"）', async () => {
    const proj = await registerProject('no-image-bad-tag-proj')
    const { status } = await call('POST', '/v1/builds', {
      token: proj.token,
      body: {
        project: 'no-image-bad-tag-proj',
        command: ['xcodebuild', 'build'],
        artifacts: [],
        imageTag: 'should-not-be-here',
        config: { ...SAMPLE_CONFIG, image: { source: 'none' }, tags: ['acme-app-ios'] },
      },
    })
    expect(status).toBe(400)
  })

  test('反证：声明了真实镜像但 imageTag 传 null，同样必须 400（守卫不是单向的）', async () => {
    const proj = await registerProject('has-image-null-tag-proj')
    const { status } = await call('POST', '/v1/builds', {
      token: proj.token,
      body: {
        project: 'has-image-null-tag-proj',
        command: ['gradle', 'build'],
        artifacts: [],
        imageTag: null,
        config: SAMPLE_CONFIG, // source: 'registry'，但 imageTag 传了 null
      },
    })
    expect(status).toBe(400)
  })
})

// 阶段2：真实HTTP路由与SQLite往返，不能只验schema能解析。
describe('执行计划的快照与能力门禁', () => {
  test('legacy详情和列表有无读取版本头逐字节相同，畸形空命令不冒充计划', async () => {
    const project = await registerProject('legacy-reader')
    await registerRunner('legacy-reader')
    const build = await submitBuild(project.token, 'legacy-reader')
    for (const path of [`/v1/builds/${build.jobId}`, '/v1/builds']) {
      const headers = { Authorization: `Bearer ${project.token}` }
      const oldResponse = await app.request(path, { headers })
      const newResponse = await app.request(path, { headers: { ...headers, 'X-Forge-Execution-Plan-Read-Version': '1' } })
      expect(oldResponse.status).toBe(200)
      expect(newResponse.status).toBe(200)
      const oldBytes = await oldResponse.text()
      const newBytes = await newResponse.text()
      expect(newBytes).toBe(oldBytes)
      expect(oldBytes).not.toContain('executionPlan')
    }
    // 仅为验证判据而直接制造坏行；不锁死未来如何报告坏数据，只禁止把它误报为客户端升级问题。
    db.update(jobsTable).set({ command: [] }).where(eq(jobsTable.id, build.jobId)).run()
    const malformed = await call('GET', `/v1/builds/${build.jobId}`, { token: project.token })
    expect(malformed.json.code, `畸形记录响应: ${JSON.stringify(malformed.json)}`).not.toBe('CLIENT_EXECUTION_PLAN_UNSUPPORTED')
    expect(malformed.json.error ?? '').not.toContain('升级 forge')
  })

  test('旧runner不能接计划；新协议runner领到完整快照，历史不随调用配置变动', async () => {
    const project = await registerProject('plans')
    await configureRunnerTags((await registerRunner('legacy')).runnerId, ['plan'])
    const plan = { beforeScript: [['bash', 'prepare.sh']], script: [['tool', 'a b'], ['verify', '$literal']] }
    const body = { project: 'plans', command: [] as string[], artifacts: ['out/result.txt'], imageTag: 'img:tag', config: { ...SAMPLE_CONFIG, tags: ['plan'], env: { MODE: 'original' }, executionPlan: structuredClone(plan) } }
    const denied = await call('POST', '/v1/builds', { token: project.token, body })
    expect(denied.status).not.toBe(200)
    expect(denied.json.code).toBe('RUNNER_CAPABILITY_UNSUPPORTED')
    expect(db.select().from(jobsTable).all()).toHaveLength(0)

    const registration = await call('POST', '/v1/runners/register', {
      token: BOOTSTRAP_KEY,
      extraHeaders: { 'X-Forge-Runner-Capabilities': 'job.execution-plan.v1' },
      body: { name: 'plan-aware', hostname: 'fixture', httpUrl: 'http://127.0.0.1:7979', labels: [], tags: ['plan'], maxConcurrent: 1, workspaceRoot: '/tmp/plan-fixture' },
    })
    expect(registration.status).toBe(200)
    const runner = registration.json
    // docs/design/39 阶段 1：上面注册体里那个 tags:['plan'] 会被忽略，必须经 PATCH 真正配上。
    await configureRunnerTags(runner.runnerId, ['plan'])
    const submitted = await call('POST', '/v1/builds', { token: project.token, body })
    expect(submitted.status).toBe(200)
    const build = submitted.json
    expect(build.runner.id).toBe(runner.runnerId)
    body.config.executionPlan.script[0]![0] = 'changed-after-submit'
    body.config.env.MODE = 'changed-after-submit'
    const row = db.select().from(jobsTable).where(eq(jobsTable.id, build.jobId)).get()!
    expect(row.command).toEqual([])
    expect(row.config.executionPlan).toEqual(plan)
    expect(row.config.env).toEqual({ MODE: 'original' })

    const readHeaders = { 'X-Forge-Execution-Plan-Read-Version': '1' }
    const oldRead = await call('GET', `/v1/builds/${build.jobId}`, { token: project.token })
    const legacyView = { status: oldRead.status, code: oldRead.json.code, command: oldRead.json.command, executionPlan: oldRead.json.executionPlan }
    expect(oldRead.status, `旧读者原始响应: ${JSON.stringify(legacyView)}`).toBe(409)
    expect(oldRead.json.code).toBe('CLIENT_EXECUTION_PLAN_UNSUPPORTED')
    expect(oldRead.json.error).toContain('升级 forge')
    expect(oldRead.json).not.toHaveProperty('command')
    expect(oldRead.json).not.toHaveProperty('executionPlan')
    const oldList = await call('GET', '/v1/builds', { token: project.token })
    expect(oldList.status).toBe(409)
    expect(oldList.json.code).toBe('CLIENT_EXECUTION_PLAN_UNSUPPORTED')
    const history = await call('GET', `/v1/builds/${build.jobId}?includeInvocation=1`, { token: project.token, extraHeaders: readHeaders })
    expect(history.status).toBe(200)
    expect(history.json.executionPlan).toEqual(plan)
    expect(history.json.invocation).toMatchObject({ command: [], artifacts: ['out/result.txt'], config: { executionPlan: plan, env: { MODE: 'original' } } })
    const ordinaryHistory = await call('GET', `/v1/builds/${build.jobId}`, { token: project.token, extraHeaders: readHeaders })
    expect(ordinaryHistory.json).not.toHaveProperty('invocation')
    const login = await app.request('/api/session', { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify({ token: BOOTSTRAP_KEY }) })
    const cookie = login.headers.get('set-cookie')!.split(';')[0]!
    const adminHistory = await call('GET', `/api/jobs/${build.jobId}`, { extraHeaders: { Cookie: cookie } })
    expect(adminHistory.status).toBe(200)
    expect(adminHistory.json.executionPlan).toEqual(plan)
    expect(adminHistory.json).not.toHaveProperty('invocation')
    const listing = await call('GET', '/v1/builds?project=plans', { token: project.token, extraHeaders: readHeaders })
    expect(listing.status).toBe(200)
    expect(JSON.stringify(listing.json)).toContain('verify')

    const verify = await call('POST', '/v1/reservations/verify', {
      token: runner.runnerToken, body: { jobId: build.jobId, jobSecret: build.jobSecret, runnerId: runner.runnerId, manifestVersion: 1, reservationId: 'rsv_plan' },
    })
    expect(verify.status).toBe(200)
    const ready = await call('POST', `/v1/builds/${build.jobId}/ready`, { token: project.token, body: { manifestVersion: 1, reservationId: 'rsv_plan', syncStats: { mode: 'full', bytes: 1, files: 1 } } })
    expect(ready.status).toBe(200)
    // 读出端必须拒绝脏的双来源数据，且回滚Assign，不能把记录卡成assigned。
    db.update(jobsTable).set({ command: ['must-not-run'] }).where(eq(jobsTable.id, build.jobId)).run()
    const beforeInvalidRead = db.select().from(jobsTable).where(eq(jobsTable.id, build.jobId)).get()!
    const invalidNext = await call('GET', '/v1/runners/jobs/next?wait=1', { token: runner.runnerToken })
    expect(invalidNext.status).toBe(500)
    expect(invalidNext.json.code).toBe('JOB_SPEC_INVALID')
    expect(invalidNext.json.error).toContain('command')
    expect(invalidNext.json.error).toContain('未分配执行')
    expect(db.select().from(jobsTable).where(eq(jobsTable.id, build.jobId)).get()).toEqual(beforeInvalidRead)
    db.update(jobsTable).set({ command: [] }).where(eq(jobsTable.id, build.jobId)).run()
    const next = await call('GET', '/v1/runners/jobs/next?wait=1', { token: runner.runnerToken })
    expect(next.status).toBe(200)
    expect(next.json.command).toEqual([])
    expect(next.json.executionPlan).toEqual(plan)
    expect(next.json.env).toEqual({ MODE: 'original' })
  })

  test('workspaceTag 接线：同 workspace 连续 2 次零改动失败后第 3 次提交自动换台', async () => {
    const project = await registerProject('escape')
    const r1 = await registerRunner('escape-r1')
    const r2 = await registerRunner('escape-r2')
    await configureRunnerTags(r1.runnerId, ['android'])
    await configureRunnerTags(r2.runnerId, ['android'])
    // 让 r1 的磁盘更空以便首单稳定落到 r1
    await call('POST', '/v1/runners/heartbeat', {
      token: r1.runnerToken,
      body: { epoch: 0, activeJobs: [], diskFreePct: 90, diskTotalBytes: 1000 },
    })
    await call('POST', '/v1/runners/heartbeat', {
      token: r2.runnerToken,
      body: { epoch: 0, activeJobs: [], diskFreePct: 50, diskTotalBytes: 1000 },
    })

    const runOneFailed = async (syncMode: 'incremental' | 'none', expectedRunnerId: string) => {
      const sub = await call('POST', '/v1/builds', {
        token: project.token,
        body: {
          project: 'escape',
          workspaceTag: 'wst_loop001',
          command: ['./gradlew', 'assemble'],
          artifacts: [],
          imageTag: 'img:tag',
          config: { ...SAMPLE_CONFIG, tags: ['android'] },
        },
      })
      expect(sub.status).toBe(200)
      expect(sub.json.runner.id).toBe(expectedRunnerId)
      const jobId = sub.json.jobId as string
      const jobSecret = sub.json.jobSecret as string
      const tok = expectedRunnerId === r1.runnerId ? r1.runnerToken : r2.runnerToken
      expect(
        (
          await call('POST', '/v1/reservations/verify', {
            token: tok,
            body: { jobId, jobSecret, runnerId: expectedRunnerId, manifestVersion: 1, reservationId: `rsv_${jobId}` },
          })
        ).status,
      ).toBe(200)
      expect(
        (
          await call('POST', `/v1/builds/${jobId}/ready`, {
            token: project.token,
            body: { manifestVersion: 1, reservationId: `rsv_${jobId}`, syncStats: { mode: syncMode, bytes: 0, files: 0 } },
          })
        ).status,
      ).toBe(200)
      const next = await call('GET', '/v1/runners/jobs/next?wait=1', { token: tok })
      expect(next.status).toBe(200)
      const execId = next.json.executionId as string
      await call('POST', `/v1/jobs/${jobId}/status`, { token: tok, body: { executionId: execId, status: 'running' } })
      await call('POST', `/v1/jobs/${jobId}/result`, {
        token: tok,
        body: {
          executionId: execId,
          status: 'failed',
          artifacts: [],
          error: 'exit 1',
          errorCode: null,
          executionStats: { imageBuilt: false, durationMs: 2000 },
        },
      })
      return sub.json
    }

    await runOneFailed('incremental', r1.runnerId)
    await runOneFailed('none', r1.runnerId)

    // 第 3 次提交同 workspaceTag：必须降级 r1 并改派给 r2
    const third = await call('POST', '/v1/builds', {
      token: project.token,
      body: {
        project: 'escape',
        workspaceTag: 'wst_loop001',
        command: ['./gradlew', 'assemble'],
        artifacts: [],
        imageTag: 'img:tag',
        config: { ...SAMPLE_CONFIG, tags: ['android'] },
      },
    })
    expect(third.status).toBe(200)
    expect(third.json.runner.id).toBe(r2.runnerId)
    expect(third.json.allocationStats.allocationReason).toBe('preferred-suspect')
  })

  test('GET /v1/runners：projectAuth 鉴权、只列未退役 docker runner 且不透出敏感拓扑字段', async () => {
    const unauth = await call('GET', '/v1/runners')
    expect(unauth.status).toBe(401)

    const project = await registerProject('runnersview')
    const r1 = await registerRunner('v1-alpha')
    const r2 = await registerRunner('v1-beta')
    const rRetired = await registerRunner('v1-retired')
    await configureRunnerTags(r1.runnerId, ['acme-app-android', 'v1-alpha'])
    await configureRunnerTags(r2.runnerId, ['acme-app-android', 'v1-beta'])

    // 注册一台 native runner，不应出现在 /v1/runners 列表里
    await call('POST', '/v2/runners/register', {
      token: BOOTSTRAP_KEY,
      body: { name: 'native-mac', hostname: 'mac', maxConcurrent: 1, workspaceRoot: '/tmp/native' },
    })

    // 给 r1 占 1 个活跃槽位，顺便上报磁盘
    await call('POST', '/v1/runners/heartbeat', {
      token: r1.runnerToken,
      body: { epoch: 0, activeJobs: [], diskFreePct: 42, diskTotalBytes: 1000 },
    })
    await call('POST', '/v1/builds', {
      token: project.token,
      body: {
        project: 'runnersview',
        command: ['echo', 'hi'],
        artifacts: [],
        imageTag: 'img:tag',
        config: { ...SAMPLE_CONFIG, tags: ['acme-app-android', 'v1-alpha'] },
      },
    })

    // 退役 rRetired（先禁用再 DELETE）
    const login = await app.request('/api/session', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ token: BOOTSTRAP_KEY }),
    })
    const cookie = login.headers.get('set-cookie')!.split(';')[0]!
    await call('PATCH', `/api/runners/${rRetired.runnerId}`, {
      body: { state: 'disabled', reason: 'test retire' },
      extraHeaders: { Cookie: cookie },
    })
    await call('DELETE', `/api/runners/${rRetired.runnerId}?confirmFreshHeartbeat=true`, {
      extraHeaders: { Cookie: cookie },
    })

    const res = await call('GET', '/v1/runners', { token: project.token })
    expect(res.status).toBe(200)
    const items = res.json.items as Record<string, unknown>[]
    expect(items.map((x) => x.name)).toEqual(['v1-alpha', 'v1-beta'])

    const alpha = items[0]!
    expect(alpha).toMatchObject({
      id: r1.runnerId,
      name: 'v1-alpha',
      state: 'active',
      online: true,
      tags: ['acme-app-android', 'v1-alpha'],
      activeJobs: 1,
      maxConcurrent: 1,
      diskFreePct: 42,
    })
    for (const forbidden of ['httpUrl', 'hostname', 'irohEndpointAddr', 'workspaceRoot', 'labels']) {
      expect(alpha).not.toHaveProperty(forbidden)
    }
  })
})
