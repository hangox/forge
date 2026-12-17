// manager/src/__tests__/network-capabilities.test.ts
//
// D 档 T09：workspace/job capability 签发（13-02 §6.4）。核心验收：workspace cap 不创建
// job、job cap 做归属/状态/op 检查。descriptor stale/optional incompatible 拒绝在
// requireFreshRunnerEndpoint 单测覆盖（network-endpoints.test 里，这里 HTTP 层主要测签发路径）。

import { generateKeyPairSync, sign, type KeyObject } from 'node:crypto'
import { mkdtempSync, writeFileSync, rmSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { eq } from 'drizzle-orm'
import type Database from 'better-sqlite3'
import type { Hono } from 'hono'
import { afterEach, beforeEach, describe, expect, test } from 'vitest'
import { createApp } from '../app.ts'
import { closeDb, openDb, type Db } from '../db/client.ts'
import { jobs, networkEndpoints, projects, relays as relaysTable, runners, tokens, workspaces } from '../db/schema.ts'
import { buildEndpointBindingMessage } from '../lib/endpoint-proof.ts'
import type { Config } from '../lib/config.ts'
import { MANAGER_CONTROL_PROTOCOL } from '../lib/protocol.ts'
import { hashToken } from '../lib/token.ts'
import { now } from '../lib/time.ts'
import type { JobStatus } from '../../schema/common.ts'
import type { JobConfig } from '../../schema/entities.ts'

const BOOTSTRAP_KEY = 'test-bootstrap-key'
const CAPABILITY_KID = 'cap-key-0000000000000001'
// 不绑 Endpoint 的用例里，clientEndpointId 只要满足 64-hex 形状（zod 校验）即可。
const DUMMY_ENDPOINT = '0'.repeat(64)

// jobConfig 的最小合法值（entities.ts §jobConfig）。
const JOB_CONFIG: JobConfig = {
  mounts: [],
  dockerArgs: {},
  env: {},
  sync: { exclude: [] },
  image: { source: 'registry', image: 'img:latest' },
  relay: { enabled: false, role: 'client' },
  tags: [],
}

let sqlite: Database.Database
let db: Db
let app: Hono
let tmpDir: string

beforeEach(() => {
  const opened = openDb(':memory:')
  sqlite = opened.sqlite
  db = opened.db
  tmpDir = mkdtempSync(join(tmpdir(), 'netcap-'))
  const { privateKey } = generateKeyPairSync('ed25519')
  const keyPath = join(tmpDir, 'cap-key.pem')
  writeFileSync(keyPath, privateKey.export({ format: 'pem', type: 'pkcs8' }) as string)
  const config: Config = {
    port: 0,
    dbPath: ':memory:',
    bootstrapKey: BOOTSTRAP_KEY,
    protocolCompatibility: 'observe',
    capabilityPrivateKeyPath: keyPath,
    capabilityActiveKid: CAPABILITY_KID,
    relayUrls: ['https://relay-a.example.com'],
  }
  // 2026-08-28 起 relay 列表真相源是 relays 表（docs/manager/08 ①a）——子集校验不再读
  // config.relayUrls。这里手动落一行，等价于生产 index.ts 的启动种子（表空 → env 写入），
  // 让本文件既有的 runner 地址上报（挂 https://relay-a.example.com）照常通过校验。
  db.insert(relaysTable)
    .values({ id: 'rel_test_a', url: 'https://relay-a.example.com/', addedAt: Date.now(), addedBy: 'env-seed' })
    .run()
  ;({ app } = createApp(db, config))
})

afterEach(() => {
  closeDb(sqlite)
  rmSync(tmpDir, { recursive: true, force: true })
})

async function call(method: string, path: string, token: string, body?: unknown) {
  const headers: Record<string, string> = { Authorization: `Bearer ${token}` }
  if (body !== undefined) headers['Content-Type'] = 'application/json'
  const res = await app.request(path, { method, headers, body: body === undefined ? undefined : JSON.stringify(body) })
  return { status: res.status, json: (await res.json()) as any }
}

function registerProject(name = 'proj') {
  const projectId = `prj_${name}`
  db.insert(projects).values({ id: projectId, name, state: 'active', createdAt: now() }).run()
  const token = `fgp_${name}`
  db.insert(tokens)
    .values({ id: `tok_${name}`, kind: 'project', role: 'admin', hash: hashToken(token), projectId, createdAt: now() })
    .run()
  return { projectId, token }
}

async function registerRunner(name = 'r1') {
  const res = await app.request('/v1/runners/register', {
    method: 'POST',
    headers: { Authorization: `Bearer ${BOOTSTRAP_KEY}`, 'Content-Type': 'application/json' },
    body: JSON.stringify({ name, hostname: 'h', httpUrl: 'http://127.0.0.1:7979', labels: [], maxConcurrent: 1, workspaceRoot: '/srv/forge' }),
  })
  return (await res.json()) as { runnerId: string; runnerToken: string }
}

function newEndpoint() {
  const { privateKey, publicKey } = generateKeyPairSync('ed25519')
  const endpointId = (publicKey.export({ format: 'der', type: 'spki' }) as Buffer).subarray(12).toString('hex')
  return { privateKey, endpointId }
}

// M1（docs/design/16 §三）：machine bind 路由已删 + clientEndpointId 信任自报——
// machine 分支 no-op（client 的 endpointId 从请求体自报，不再需要 DB 行）。
// runner 分支照旧走完整 HTTP 流程（runner challenge/bind 在 M1 保留）。
async function bindEndpoint(
  token: string,
  entityKind: 'runner' | 'machine',
  entityId: string,
  ep: { privateKey: KeyObject; endpointId: string },
  basePath: string,
  label?: string,
) {
  if (entityKind === 'machine') return // M1：machine bind 已删，no-op
  const ch = await call('POST', `${basePath}/me/network/challenge`, token, { endpointId: ep.endpointId })
  const message = buildEndpointBindingMessage({
    entityKind,
    entityId,
    challengeId: ch.json.challengeId,
    nonce: Buffer.from(ch.json.nonce, 'base64url'),
  })
  const signature = sign(null, message, ep.privateKey).toString('base64url')
  await call('PUT', `${basePath}/me/network-endpoint`, token, {
    endpointId: ep.endpointId,
    challengeId: ch.json.challengeId,
    signature,
    ...(label === undefined ? {} : { label }),
  })
}

// runner 上报地址（put /me/network-address），让 requireFreshRunnerEndpoint 有 descriptor。
async function reportRunnerAddress(runnerToken: string, endpointId: string) {
  await call('PUT', '/v1/runners/me/network-address', runnerToken, {
    endpointId,
    relayUrls: ['https://relay-a.example.com'],
    directAddresses: ['192.168.1.5:3340'],
    dataPlaneVersions: [1],
    updatedAt: now(),
  })
}

// 把 runner 标记为已声明 iroh-data-v1 能力且 digest 与 Manager 一致。
//
// ⚠️ 必须在**最后一次 runner 请求之后**调用：runnerAuth 中间件在每次 runner 控制请求
// （challenge/bind/address-report 都算）里都跑 observeRunnerProtocol，从请求 header 重写
// runnerCapabilities/capabilityDigests 两列——本测试的 runner 请求不带 X-Forge-Runner-Capability*
// header，会把这些列重置回空。所以这里直接写投影列，且要在所有 runner HTTP 交互结束之后写，
// 保证后续 device 侧的 capability 请求读到的是「已声明 iroh-data-v1」的状态。
function markRunnerIrohCapable(runnerId: string) {
  const digest = (MANAGER_CONTROL_PROTOCOL.optionalCapabilities as Record<string, { digest: string }>)[
    'iroh-data-v1'
  ]!.digest
  db.update(runners)
    .set({ runnerCapabilities: ['iroh-data-v1'], capabilityDigests: { 'iroh-data-v1': digest } })
    .where(eq(runners.id, runnerId))
    .run()
}

// 把 runner 标记为「online + control 协议 compatible」——workspace capability 的全新 device 兜底
// （pickAnyOnlineCompatibleRunnerId）按这两层过滤。跟 markRunnerIrohCapable 同理必须在最后一次
// runner 请求之后调用：runnerAuth 每次控制请求跑 observeRunnerProtocol，会把控制面协议列重写成
// 请求 header 的值，本测试 runner 请求不带协议 header → 这几列被重置回 null。
function markRunnerOnlineCompatible(runnerId: string) {
  db.update(runners)
    .set({
      lastHeartbeatAt: now(),
      controlProtocolDigest: MANAGER_CONTROL_PROTOCOL.digest,
      controlProtocolRevision: MANAGER_CONTROL_PROTOCOL.revision,
      controlProtocolMinPeerRevision: MANAGER_CONTROL_PROTOCOL.minPeerRevision,
    })
    .where(eq(runners.id, runnerId))
    .run()
}

function insertJob(projectId: string, opts: { id: string; status: JobStatus; runnerId?: string | null }) {
  db.insert(jobs)
    .values({
      id: opts.id,
      projectId,
      project: 'proj',
      command: ['gradle', 'build'],
      artifacts: [],
      imageTag: 'img:tag',
      config: JOB_CONFIG,
      syncRulesHash: 'h'.repeat(64),
      status: opts.status,
      jobSecret: 'secret',
      createdAt: now(),
      runnerId: opts.runnerId ?? null,
    })
    .run()
}

describe('传输身份与机器观测身份分离', () => {
  test.each(['workspace', 'job'] as const)('%s：签名绑定实际端点，机器列保持稳定且旧请求兼容', async (scope) => {
    const project = registerProject()
    const other = registerProject('other')
    const runner = await registerRunner()
    const runEp = newEndpoint()
    await bindEndpoint(runner.runnerToken, 'runner', runner.runnerId, runEp, '/v1/runners')
    await reportRunnerAddress(runner.runnerToken, runEp.endpointId)
    markRunnerIrohCapable(runner.runnerId)
    insertJob(project.projectId, { id: 'job_identity', status: scope === 'workspace' ? 'leased' : 'succeeded', runnerId: runner.runnerId })
    const path = scope === 'workspace' ? '/v1/network/workspace-capabilities' : '/v1/builds/job_identity/data-capabilities'
    const transport = newEndpoint().endpointId
    const machine = newEndpoint().endpointId
    const body = {
      clientEndpointId: transport, machineEndpointId: machine, dataPlaneVersion: 1,
      operations: scope === 'workspace' ? ['sync.manifest'] : ['job.artifact'],
      ...(scope === 'workspace' ? { project: 'proj', jobId: 'job_identity' } : {}),
    }
    expect((await call('POST', path, 'invalid-token', body)).status).toBe(401)
    expect((await call('POST', path, other.token, body)).status).toBe(404)
    expect((await call('POST', path, project.token, { ...body, operations: ['proxy.tcp'] })).status).toBe(403)
    expect((await call('POST', path, project.token, { ...body, machineEndpointId: 'invalid' })).status).toBe(400)
    const res = await call('POST', path, project.token, body)
    expect(res.status).toBe(200)
    const payload = JSON.parse(Buffer.from(res.json.capability.split('.')[1], 'base64url').toString())
    expect(payload.clientEndpointId).toBe(transport)
    expect(payload).not.toHaveProperty('machineEndpointId')
    expect(db.select().from(jobs).where(eq(jobs.id, 'job_identity')).get()!.clientEndpointId).toBe(machine)
    const { machineEndpointId: _machine, ...legacy } = body
    expect((await call('POST', path, project.token, legacy)).status).toBe(200)
    expect(db.select().from(jobs).where(eq(jobs.id, 'job_identity')).get()!.clientEndpointId).toBe(transport)
  })
})

describe('workspace capability', () => {
  test('签发成功 + 不创建 job', async () => {
    const project = await registerProject()
    const runner = await registerRunner()
    const devEp = newEndpoint()
    await bindEndpoint(project.token, 'machine', devEp.endpointId, devEp, '/v1/devices')
    const runEp = newEndpoint()
    await bindEndpoint(runner.runnerToken, 'runner', runner.runnerId, runEp, '/v1/runners')
    await reportRunnerAddress(runner.runnerToken, runEp.endpointId)
    markRunnerIrohCapable(runner.runnerId) // 见 helper 注释：必须在最后一次 runner 请求之后
    markRunnerOnlineCompatible(runner.runnerId) // ws 亲和分支现在也要求 online + compatible（附带 1）
    db.insert(workspaces)
      .values({ runnerId: runner.runnerId, projectId: project.projectId, project: 'proj', workspaceTag: 'wst_a', bytes: 0, lastBuildAt: now() })
      .run()

    const jobCountBefore = db.select().from(jobs).all().length
    const res = await call('POST', '/v1/network/workspace-capabilities', project.token, {
      project: 'proj',
      clientEndpointId: devEp.endpointId,
      operations: ['sync.manifest'],
      dataPlaneVersion: 1,
    })
    expect(res.status).toBe(200)
    expect(res.json.capability).toMatch(/^fgc1\./)
    expect(res.json.runnerId).toBe(runner.runnerId)
    // workspace cap 不创建 job、不占 slot。
    expect(db.select().from(jobs).all().length).toBe(jobCountBefore)
  })

  test('反证 #1：一台机器绑两个项目 → 两个项目都能签 workspace capability（Endpoint 不绑项目）', async () => {
    // 三层分离的核心承诺：机器 Endpoint（kind='machine'、runnerId=null）与项目无关——一台机器
    // 登记一次 endpoint，可服务任意多个项目。旧 device 模型里 endpoint 挂在 device 上、device≈project，
    // 换项目就得重新登记；这里反证「同一台机器给两个项目签 capability 都 200」。
    const projectA = await registerProject('proj-a')
    const projectB = await registerProject('proj-b')
    const runner = await registerRunner()

    // 机器只登记一次 endpoint，授权动作用 projectA 的 token——授权 ≠ 绑定。
    const devEp = newEndpoint()
    await bindEndpoint(projectA.token, 'machine', devEp.endpointId, devEp, '/v1/devices')
    const runEp = newEndpoint()
    await bindEndpoint(runner.runnerToken, 'runner', runner.runnerId, runEp, '/v1/runners')
    await reportRunnerAddress(runner.runnerToken, runEp.endpointId)
    markRunnerIrohCapable(runner.runnerId)
    markRunnerOnlineCompatible(runner.runnerId)
    db.insert(workspaces)
      .values({ runnerId: runner.runnerId, projectId: projectA.projectId, project: 'proj-a', workspaceTag: 'wst_a', bytes: 0, lastBuildAt: now() })
      .run()
    db.insert(workspaces)
      .values({ runnerId: runner.runnerId, projectId: projectB.projectId, project: 'proj-b', workspaceTag: 'wst_b', bytes: 0, lastBuildAt: now() })
      .run()

    const capA = await call('POST', '/v1/network/workspace-capabilities', projectA.token, {
      project: 'proj-a',
      clientEndpointId: devEp.endpointId,
      operations: ['sync.manifest'],
      dataPlaneVersion: 1,
    })
    expect(capA.status).toBe(200)

    // 同一个 clientEndpointId（同一台机器）给 projectB 签 capability，也必须 200。
    const capB = await call('POST', '/v1/network/workspace-capabilities', projectB.token, {
      project: 'proj-b',
      clientEndpointId: devEp.endpointId,
      operations: ['sync.manifest'],
      dataPlaneVersion: 1,
    })
    expect(capB.status).toBe(200)
    expect(capB.json.runnerId).toBe(runner.runnerId)
  })

  test('workspace.reserve 现在是 workspace capability 允许的 operation（T21e）', async () => {
    const project = await registerProject()
    const runner = await registerRunner()
    const devEp = newEndpoint()
    await bindEndpoint(project.token, 'machine', devEp.endpointId, devEp, '/v1/devices')
    const runEp = newEndpoint()
    await bindEndpoint(runner.runnerToken, 'runner', runner.runnerId, runEp, '/v1/runners')
    await reportRunnerAddress(runner.runnerToken, runEp.endpointId)
    markRunnerIrohCapable(runner.runnerId)
    markRunnerOnlineCompatible(runner.runnerId) // ws 亲和分支现在也要求 online + compatible（附带 1）
    db.insert(workspaces)
      .values({ runnerId: runner.runnerId, projectId: project.projectId, project: 'proj', workspaceTag: 'wst_a', bytes: 0, lastBuildAt: now() })
      .run()

    // 撤销「reserve 纳入 WORKSPACE_OPERATIONS」→ 这里 403 OPERATION_FORBIDDEN 而非 200。
    const res = await call('POST', '/v1/network/workspace-capabilities', project.token, {
      project: 'proj',
      clientEndpointId: devEp.endpointId,
      operations: ['workspace.reserve'],
      dataPlaneVersion: 1,
    })
    expect(res.status).toBe(200)
    expect(res.json.capability).toMatch(/^fgc1\./)
    expect(res.json.runnerId).toBe(runner.runnerId)
  })

  test('带 jobId 时 runnerId 必须等于 jobs.runnerId（即使 workspaces 最新行指向另一台）', async () => {
    const project = await registerProject()
    const runnerA = await registerRunner('runner-a') // job 的 runner（调度器选的）
    const runnerB = await registerRunner('runner-b') // workspaces 最新行指向的「错误」runner（启发式会选错）
    const devEp = newEndpoint()
    await bindEndpoint(project.token, 'machine', devEp.endpointId, devEp, '/v1/devices')
    const runAEp = newEndpoint()
    await bindEndpoint(runnerA.runnerToken, 'runner', runnerA.runnerId, runAEp, '/v1/runners')
    await reportRunnerAddress(runnerA.runnerToken, runAEp.endpointId)
    markRunnerIrohCapable(runnerA.runnerId) // 只在最后一次 runner 请求之后写

    // 故意让 workspaces 最新行指向 runnerB——不带 jobId 的启发式会选错这台（WRONG_RUNNER 根因）。
    db.insert(workspaces)
      .values({ runnerId: runnerB.runnerId, projectId: project.projectId, project: 'proj', workspaceTag: 'wst_a', bytes: 0, lastBuildAt: now() })
      .run()
    // job 记在 runnerA 名下（调度器 submit 时选的）。
    insertJob(project.projectId, { id: 'job_wrong_runner', status: 'leased', runnerId: runnerA.runnerId })

    const res = await call('POST', '/v1/network/workspace-capabilities', project.token, {
      project: 'proj',
      clientEndpointId: devEp.endpointId,
      jobId: 'job_wrong_runner',
      operations: ['sync.manifest'],
      dataPlaneVersion: 1,
    })
    expect(res.status).toBe(200)
    // 必须签发 job 的 runner（runnerA），不是 workspaces 启发式选中的 runnerB。
    expect(res.json.runnerId).toBe(runnerA.runnerId)
  })

  test('带 jobId 但 job 不属于该 device → 404 JOB_NOT_FOUND（不泄露存在性）', async () => {
    const projectA = await registerProject('dev-a')
    const projectB = await registerProject('dev-b')
    const devEp = newEndpoint()
    await bindEndpoint(projectA.token, 'machine', devEp.endpointId, devEp, '/v1/devices')
    const runner = await registerRunner()
    insertJob(projectB.projectId, { id: 'job_owned_by_b', status: 'leased', runnerId: runner.runnerId })

    const res = await call('POST', '/v1/network/workspace-capabilities', projectA.token, {
      project: 'proj',
      clientEndpointId: devEp.endpointId,
      jobId: 'job_owned_by_b', // 属于 deviceB，deviceA 来申请
      operations: ['sync.manifest'],
      dataPlaneVersion: 1,
    })
    expect(res.status).toBe(404)
    expect(res.json.code).toBe('JOB_NOT_FOUND')
  })

  test('全新 device（无 workspace 记录）退化成任一台 online+compatible runner，不 NO_RUNNER', async () => {
    const project = await registerProject()
    const runner = await registerRunner()
    const devEp = newEndpoint()
    await bindEndpoint(project.token, 'machine', devEp.endpointId, devEp, '/v1/devices')
    const runEp = newEndpoint()
    await bindEndpoint(runner.runnerToken, 'runner', runner.runnerId, runEp, '/v1/runners')
    await reportRunnerAddress(runner.runnerToken, runEp.endpointId)
    markRunnerIrohCapable(runner.runnerId) // 见 helper 注释：必须在最后一次 runner 请求之后
    markRunnerOnlineCompatible(runner.runnerId) // 同理：online + control 协议 compatible

    // 关键：**不插 workspaces 记录**——这是「全新 device 首次 iroh-only 同步」的死循环场景。
    // 撤销兜底（回到 `if (!ws) throw NO_RUNNER`）→ 这里 503 而非 200。
    const res = await call('POST', '/v1/network/workspace-capabilities', project.token, {
      project: 'proj',
      clientEndpointId: devEp.endpointId,
      operations: ['sync.manifest'],
      dataPlaneVersion: 1,
    })
    expect(res.status).toBe(200)
    expect(res.json.capability).toMatch(/^fgc1\./)
    expect(res.json.runnerId).toBe(runner.runnerId)
  })

  test('无 workspace 记录且无任何 online runner → 503 NO_RUNNER', async () => {
    const project = await registerProject()
    const devEp = newEndpoint()
    await bindEndpoint(project.token, 'machine', devEp.endpointId, devEp, '/v1/devices')
    // 不注册 runner、也不插 workspace 记录 → 兜底也选不到 runner，仍 NO_RUNNER。
    const res = await call('POST', '/v1/network/workspace-capabilities', project.token, {
      project: 'proj',
      clientEndpointId: devEp.endpointId,
      operations: ['sync.manifest'],
      dataPlaneVersion: 1,
    })
    expect(res.status).toBe(503)
    expect(res.json.code).toBe('NO_RUNNER')
  })

  test('operations 越界（workspace 含 job.logs）→ 403 OPERATION_FORBIDDEN', async () => {
    // op 校验在 endpoint/runner 检查之前，只注册 device 就够触发。
    const project = await registerProject()
    const res = await call('POST', '/v1/network/workspace-capabilities', project.token, {
      project: 'proj',
      clientEndpointId: DUMMY_ENDPOINT,
      operations: ['job.logs'], // 越界：workspace cap 不允许 job.logs
      dataPlaneVersion: 1,
    })
    expect(res.status).toBe(403)
    expect(res.json.code).toBe('OPERATION_FORBIDDEN')
  })

  test('clientEndpointId 缺失 → 400（决策 A：client 自己报 Endpoint，schema 现在强制要求）', async () => {
    const project = await registerProject()
    // 不传 clientEndpointId → zod 校验失败 400，不是路由层抛 409。
    const res = await call('POST', '/v1/network/workspace-capabilities', project.token, {
      project: 'proj',
      operations: ['sync.manifest'],
      dataPlaneVersion: 1,
    })
    expect(res.status).toBe(400)
  })

  // 🔴 M1 复核补（F2）：DUMMY_ENDPOINT（'0'.repeat(64)）本身就是合法 64-hex，对"格式校验
  // 还在不在"零判别力——如果有人把 issueWorkspaceCapability.req 的 clientEndpointId 从
  // 64-hex pattern 弱化成 z.string().min(1)，既有测试全绿。这条钉住 64-hex 这半边
  // （"缺失→400"钉住的是"字段必须有"那半边，两者防的是不同方向的退化）。
  test('clientEndpointId 非 64-hex 形状 → 400（zod 格式校验仍在，不只是"有就行"）', async () => {
    const project = await registerProject()
    const res = await call('POST', '/v1/network/workspace-capabilities', project.token, {
      project: 'proj',
      clientEndpointId: 'not-hex',
      operations: ['sync.manifest'],
      dataPlaneVersion: 1,
    })
    expect(res.status).toBe(400)
  })

  // 任务 2（iroh-auditor 独立复核发现的缺口）：旧代码只检查请求体里"有没有带 clientEndpointId
  // 这个字段"，从不回查 networkEndpoints 表——被显式吊销的机器只要走 direct（非 Relay）连接，
  // 就能绕开 relay-access.ts 的吊销检查继续拿到合法签名的 capability。这两条反证钉住
  // requireBoundClientEndpoint 真的在签发前生效。

})

describe('job capability', () => {
  test('job 归属不符 → 404 JOB_NOT_FOUND（不泄露存在性）', async () => {
    const projectA = await registerProject('dev-a')
    const projectB = await registerProject('dev-b')
    insertJob(projectA.projectId, { id: 'job_owned_by_a', status: 'waiting' })

    const res = await call('POST', '/v1/builds/job_owned_by_a/data-capabilities', projectB.token, {
      clientEndpointId: DUMMY_ENDPOINT,
      operations: ['job.logs'],
      dataPlaneVersion: 1,
    })
    expect(res.status).toBe(404)
    expect(res.json.code).toBe('JOB_NOT_FOUND')
  })

  test('waiting job（未分配 runner）→ 409 WRONG_STATE', async () => {
    const project = await registerProject()
    insertJob(project.projectId, { id: 'job_waiting', status: 'waiting' })

    const res = await call('POST', '/v1/builds/job_waiting/data-capabilities', project.token, {
      clientEndpointId: DUMMY_ENDPOINT,
      operations: ['job.logs'],
      dataPlaneVersion: 1,
    })
    expect(res.status).toBe(409)
    expect(res.json.code).toBe('WRONG_STATE')
  })

  test('running job 请求越界 op（job.artifact）→ 403 OPERATION_FORBIDDEN', async () => {
    const project = await registerProject()
    const runner = await registerRunner() // jobs.runnerId 有 FK 引用 runners.id，需要真实 runner 行
    const devEp = newEndpoint()
    await bindEndpoint(project.token, 'machine', devEp.endpointId, devEp, '/v1/devices')
    // op 检查在 requireFreshRunnerEndpoint 之前，runner 只需满足 FK，不需要 Endpoint/capability。
    insertJob(project.projectId, { id: 'job_running', status: 'running', runnerId: runner.runnerId })

    const res = await call('POST', '/v1/builds/job_running/data-capabilities', project.token, {
      clientEndpointId: devEp.endpointId,
      operations: ['job.artifact'], // running 只允许 job.logs/proxy.tcp
      dataPlaneVersion: 1,
    })
    expect(res.status).toBe(403)
    expect(res.json.code).toBe('OPERATION_FORBIDDEN')
  })

  // 任务 2：job capability 路径与 workspace capability 同一个 requireBoundClientEndpoint，
  // 这里补对称的反证——不能只在 workspace 那条路上验证过。

  // 任务 2 的另一半：capability 签发成功后，job.clientEndpointId 必须被覆盖成这次经过验证的值——
  // 不是继续沿用 /v1/builds 提交时的自报值（那个值任何人都能在请求体里瞎填）。
  test('capability 签发成功后，job.clientEndpointId 被本次请求的自报值覆盖（M1：不再有经过验证的值，纯展示溯源）', async () => {
    const project = await registerProject()
    const runner = await registerRunner()
    const devEp = newEndpoint()
    await bindEndpoint(project.token, 'machine', devEp.endpointId, devEp, '/v1/devices')
    // 走到成功（200）需要 requireFreshRunnerEndpoint 也通过——runner 侧 Endpoint 绑定/上报地址/
    // 声明 iroh-data-v1 能力，三者缺一都会在这之前被别的检查点拦下（不是 clientEndpointId 相关的
    // 检查，是本测试要走到「签发成功」这个终点必须的前置条件）。
    const runEp = newEndpoint()
    await bindEndpoint(runner.runnerToken, 'runner', runner.runnerId, runEp, '/v1/runners')
    await reportRunnerAddress(runner.runnerToken, runEp.endpointId)
    markRunnerIrohCapable(runner.runnerId) // 见 helper 注释：必须在最后一次 runner 请求之后
    insertJob(project.projectId, { id: 'job_overwrite_test', status: 'running', runnerId: runner.runnerId })
    // 模拟"提交 /v1/builds 时自报了一个不同的值"（自报值不受信任，任何调用方都能在请求体里瞎填）。
    db.update(jobs).set({ clientEndpointId: 'ep_fake_selfreported_value' }).where(eq(jobs.id, 'job_overwrite_test')).run()

    const res = await call('POST', '/v1/builds/job_overwrite_test/data-capabilities', project.token, {
      clientEndpointId: devEp.endpointId,
      operations: ['job.logs'],
      dataPlaneVersion: 1,
    })
    expect(res.status).toBe(200)
    const row = db.select().from(jobs).where(eq(jobs.id, 'job_overwrite_test')).get()
    expect(row?.clientEndpointId).toBe(devEp.endpointId)
    expect(row?.clientEndpointId).not.toBe('ep_fake_selfreported_value')
  })

  // 🔴 上面那条的**对照面**（迁移 0016，2026-09-04）：同一次 capability 签发**必须不能**
  // 碰 `submitted_by_endpoint_id`。
  //
  // 【为什么这两条要放在一起】它们断言的是**同一次请求**对**两列**的相反效果。分开写会
  // 让"覆盖"和"不覆盖"各自看起来都对，而真正的契约是**它们必须分叉**——2026-09-03 排查
  // 提交归属出错，根因就是当时只有一列、它既要当"提交者"又被 capability 覆盖。
  //
  // 【为什么不是断言 `submittedByEndpointId` 不在 jobToStateColumns 的 key 里】原计划是那样，
  // 但那个函数没有 export，而且**断言 key 列表比断言真实行为弱**：它只能证明"状态迁移不写它"，
  // 证明不了"capability 路由不写它"——而后者才是 2026-09-03 真正出问题的那条路径。
  test('同一次 capability 签发不得改写 submittedByEndpointId（提交者归属必须与"最近谁申请过凭据"分叉）', async () => {
    const project = await registerProject()
    const runner = await registerRunner()
    const devEp = newEndpoint()
    await bindEndpoint(project.token, 'machine', devEp.endpointId, devEp, '/v1/devices')
    const runEp = newEndpoint()
    await bindEndpoint(runner.runnerToken, 'runner', runner.runnerId, runEp, '/v1/runners')
    await reportRunnerAddress(runner.runnerToken, runEp.endpointId)
    markRunnerIrohCapable(runner.runnerId)
    insertJob(project.projectId, { id: 'job_immutable_test', status: 'running', runnerId: runner.runnerId })
    // 提交时刻：两列同值（这正是 model-bridge 的 INSERT 块干的事——同一个自报值写两列）。
    const submitter = 'a'.repeat(64)
    db.update(jobs)
      .set({ clientEndpointId: submitter, submittedByEndpointId: submitter })
      .where(eq(jobs.id, 'job_immutable_test'))
      .run()

    // 另一台机器来拉这个 job 的日志（devEp ≠ submitter）。
    const res = await call('POST', '/v1/builds/job_immutable_test/data-capabilities', project.token, {
      clientEndpointId: devEp.endpointId,
      operations: ['job.logs'],
      dataPlaneVersion: 1,
    })
    expect(res.status).toBe(200)

    const row = db.select().from(jobs).where(eq(jobs.id, 'job_immutable_test')).get()
    // 原始事实并排打出来，再断言——两列的值必须能看见（§㊺：只打结论看不出探针坏没坏）。
    expect({ clientEndpointId: row?.clientEndpointId, submittedByEndpointId: row?.submittedByEndpointId }).toEqual({
      clientEndpointId: devEp.endpointId, // 被本次请求覆盖（既有行为，上面那条测的）
      submittedByEndpointId: submitter, // 🔴 **没有被碰过**——这才是"谁提交的"
    })
    expect(row?.submittedByEndpointId).not.toBe(devEp.endpointId)
  })
})

// docs/manager/08 方案①c：relay 别名分组展开经由 requireFreshRunnerEndpoint 同时接进
// workspace 与 job 两条签发路径（两条路由共用同一个函数，见 lib/network-endpoints.ts）。
// 分组语义本身在 lib/__tests__/relay-list.test.ts 覆盖；这里钉住"两条路由都真的接上了"，
// 防住"只在一个 route 手工展开"这种更笨的实现，以及"误把 relayUrls 塞进签名 payload"。
describe('relay 别名分组展开：workspace + job 两条路由必须都生效（docs/manager/08 方案①c）', () => {
  test('两个 HTTP 响应的 runnerEndpoint.relayUrls 都展开为 [A,B]；签名 payload 里只有 runnerEndpointId，不含 relayUrls', async () => {
    const project = await registerProject()
    const runner = await registerRunner()
    const devEp = newEndpoint()
    await bindEndpoint(project.token, 'machine', devEp.endpointId, devEp, '/v1/devices')
    const runEp = newEndpoint()
    await bindEndpoint(runner.runnerToken, 'runner', runner.runnerId, runEp, '/v1/runners')
    await reportRunnerAddress(runner.runnerToken, runEp.endpointId) // relayUrls: ['https://relay-a.example.com']
    markRunnerIrohCapable(runner.runnerId) // 必须在最后一次 runner 请求之后（见 helper 注释）
    markRunnerOnlineCompatible(runner.runnerId)

    // 把 beforeEach 种子的 relay-a 与新增的 relay-b 分进同一组（模拟同一台双网 relay 机器
    // 的两个可达地址）。
    db.update(relaysTable).set({ groupKey: 'grp-ab' }).where(eq(relaysTable.id, 'rel_test_a')).run()
    db.insert(relaysTable)
      .values({ id: 'rel_test_b', url: 'https://relay-b.example.com/', addedAt: now(), addedBy: 'test', groupKey: 'grp-ab' })
      .run()

    db.insert(workspaces)
      .values({ runnerId: runner.runnerId, projectId: project.projectId, project: 'proj', workspaceTag: 'wst_a', bytes: 0, lastBuildAt: now() })
      .run()
    insertJob(project.projectId, { id: 'job_relay_alias', status: 'running', runnerId: runner.runnerId })

    const wsRes = await call('POST', '/v1/network/workspace-capabilities', project.token, {
      project: 'proj',
      clientEndpointId: devEp.endpointId,
      operations: ['sync.manifest'],
      dataPlaneVersion: 1,
    })
    expect(wsRes.status).toBe(200)
    expect([...wsRes.json.runnerEndpoint.relayUrls].sort()).toEqual([
      'https://relay-a.example.com',
      'https://relay-b.example.com/',
    ])

    const jobRes = await call('POST', '/v1/builds/job_relay_alias/data-capabilities', project.token, {
      clientEndpointId: devEp.endpointId,
      operations: ['job.logs'],
      dataPlaneVersion: 1,
    })
    expect(jobRes.status).toBe(200)
    expect([...jobRes.json.runnerEndpoint.relayUrls].sort()).toEqual([
      'https://relay-a.example.com',
      'https://relay-b.example.com/',
    ])

    // 签名 payload 只解码、不验签（这里只关心结构，不重复测签名本身）：两条路由都只签了
    // runnerEndpointId 这一个 endpoint id 字符串，relayUrls 展开结果绝不能混进被签名保护
    // 的 payload——展开只发生在响应体里明文的 runnerEndpoint 字段。
    for (const capability of [wsRes.json.capability, jobRes.json.capability]) {
      const payloadB64 = capability.split('.')[1]
      const payload = JSON.parse(Buffer.from(payloadB64, 'base64url').toString('utf8'))
      expect(payload.runnerEndpointId).toBe(runEp.endpointId)
      expect(Object.hasOwn(payload, 'relayUrls')).toBe(false)
    }

    // DB 里 runner 的原始上报事实不受污染——展开只在响应这一刻发生。
    const runnerRow = db.select().from(runners).where(eq(runners.id, runner.runnerId)).get()
    expect(runnerRow?.irohEndpointAddr?.relayUrls).toEqual(['https://relay-a.example.com'])
  })
})
