// manager/src/__tests__/runner-deploy-grace.test.ts
//
// 验证方案 A（POST/DELETE /api/runners/:id/maintenance）+ 方案 B（POST /v1/runners/shutting-down）
// 的全链路 HTTP 行为：参数校验、调度摘除（online=false）、同 epoch 反证不清除、高 epoch 自动清除、
// native/docker 双路径清理、禁用清空与手动解除。

import type Database from 'better-sqlite3'
import type { Hono } from 'hono'
import { afterEach, beforeEach, describe, expect, test, vi } from 'vitest'
import { eq } from 'drizzle-orm'
import { createApp } from '../app.ts'
import { closeDb, openDb, type Db } from '../db/client.ts'
import { projects as projectsTable, runners as runnersTable, tokens as tokensTable } from '../db/schema.ts'
import type { Config } from '../lib/config.ts'
import {
  NATIVE_CONTROL_PROTOCOL,
  RUNNER_NATIVE_PROTOCOL_DIGEST_HEADER,
  RUNNER_NATIVE_PROTOCOL_MIN_PEER_REVISION_HEADER,
  RUNNER_NATIVE_PROTOCOL_REVISION_HEADER,
} from '../lib/native-protocol.ts'
import { nativeFactsHash } from '../lib/native.ts'
import { hashToken } from '../lib/token.ts'

const BOOTSTRAP_KEY = 'grace-bootstrap-key'
const BASE_TIME = 1_800_000_000_000

let sqlite: Database.Database
let db: Db
let app: Hono

beforeEach(() => {
  vi.useFakeTimers()
  vi.setSystemTime(BASE_TIME)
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

async function call(
  method: string,
  path: string,
  opts: { token?: string; cookie?: string; body?: unknown; extraHeaders?: Record<string, string> } = {},
) {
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

async function loginAdmin() {
  const res = await call('POST', '/api/session', { body: { token: BOOTSTRAP_KEY } })
  expect(res.status).toBe(200)
  return res.headers.get('set-cookie')!.split(';')[0]!
}

function createProject(name = 'grace-proj') {
  const projectId = `prj_${name}`
  const token = `fgp_${name}`
  db.insert(projectsTable).values({ id: projectId, name, state: 'active', createdAt: Date.now() }).run()
  db.insert(tokensTable)
    .values({ id: `tok_${name}`, kind: 'project', role: 'admin', hash: hashToken(token), projectId, createdAt: Date.now() })
    .run()
  return { projectId, token }
}

async function registerDockerRunner(name = 'runner-linux-1') {
  const res = await call('POST', '/v1/runners/register', {
    token: BOOTSTRAP_KEY,
    body: { name, hostname: `${name}.local`, httpUrl: 'http://127.0.0.1:7979', labels: [], maxConcurrent: 1, workspaceRoot: '/srv/forge' },
  })
  expect(res.status).toBe(200)
  return res.json as { runnerId: string; runnerToken: string }
}

async function dockerHeartbeat(runnerToken: string, epoch: number) {
  return call('POST', '/v1/runners/heartbeat', {
    token: runnerToken,
    body: { epoch, activeJobs: [], diskFreePct: 50, diskTotalBytes: 1_000_000_000 },
  })
}

function nativeHeaders() {
  return {
    [RUNNER_NATIVE_PROTOCOL_DIGEST_HEADER]: NATIVE_CONTROL_PROTOCOL.digest,
    [RUNNER_NATIVE_PROTOCOL_REVISION_HEADER]: String(NATIVE_CONTROL_PROTOCOL.revision),
    [RUNNER_NATIVE_PROTOCOL_MIN_PEER_REVISION_HEADER]: String(NATIVE_CONTROL_PROTOCOL.minPeerRevision),
  }
}

function sampleNativeFacts() {
  const base = {
    factRevision: 1,
    factsHash: '',
    observedAt: Date.now(),
    osVersion: 'macOS 26.0',
    osBuild: '25A123',
    arch: 'arm64' as const,
    executorCapability: 'native-v1' as const,
    developerDirSlot: 'xcode-17c519',
    xcodeVersion: '26.3',
    xcodeBuildVersion: '17C519',
    sdkCanonicalName: 'iphoneos',
    sdkProductVersion: '26.2',
    sdkProductBuildVersion: '23C71',
    simulatorRuntimeInstalled: true,
    metalToolchainInstalled: true,
    ruby: { ready: true, version: '3.2.10' },
    cocoaPods: { ready: true, version: '1.16.2' },
    signing: { ready: true, certificateFingerprint: 'abcd', profilesDigest: 'sha256:' + 'a'.repeat(64) },
    preflightHealth: 'healthy' as const,
    nativeTargetCatalogRevision: 'ios-catalog-v1',
    wrapperDigests: [{ target: 'ios.preflight' as const, digest: 'sha256:' + '1'.repeat(64) }],
    brokerBuildIdentity: 'forge-broker/1',
  }
  return { ...base, factsHash: nativeFactsHash(base as any) }
}

describe('部署维护窗口（/api/runners/:id/maintenance）与优雅退出宽限（/v1/runners/shutting-down）', () => {
  test('POST/DELETE /api/runners/:id/maintenance 参数校验、404、退役 409 与提前手工解除', async () => {
    const cookie = await loginAdmin()
    const runner = await registerDockerRunner('runner-val')

    // 参数边界校验：durationSeconds < 30 或 > 3600 返回 400
    expect(
      (await call('POST', `/api/runners/${runner.runnerId}/maintenance`, { cookie, body: { durationSeconds: 29 } })).status,
    ).toBe(400)
    expect(
      (await call('POST', `/api/runners/${runner.runnerId}/maintenance`, { cookie, body: { durationSeconds: 3601 } })).status,
    ).toBe(400)

    // 不存在的 runner 返回 404
    expect((await call('POST', '/api/runners/run_missing/maintenance', { cookie, body: {} })).status).toBe(404)
    expect((await call('DELETE', '/api/runners/run_missing/maintenance', { cookie })).status).toBe(404)

    // 正常开启（默认 durationSeconds=300）
    const enableRes = await call('POST', `/api/runners/${runner.runnerId}/maintenance`, {
      cookie,
      body: { reason: '升级 runner 镜像' },
    })
    expect(enableRes.status).toBe(200)
    expect(enableRes.json).toEqual({
      maintenanceUntil: BASE_TIME + 300_000,
      maintenanceReason: '升级 runner 镜像',
      maintenanceStartEpoch: 0,
    })

    // 手动提前结束
    const delRes = await call('DELETE', `/api/runners/${runner.runnerId}/maintenance`, { cookie })
    expect(delRes.status).toBe(200)
    const listAfterDel = await call('GET', '/api/runners', { cookie })
    const item = (listAfterDel.json.items as Array<Record<string, unknown>>).find((r) => r.id === runner.runnerId)!
    expect(item.maintenanceUntil).toBeNull()
    expect(item.maintenanceReason).toBeNull()

    // 已退役的 runner 返回 409 WRONG_STATE
    db.update(runnersTable).set({ retiredAt: BASE_TIME }).where(eq(runnersTable.id, runner.runnerId)).run()
    const retiredRes = await call('POST', `/api/runners/${runner.runnerId}/maintenance`, { cookie, body: {} })
    expect(retiredRes.status).toBe(409)
  })

  test('维护期内暂停调度（online:false）；同 epoch 心跳反证不清除，严格更高 epoch 心跳自动清除并恢复领活', async () => {
    const cookie = await loginAdmin()
    const proj = createProject('sched-proj')
    const runner = await registerDockerRunner('runner-sched')
    expect((await dockerHeartbeat(runner.runnerToken, 2)).status).toBe(200)

    // 开启维护窗口，当前 epoch 为 2
    const mRes = await call('POST', `/api/runners/${runner.runnerId}/maintenance`, {
      cookie,
      body: { durationSeconds: 300, reason: 'rolling deploy' },
    })
    expect(mRes.status).toBe(200)
    expect(mRes.json.maintenanceStartEpoch).toBe(2)

    // 管理页与项目视角列表均显示 online=false，且带维护字段
    const adminList = await call('GET', '/api/runners', { cookie })
    const runnerItem = (adminList.json.items as Array<Record<string, unknown>>).find((r) => r.id === runner.runnerId)!
    expect(runnerItem.online).toBe(false)
    expect(runnerItem.maintenanceUntil).toBe(BASE_TIME + 300_000)
    expect(runnerItem.maintenanceReason).toBe('rolling deploy')

    const projList = await call('GET', '/v1/runners', { token: proj.token })
    expect(projList.status).toBe(200)
    expect(projList.json.items[0].online).toBe(false)

    // 提交任务：维护期不参与调度，不会被分配到这台 runner（runner=null, status=waiting）
    const submitBody = {
      project: 'sched-proj',
      command: ['echo', 'hi'],
      artifacts: [],
      imageTag: 'img:latest',
      config: { mounts: [], dockerArgs: {}, env: {}, sync: { exclude: [] }, image: { source: 'registry', image: 'img:latest' } },
    }
    const buildWhileMaint = await call('POST', '/v1/builds', { token: proj.token, body: submitBody })
    expect(buildWhileMaint.status).toBe(200)
    expect(buildWhileMaint.json.status).toBe('waiting')
    expect(buildWhileMaint.json.runner).toBeNull()

    // 反证：旧进程退出临界期仍发出同 epoch=2 心跳，绝不能误清维护窗口，新任务仍不调度给它
    vi.setSystemTime(BASE_TIME + 15_000)
    expect((await dockerHeartbeat(runner.runnerToken, 2)).status).toBe(200)

    const afterSameEpoch = await call('GET', '/api/runners', { cookie })
    const afterSameItem = (afterSameEpoch.json.items as Array<Record<string, unknown>>).find(
      (r) => r.id === runner.runnerId,
    )!
    expect(afterSameItem.online).toBe(false)
    expect(afterSameItem.maintenanceUntil).toBe(BASE_TIME + 300_000)

    const buildAfterSameEpoch = await call('POST', '/v1/builds', { token: proj.token, body: submitBody })
    expect(buildAfterSameEpoch.status).toBe(200)
    expect(buildAfterSameEpoch.json.runner).toBeNull()

    // 正向：新进程携带严格更高 epoch=3 心跳到来，自动清除维护窗口并恢复调度分配
    vi.setSystemTime(BASE_TIME + 25_000)
    expect((await dockerHeartbeat(runner.runnerToken, 3)).status).toBe(200)

    const afterHigherEpoch = await call('GET', '/api/runners', { cookie })
    const recoveredItem = (afterHigherEpoch.json.items as Array<Record<string, unknown>>).find(
      (r) => r.id === runner.runnerId,
    )!
    expect(recoveredItem.online).toBe(true)
    expect(recoveredItem.maintenanceUntil).toBeNull()
    expect(recoveredItem.maintenanceReason).toBeNull()

    const buildAfterRecover = await call('POST', '/v1/builds', { token: proj.token, body: submitBody })
    expect(buildAfterRecover.status).toBe(200)
    expect(buildAfterRecover.json.runner?.id).toBe(runner.runnerId)
  })

  test('PATCH /api/runners/:id 禁用时自动清空维护/宽限字段；到期后自动投影为 null 并在心跳时清理', async () => {
    const cookie = await loginAdmin()
    const runner = await registerDockerRunner('runner-disable')
    await dockerHeartbeat(runner.runnerToken, 1)
    await call('POST', `/api/runners/${runner.runnerId}/maintenance`, { cookie, body: { durationSeconds: 60, reason: 'ops' } })
    await call('POST', '/v1/runners/shutting-down', { token: runner.runnerToken, body: { epoch: 1, reason: 'sigterm', graceSeconds: 180 } })

    const patchRes = await call('PATCH', `/api/runners/${runner.runnerId}`, {
      cookie,
      body: { state: 'disabled', reason: '排查停机' },
    })
    expect(patchRes.status).toBe(200)

    const row = db
      .select({
        maintenanceUntil: runnersTable.maintenanceUntil,
        maintenanceReason: runnersTable.maintenanceReason,
        gracefulShutdownUntil: runnersTable.gracefulShutdownUntil,
      })
      .from(runnersTable)
      .where(eq(runnersTable.id, runner.runnerId))
      .get()!
    expect(row).toEqual({ maintenanceUntil: null, maintenanceReason: null, gracefulShutdownUntil: null })

    // 再次启用并设置 60s 维护期，推进时间到过期后确认视图与同 epoch 清理逻辑
    await call('PATCH', `/api/runners/${runner.runnerId}`, { cookie, body: { state: 'active' } })
    await call('POST', `/api/runners/${runner.runnerId}/maintenance`, { cookie, body: { durationSeconds: 60, reason: 'brief' } })
    vi.setSystemTime(BASE_TIME + 65_000)

    const expiredList = await call('GET', '/api/runners', { cookie })
    const expiredItem = (expiredList.json.items as Array<Record<string, unknown>>).find((r) => r.id === runner.runnerId)!
    expect(expiredItem.maintenanceUntil).toBeNull()
    expect(expiredItem.maintenanceReason).toBeNull()

    // 过期后的心跳（即使同 epoch=1）也应顺带清理已过期的 DB 列
    await dockerHeartbeat(runner.runnerToken, 1)
    const clearedRow = db
      .select({ maintenanceUntil: runnersTable.maintenanceUntil })
      .from(runnersTable)
      .where(eq(runnersTable.id, runner.runnerId))
      .get()!
    expect(clearedRow.maintenanceUntil).toBeNull()
  })

  test('POST /v1/runners/shutting-down（Docker & Native）：旧 epoch 不覆盖、同 epoch 心跳不清除、高 epoch 双路径心跳自动清除', async () => {
    const cookie = await loginAdmin()
    const docker = await registerDockerRunner('docker-grace')
    expect((await dockerHeartbeat(docker.runnerToken, 4)).status).toBe(200)

    // 反证：过时 epoch=3 的退出通知不应覆盖当前 epoch=4
    const staleNotice = await call('POST', '/v1/runners/shutting-down', {
      token: docker.runnerToken,
      body: { epoch: 3, reason: 'sigterm', graceSeconds: 180 },
    })
    expect(staleNotice.status).toBe(200)
    let listRes = await call('GET', '/api/runners', { cookie })
    let dockerItem = (listRes.json.items as Array<Record<string, unknown>>).find((r) => r.id === docker.runnerId)!
    expect(dockerItem.gracefulShutdownUntil).toBeNull()
    expect(dockerItem.online).toBe(true)

    // 正常 epoch=4 的退出通知：设置 180s 宽限并立即 online=false
    const validNotice = await call('POST', '/v1/runners/shutting-down', {
      token: docker.runnerToken,
      body: { epoch: 4, reason: 'sigterm', graceSeconds: 180 },
    })
    expect(validNotice.status).toBe(200)
    expect(validNotice.json.graceUntil).toBe(BASE_TIME + 180_000)

    listRes = await call('GET', '/api/runners', { cookie })
    dockerItem = (listRes.json.items as Array<Record<string, unknown>>).find((r) => r.id === docker.runnerId)!
    expect(dockerItem.gracefulShutdownUntil).toBe(BASE_TIME + 180_000)
    expect(dockerItem.online).toBe(false)

    // 反证：同 epoch=4 心跳不清除优雅退出宽限
    await dockerHeartbeat(docker.runnerToken, 4)
    listRes = await call('GET', '/api/runners', { cookie })
    dockerItem = (listRes.json.items as Array<Record<string, unknown>>).find((r) => r.id === docker.runnerId)!
    expect(dockerItem.gracefulShutdownUntil).toBe(BASE_TIME + 180_000)
    expect(dockerItem.online).toBe(false)

    // 更高 epoch=5 Docker 心跳自动清除宽限
    await dockerHeartbeat(docker.runnerToken, 5)
    listRes = await call('GET', '/api/runners', { cookie })
    dockerItem = (listRes.json.items as Array<Record<string, unknown>>).find((r) => r.id === docker.runnerId)!
    expect(dockerItem.gracefulShutdownUntil).toBeNull()
    expect(dockerItem.online).toBe(true)

    // Native v2 runner 同样适用维护期/优雅退出及 /v2/runners/heartbeat 高 epoch 自动清除
    const nativeReg = await call('POST', '/v2/runners/register', {
      token: BOOTSTRAP_KEY,
      extraHeaders: nativeHeaders(),
      body: { name: 'mac-native-grace', hostname: 'mac-native', httpUrl: 'http://127.0.0.1:8999', labels: [], maxConcurrent: 1, workspaceRoot: '/srv/forge-native' },
    })
    expect(nativeReg.status).toBe(200)
    const nativeRunner = nativeReg.json as { runnerId: string; runnerToken: string }
    const snapshot = sampleNativeFacts()

    expect(
      (
        await call('POST', '/v2/runners/heartbeat', {
          token: nativeRunner.runnerToken,
          extraHeaders: nativeHeaders(),
          body: { epoch: 2, facts: snapshot, fencedExecutionIds: [] },
        })
      ).status,
    ).toBe(200)

    expect(
      (
        await call('POST', '/v1/runners/shutting-down', {
          token: nativeRunner.runnerToken,
          body: { epoch: 2, reason: 'sigterm', graceSeconds: 180 },
        })
      ).status,
    ).toBe(200)

    // 同 epoch=2 native 心跳不清除
    await call('POST', '/v2/runners/heartbeat', {
      token: nativeRunner.runnerToken,
      extraHeaders: nativeHeaders(),
      body: { epoch: 2, facts: snapshot, fencedExecutionIds: [] },
    })
    listRes = await call('GET', '/api/runners', { cookie })
    let nativeItem = (listRes.json.items as Array<Record<string, unknown>>).find((r) => r.id === nativeRunner.runnerId)!
    expect(nativeItem.online).toBe(false)
    expect(nativeItem.gracefulShutdownUntil).toBe(BASE_TIME + 180_000)

    // 更高 epoch=3 native 心跳自动清除
    await call('POST', '/v2/runners/heartbeat', {
      token: nativeRunner.runnerToken,
      extraHeaders: nativeHeaders(),
      body: { epoch: 3, facts: snapshot, fencedExecutionIds: [] },
    })
    listRes = await call('GET', '/api/runners', { cookie })
    nativeItem = (listRes.json.items as Array<Record<string, unknown>>).find((r) => r.id === nativeRunner.runnerId)!
    expect(nativeItem.online).toBe(true)
    expect(nativeItem.gracefulShutdownUntil).toBeNull()
  })
})
