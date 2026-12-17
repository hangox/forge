// manager/src/__tests__/native-v2.test.ts
//
// v2 native 的边界回归：不是只测“新端全家桶能跑”，还要反证旧 v1 Docker runner 不会吞 native
// job、缺 Simulator runtime/Metal/Pods/Ruby/signing 的事实不能被 labels 伪装过去，以及 facts 漂移
// 后旧 assignment 绝不会继续执行。

import type Database from 'better-sqlite3'
import { afterEach, beforeEach, describe, expect, test } from 'vitest'
import { eq } from 'drizzle-orm'
import { createApp } from '../app.ts'
import { closeDb, openDb, type Db } from '../db/client.ts'
import { nativeJobs, projects, runners, tokens } from '../db/schema.ts'
import type { Config } from '../lib/config.ts'
import { hashToken } from '../lib/token.ts'
import { now } from '../lib/time.ts'
import {
  NATIVE_CONTROL_PROTOCOL,
  RUNNER_NATIVE_PROTOCOL_DIGEST_HEADER,
  RUNNER_NATIVE_PROTOCOL_MIN_PEER_REVISION_HEADER,
  RUNNER_NATIVE_PROTOCOL_REVISION_HEADER,
} from '../lib/native-protocol.ts'
import { nativeFactsHash } from '../lib/native.ts'

const BOOTSTRAP_KEY = 'native-v2-bootstrap'

let sqlite: Database.Database
let db: Db
let app: ReturnType<typeof createApp>['app']

beforeEach(() => {
  const opened = openDb(':memory:')
  sqlite = opened.sqlite
  db = opened.db
  const config: Config = { port: 0, dbPath: ':memory:', bootstrapKey: BOOTSTRAP_KEY, protocolCompatibility: 'observe' }
  ;({ app } = createApp(db, config))
})

afterEach(() => closeDb(sqlite))

function nativeControlHeaders(): Record<string, string> {
  return {
    [RUNNER_NATIVE_PROTOCOL_DIGEST_HEADER]: NATIVE_CONTROL_PROTOCOL.digest,
    [RUNNER_NATIVE_PROTOCOL_REVISION_HEADER]: String(NATIVE_CONTROL_PROTOCOL.revision),
    [RUNNER_NATIVE_PROTOCOL_MIN_PEER_REVISION_HEADER]: String(NATIVE_CONTROL_PROTOCOL.minPeerRevision),
  }
}

async function call(method: string, path: string, opts: { token?: string; body?: unknown; nativeProtocol?: boolean; extraHeaders?: Record<string, string> } = {}) {
  const headers: Record<string, string> = { ...opts.extraHeaders }
  if (opts.token) headers.Authorization = `Bearer ${opts.token}`
  if (opts.body !== undefined) headers['Content-Type'] = 'application/json'
  if (opts.nativeProtocol !== false && (path.startsWith('/v2/runners') || path.startsWith('/v2/jobs'))) {
    Object.assign(headers, nativeControlHeaders())
  }
  const response = await app.request(path, {
    method,
    headers,
    body: opts.body === undefined ? undefined : JSON.stringify(opts.body),
  })
  const text = await response.text()
  return { status: response.status, json: text ? JSON.parse(text) : null }
}

/** succeeded 终态必须携带的同源 manifest：路径落在 execution-scoped staging 下。 */
function succeededManifest(jobId: string, executionId: string, factsHash: string, sourceDigest: string | null) {
  const stagingRoot = '/srv/forge-native/artifacts'
  return {
    version: 1 as const,
    jobId,
    executionId,
    sourceDigest,
    factsHash,
    stagingRoot,
    artifacts: [
      {
        path: `${stagingRoot}/${jobId}/${executionId}/forge_ios.app`,
        type: 'dir' as const,
        sizeBytes: 123,
        treeSha256: 'a'.repeat(64),
        executableSha256: null,
        architectures: null,
        symlinkTarget: null,
      },
    ],
  }
}

function facts(overrides: Record<string, unknown> = {}) {
  const base = {
    factRevision: 1,
    factsHash: '',
    observedAt: 1_700_000_000_000,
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
    wrapperDigests: [
      { target: 'ios.preflight' as const, digest: 'sha256:' + '1'.repeat(64) },
      { target: 'ios.simulator-build' as const, digest: 'sha256:' + '2'.repeat(64) },
      { target: 'ios.unsigned-device-build' as const, digest: 'sha256:' + '3'.repeat(64) },
      { target: 'ios.device-build' as const, digest: 'sha256:' + '4'.repeat(64) },
      { target: 'ios.archive' as const, digest: 'sha256:' + '5'.repeat(64) },
      { target: 'ios.export-development' as const, digest: 'sha256:' + '6'.repeat(64) },
    ],
    brokerBuildIdentity: 'forge-broker/1',
    ...overrides,
  }
  return { ...base, factsHash: nativeFactsHash(base as any) }
}

function registerProject(name = 'native-project', scopes: string[] = []) {
  const projectId = `prj_${name}`
  const token = `fgp_${name}`
  const tokenId = `tok_${name}`
  db.insert(projects)
    .values({
      id: projectId,
      name,
      state: 'active',
      createdAt: now(),
      allowedExecutorKinds: ['native'],
      allowedNativeTargets: ['ios.preflight', 'ios.simulator-build', 'ios.unsigned-device-build', 'ios.device-build', 'ios.archive', 'ios.export-development'],
      allowUnsignedNative: true,
      allowSigning: true,
    })
    .run()
  db.insert(tokens)
    .values({ id: tokenId, kind: 'project', role: 'admin', hash: hashToken(token), projectId, actionScopes: scopes, createdAt: now() })
    .run()
  return { projectId, token, tokenId }
}

async function registerNativeRunner(name = 'mac-native') {
  const result = await call('POST', '/v2/runners/register', {
    token: BOOTSTRAP_KEY,
    body: { name, hostname: name, httpUrl: 'http://127.0.0.1:8999', labels: ['pretend-ready'], maxConcurrent: 1, workspaceRoot: '/srv/forge-native' },
  })
  expect(result.status).toBe(200)
  return result.json as { runnerId: string; runnerToken: string }
}

async function heartbeatNative(
  runnerToken: string,
  snapshot = facts(),
  epoch = 1,
  fencedExecutionIds: string[] = [],
) {
  return call('POST', '/v2/runners/heartbeat', { token: runnerToken, body: { epoch, facts: snapshot, fencedExecutionIds } })
}

describe('native v2 isolation and facts admission', () => {
  test('v1 enforce classification ignores an online native runner and its missing Docker headers', async () => {
    ;({ app } = createApp(db, { port: 0, dbPath: ':memory:', bootstrapKey: BOOTSTRAP_KEY, protocolCompatibility: 'enforce' }))
    const project = registerProject('v1-isolation')
    const native = await registerNativeRunner('native-only')
    expect((await heartbeatNative(native.runnerToken)).status).toBe(200)

    const legacy = await call('POST', '/v1/builds', {
      token: project.token,
      body: {
        project: 'v1-isolation',
        command: ['gradle', 'build'],
        artifacts: [],
        imageTag: 'image:tag',
        config: { mounts: [], dockerArgs: {}, env: {}, sync: { exclude: [] }, image: { source: 'registry', image: 'image:tag' } },
      },
    })

    // native runner 的 v2 traffic 不得把 v1 enforce 改写成 RUNNER_PROTOCOL_INCOMPATIBLE/
    // RUNNER_CAPABILITY_UNSUPPORTED；v1 保留既有 waiting 语义，但 native runner 不得领取它。
    expect(legacy.status).toBe(200)
    expect(legacy.json.status).toBe('waiting')
    const legacyNext = await call('GET', '/v1/runners/jobs/next?wait=1', { token: native.runnerToken })
    expect(legacyNext.status).toBe(204)
  })

  test('native v2 requires independent version headers and returns manager negotiation headers', async () => {
    const rejected = await call('POST', '/v2/runners/register', {
      token: BOOTSTRAP_KEY,
      nativeProtocol: false,
      body: { name: 'missing-native-version', hostname: 'm', httpUrl: 'http://127.0.0.1:8999', labels: [], maxConcurrent: 1, workspaceRoot: '/srv/forge-native' },
    })
    expect(rejected.status).toBe(409)
    expect(rejected.json.code).toBe('NATIVE_PROTOCOL_INCOMPATIBLE')

    const response = await app.request('/v2/runners/register', {
      method: 'POST',
      headers: { Authorization: `Bearer ${BOOTSTRAP_KEY}`, 'Content-Type': 'application/json', ...nativeControlHeaders() },
      body: JSON.stringify({ name: 'versioned-native', hostname: 'm', httpUrl: 'http://127.0.0.1:8999', labels: [], maxConcurrent: 1, workspaceRoot: '/srv/forge-native' }),
    })
    expect(response.status).toBe(200)
    expect(response.headers.get('x-forge-manager-native-control-protocol-digest')).toBe(NATIVE_CONTROL_PROTOCOL.digest)
    expect(response.headers.get('x-forge-manager-native-control-protocol-revision')).toBe(String(NATIVE_CONTROL_PROTOCOL.revision))
  })

  test('simulator build requires install-host architecture and runner runtime facts', async () => {
    const project = registerProject('simulator-facts')
    const native = await registerNativeRunner('runtime-missing')
    const incomplete = facts({ simulatorRuntimeInstalled: false, metalToolchainInstalled: false })
    expect((await heartbeatNative(native.runnerToken, incomplete)).status).toBe(200)

    const missingArch = await call('POST', '/v2/native-builds', {
      token: project.token,
      body: { project: 'simulator-facts', target: 'ios.simulator-build' },
    })
    expect(missingArch.status).toBe(400)
    expect(missingArch.json.code).toBe('INVALID_BODY')

    const noRuntime = await call('POST', '/v2/native-builds', {
      token: project.token,
      body: { project: 'simulator-facts', target: 'ios.simulator-build', simulatorHostArch: 'arm64' },
    })
    expect(noRuntime.status).toBe(503)
    expect(noRuntime.json.code).toBe('NO_COMPATIBLE_NATIVE_RUNNER')
  })

  test('export-development requires a signing-scoped project token', async () => {
    const ordinary = registerProject('signing-scope')
    const native = await registerNativeRunner('signed-mac')
    expect((await heartbeatNative(native.runnerToken)).status).toBe(200)

    const forbidden = await call('POST', '/v2/native-builds', {
      token: ordinary.token,
      body: { project: 'signing-scope', target: 'ios.export-development' },
    })
    expect(forbidden.status).toBe(403)
    expect(forbidden.json.code).toBe('NATIVE_SIGNING_SCOPE_REQUIRED')

    db.update(tokens).set({ actionScopes: ['ios.export-development'] }).where(eq(tokens.id, ordinary.tokenId)).run()
    const allowed = await call('POST', '/v2/native-builds', {
      token: ordinary.token,
      body: { project: 'signing-scope', target: 'ios.export-development' },
    })
    expect(allowed.status).toBe(200)
    expect(allowed.json.status).toBe('leased')
  })

  test('unchanged facts heartbeat preserves an active native execution', async () => {
    const project = registerProject('facts-stable')
    const native = await registerNativeRunner('stable-facts-mac')
    const snapshot = facts()
    expect((await heartbeatNative(native.runnerToken, snapshot, 1)).status).toBe(200)

    const submitted = await call('POST', '/v2/native-builds', {
      token: project.token,
      body: { project: 'facts-stable', target: 'ios.simulator-build', simulatorHostArch: 'arm64' },
    })
    const spec = await call('GET', '/v2/jobs/next', { token: native.runnerToken })
    expect(spec.status).toBe(200)
    expect((await heartbeatNative(native.runnerToken, snapshot, 1)).status).toBe(200)

    const row = db.select().from(nativeJobs).where(eq(nativeJobs.id, submitted.json.jobId)).get()
    expect(row?.status).toBe('assigned')
  })

  test('facts drift before execution creation does not wait for an impossible fence ack', async () => {
    const project = registerProject('prestart-drift')
    const native = await registerNativeRunner('prestart-drift-mac')
    const initialFacts = facts()
    expect((await heartbeatNative(native.runnerToken, initialFacts, 1)).status).toBe(200)

    // A 仅 lease，尚未 GET /next，因此 executionId=null、宿主没有任何可停止的 payload。
    const first = await call('POST', '/v2/native-builds', {
      token: project.token,
      body: { project: 'prestart-drift', target: 'ios.simulator-build', simulatorHostArch: 'arm64' },
    })
    const second = await call('POST', '/v2/native-builds', {
      token: project.token,
      body: { project: 'prestart-drift', target: 'ios.simulator-build', simulatorHostArch: 'arm64' },
    })
    expect(first.json.status).toBe('leased')
    expect(second.json.status).toBe('waiting')

    const driftedFacts = facts({ nativeTargetCatalogRevision: 'ios-catalog-v2' })
    const drift = await heartbeatNative(native.runnerToken, driftedFacts, 1)
    expect(drift.json.fenceExecutions).toEqual([])

    const abandoned = db.select().from(nativeJobs).where(eq(nativeJobs.id, first.json.jobId)).get()
    const promoted = db.select().from(nativeJobs).where(eq(nativeJobs.id, second.json.jobId)).get()
    expect(abandoned?.status).toBe('failed')
    expect(abandoned?.executionId).toBeNull()
    // ✅ 这里保持 `.not.toBeNull()` 是有意的，**别"统一形态"改成 toBeDefined**：
    // 上面两行已经断言了 `abandoned` 存在（若它 undefined，`expect(undefined).toBe('failed')` 会红），
    // 所以 `abandoned?.fenceAckAt` 此刻不可能是 undefined。
    // ⚠️ 判据：`not.toBeNull()` 只在静态类型不含 `undefined` 时才成立。**本行属于"被上一行兜住"
    // 而不是"类型安全"**——改动上方两行时，这里要跟着复核。
    expect(abandoned?.fenceAckAt).not.toBeNull()
    expect(promoted?.status).toBe('leased')
    expect((await call('GET', '/v2/jobs/next', { token: native.runnerToken })).status).toBe(200)
  })

  test('facts drift fences an active execution instead of only changing its DB row', async () => {
    const project = registerProject('facts-fence')
    const native = await registerNativeRunner('fence-mac')
    const initialFacts = facts()
    expect((await heartbeatNative(native.runnerToken, initialFacts, 1)).status).toBe(200)

    const submitted = await call('POST', '/v2/native-builds', {
      token: project.token,
      body: { project: 'facts-fence', target: 'ios.simulator-build', simulatorHostArch: 'arm64' },
    })
    const assigned = await call('GET', '/v2/jobs/next', { token: native.runnerToken })
    expect(assigned.status).toBe(200)
    const waiting = await call('POST', '/v2/native-builds', {
      token: project.token,
      body: { project: 'facts-fence', target: 'ios.simulator-build', simulatorHostArch: 'arm64' },
    })
    expect(waiting.json.status).toBe('waiting')

    const driftedFacts = facts({ nativeTargetCatalogRevision: 'ios-catalog-v2' })
    const drift = await heartbeatNative(native.runnerToken, driftedFacts, 1)
    expect(drift.status).toBe(200)
    expect(drift.json.fenceExecutions).toEqual([{ jobId: submitted.json.jobId, executionId: assigned.json.executionId }])

    // heartbeat 本身是 drift 的收敛点：不等下一次 jobs/next 才发现旧 execution 已失效。
    const row = db.select().from(nativeJobs).where(eq(nativeJobs.id, submitted.json.jobId)).get()
    expect(row?.status).toBe('failed')
    expect(row?.errorCode).toBe('RUNNER_ENV_CHANGED')

    // 若首次响应丢失，下一次 heartbeat 必须重发同一 fence。未确认时旧 payload 仍占槽，第二个
    // waiting job 不能被新 lease，更不能让同一 runner 领到第二份 spec。
    const repeated = await heartbeatNative(native.runnerToken, driftedFacts, 1)
    expect(repeated.json.fenceExecutions).toEqual([{ jobId: submitted.json.jobId, executionId: assigned.json.executionId }])
    const beforeAck = db.select().from(nativeJobs).where(eq(nativeJobs.id, waiting.json.jobId)).get()
    expect(beforeAck?.status).toBe('waiting')
    expect((await call('GET', '/v2/jobs/next', { token: native.runnerToken })).status).toBe(204)

    // runner 只在真正停止 payload 后确认；同一 transaction 才释放槽并 promotion。
    const acknowledged = await heartbeatNative(native.runnerToken, driftedFacts, 1, [assigned.json.executionId])
    expect(acknowledged.json.fenceExecutions).toEqual([])
    const afterAck = db.select().from(nativeJobs).where(eq(nativeJobs.id, waiting.json.jobId)).get()
    expect(afterAck?.status).toBe('leased')
    expect((await call('GET', '/v2/jobs/next', { token: native.runnerToken })).status).toBe(200)

    const stale = await call('POST', `/v2/jobs/${submitted.json.jobId}/result`, {
      token: native.runnerToken,
      body: { executionId: assigned.json.executionId, epoch: assigned.json.selectedRunnerEpoch, factsHash: assigned.json.selectedFactsHash, status: 'succeeded', error: null, manifest: succeededManifest(submitted.json.jobId, assigned.json.executionId, assigned.json.selectedFactsHash, null) },
    })
    expect(stale.status).toBe(200)
    expect(stale.json).toMatchObject({ accepted: false, stale: true, finalStatus: 'failed' })
  })

  test('leased job is rejected before spec delivery when its submitting token is revoked', async () => {
    const project = registerProject('lease-revoke')
    const native = await registerNativeRunner('lease-revoke-mac')
    expect((await heartbeatNative(native.runnerToken)).status).toBe(200)
    const submitted = await call('POST', '/v2/native-builds', {
      token: project.token,
      body: { project: 'lease-revoke', target: 'ios.simulator-build', simulatorHostArch: 'arm64' },
    })
    expect(submitted.json.status).toBe('leased')

    db.update(tokens).set({ revokedAt: now() }).where(eq(tokens.id, project.tokenId)).run()
    const next = await call('GET', '/v2/jobs/next', { token: native.runnerToken })
    expect(next.status).toBe(204)
    const row = db.select().from(nativeJobs).where(eq(nativeJobs.id, submitted.json.jobId)).get()
    expect(row?.status).toBe('failed')
    expect(row?.errorCode).toBe('NATIVE_AUTHORIZATION_REVOKED')
  })

  test('leased job is rejected before spec delivery when its runner is disabled', async () => {
    const project = registerProject('lease-disabled')
    const native = await registerNativeRunner('lease-disabled-mac')
    expect((await heartbeatNative(native.runnerToken)).status).toBe(200)
    const submitted = await call('POST', '/v2/native-builds', {
      token: project.token,
      body: { project: 'lease-disabled', target: 'ios.simulator-build', simulatorHostArch: 'arm64' },
    })
    db.update(runners).set({ state: 'disabled' }).where(eq(runners.id, native.runnerId)).run()

    const next = await call('GET', '/v2/jobs/next', { token: native.runnerToken })
    expect(next.status).toBe(204)
    const row = db.select().from(nativeJobs).where(eq(nativeJobs.id, submitted.json.jobId)).get()
    expect(row?.status).toBe('failed')
    expect(row?.errorCode).toBe('RUNNER_UNAVAILABLE')
  })

  test('unsigned-device-build and unsigned archive do not require signing material, while device-build does', async () => {
    const project = registerProject('unsigned-vs-signed')
    const native = await registerNativeRunner('unsigned-native')
    const unsignedFacts = facts({ signing: { ready: false, certificateFingerprint: null, profilesDigest: null } })
    expect((await heartbeatNative(native.runnerToken, unsignedFacts)).status).toBe(200)

    const archive = await call('POST', '/v2/native-builds', {
      token: project.token,
      body: { project: 'unsigned-vs-signed', target: 'ios.archive' },
    })
    expect(archive.status).toBe(200)
    expect(archive.json.status).toBe('leased')

    const unsigned = await call('POST', '/v2/native-builds', {
      token: project.token,
      body: { project: 'unsigned-vs-signed', target: 'ios.unsigned-device-build' },
    })
    expect(unsigned.status).toBe(200)
    expect(unsigned.json.status).toBe('waiting')

    const signed = await call('POST', '/v2/native-builds', {
      token: project.token,
      body: { project: 'unsigned-vs-signed', target: 'ios.device-build' },
    })
    expect(signed.status).toBe(403)
    expect(signed.json.code).toBe('NATIVE_SIGNING_SCOPE_REQUIRED')
  })

  test('lease rechecks revoked submitting token and disabled runner before spec delivery', async () => {
    const project = registerProject('waiting-recheck')
    const native = await registerNativeRunner('single-slot-mac')
    expect((await heartbeatNative(native.runnerToken)).status).toBe(200)

    const first = await call('POST', '/v2/native-builds', {
      token: project.token,
      body: { project: 'waiting-recheck', target: 'ios.simulator-build', simulatorHostArch: 'arm64' },
    })
    expect(first.json.status).toBe('leased')

    // waiting job 必须保存自己的提交 token：撤销它不能回溯取消一个由另一枚仍合法 token lease 的 job。
    const waitingToken = 'fgp_waiting-recheck-secondary'
    const waitingTokenId = 'tok_waiting-recheck-secondary'
    db.insert(tokens)
      .values({ id: waitingTokenId, kind: 'project', role: 'admin', hash: hashToken(waitingToken), projectId: project.projectId, actionScopes: [], createdAt: now() })
      .run()
    const second = await call('POST', '/v2/native-builds', {
      token: waitingToken,
      body: { project: 'waiting-recheck', target: 'ios.simulator-build', simulatorHostArch: 'arm64' },
    })
    expect(second.status).toBe(200)
    expect(second.json.status).toBe('waiting')

    db.update(tokens).set({ revokedAt: now() }).where(eq(tokens.id, waitingTokenId)).run()
    const firstSpec = await call('GET', '/v2/jobs/next', { token: native.runnerToken })
    expect(firstSpec.status).toBe(200)
    expect(firstSpec.json.jobId).toBe(first.json.jobId)

    const result = await call('POST', `/v2/jobs/${first.json.jobId}/result`, {
      token: native.runnerToken,
      body: {
        executionId: firstSpec.json.executionId,
        epoch: firstSpec.json.selectedRunnerEpoch,
        factsHash: firstSpec.json.selectedFactsHash,
        status: 'succeeded',
        error: null,
        manifest: succeededManifest(first.json.jobId, firstSpec.json.executionId, firstSpec.json.selectedFactsHash, null),
      },
    })
    expect(result.status).toBe(200)

    // result 的提交事务已经完成 promotion；下一次 poll 只是领取，不是触发状态推进。
    const waiting = db.select().from(nativeJobs).where(eq(nativeJobs.id, second.json.jobId)).get()
    expect(waiting?.status).toBe('failed')
    expect(waiting?.errorCode).toBe('NATIVE_AUTHORIZATION_REVOKED')
  })

  test('native get lazily reconciles a waiting job after the sole runner naturally times out', async () => {
    const project = registerProject('waiting-runner-timeout')
    const native = await registerNativeRunner('waiting-runner-timeout-mac')
    expect((await heartbeatNative(native.runnerToken)).status).toBe(200)
    const first = await call('POST', '/v2/native-builds', {
      token: project.token,
      body: { project: 'waiting-runner-timeout', target: 'ios.simulator-build', simulatorHostArch: 'arm64' },
    })
    const second = await call('POST', '/v2/native-builds', {
      token: project.token,
      body: { project: 'waiting-runner-timeout', target: 'ios.simulator-build', simulatorHostArch: 'arm64' },
    })
    expect(first.json.status).toBe('leased')
    expect(second.json.status).toBe('waiting')

    // 不发 runner heartbeat/result/next，模拟机器自然离线；用户 status 轮询本身是惰性收敛触发器。
    db.update(runners).set({ lastHeartbeatAt: now() - 30_001 }).where(eq(runners.id, native.runnerId)).run()
    const observed = await call('GET', `/v2/native-builds/${second.json.jobId}`, { token: project.token })
    expect(observed.status).toBe(200)
    expect(observed.json.status).toBe('failed')
    expect(observed.json.errorCode).toBe('RUNNER_UNAVAILABLE')
  })

  test('waiting job terminates RUNNER_UNAVAILABLE when the sole compatible runner disappears', async () => {
    const project = registerProject('waiting-runner-gone')
    const native = await registerNativeRunner('waiting-runner-gone-mac')
    expect((await heartbeatNative(native.runnerToken)).status).toBe(200)
    const first = await call('POST', '/v2/native-builds', {
      token: project.token,
      body: { project: 'waiting-runner-gone', target: 'ios.simulator-build', simulatorHostArch: 'arm64' },
    })
    const second = await call('POST', '/v2/native-builds', {
      token: project.token,
      body: { project: 'waiting-runner-gone', target: 'ios.simulator-build', simulatorHostArch: 'arm64' },
    })
    expect(second.json.status).toBe('waiting')
    const assigned = await call('GET', '/v2/jobs/next', { token: native.runnerToken })
    expect(assigned.status).toBe(200)
    db.update(runners).set({ state: 'disabled' }).where(eq(runners.id, native.runnerId)).run()

    const terminal = await call('POST', `/v2/jobs/${first.json.jobId}/result`, {
      token: native.runnerToken,
      body: { executionId: assigned.json.executionId, epoch: assigned.json.selectedRunnerEpoch, factsHash: assigned.json.selectedFactsHash, status: 'succeeded', error: null, manifest: succeededManifest(first.json.jobId, assigned.json.executionId, assigned.json.selectedFactsHash, null) },
    })
    expect(terminal.status).toBe(200)
    const waiting = db.select().from(nativeJobs).where(eq(nativeJobs.id, second.json.jobId)).get()
    expect(waiting?.status).toBe('failed')
    expect(waiting?.errorCode).toBe('RUNNER_UNAVAILABLE')
  })

  test('succeeded result without artifact manifest is rejected', async () => {
    const project = registerProject('manifest-required')
    const native = await registerNativeRunner('manifest-required-mac')
    expect((await heartbeatNative(native.runnerToken)).status).toBe(200)
    const submitted = await call('POST', '/v2/native-builds', {
      token: project.token,
      body: { project: 'manifest-required', target: 'ios.simulator-build', simulatorHostArch: 'arm64' },
    })
    const assigned = await call('GET', '/v2/jobs/next', { token: native.runnerToken })
    expect(assigned.status).toBe(200)

    const missing = await call('POST', `/v2/jobs/${submitted.json.jobId}/result`, {
      token: native.runnerToken,
      body: { executionId: assigned.json.executionId, epoch: assigned.json.selectedRunnerEpoch, factsHash: assigned.json.selectedFactsHash, status: 'succeeded', error: null },
    })
    expect(missing.status).toBe(400)
    expect(missing.json.code).toBe('INVALID_BODY')
  })

  test('artifact manifest binding rejects a previous execution masquerading as this result', async () => {
    const project = registerProject('manifest-forgery')
    const native = await registerNativeRunner('manifest-forgery-mac')
    expect((await heartbeatNative(native.runnerToken)).status).toBe(200)
    const first = await call('POST', '/v2/native-builds', {
      token: project.token,
      body: { project: 'manifest-forgery', target: 'ios.simulator-build', simulatorHostArch: 'arm64' },
    })
    const firstSpec = await call('GET', '/v2/jobs/next', { token: native.runnerToken })
    expect(firstSpec.status).toBe(200)
    // 第一个 job 正常终态，腾出槽位。
    const done = await call('POST', `/v2/jobs/${first.json.jobId}/result`, {
      token: native.runnerToken,
      body: { executionId: firstSpec.json.executionId, epoch: firstSpec.json.selectedRunnerEpoch, factsHash: firstSpec.json.selectedFactsHash, status: 'succeeded', error: null, manifest: succeededManifest(first.json.jobId, firstSpec.json.executionId, firstSpec.json.selectedFactsHash, null) },
    })
    expect(done.status).toBe(200)

    // 第二个 job，拿到一次新的 executionId。
    const second = await call('POST', '/v2/native-builds', {
      token: project.token,
      body: { project: 'manifest-forgery', target: 'ios.simulator-build', simulatorHostArch: 'arm64' },
    })
    const secondSpec = await call('GET', '/v2/jobs/next', { token: native.runnerToken })
    expect(secondSpec.status).toBe(200)

    // 敌意：拿第一个 job 的 executionId/staging 拼一份 manifest 冒充第二个 job 的产物。
    const forged = await call('POST', `/v2/jobs/${second.json.jobId}/result`, {
      token: native.runnerToken,
      body: {
        executionId: secondSpec.json.executionId,
        epoch: secondSpec.json.selectedRunnerEpoch,
        factsHash: secondSpec.json.selectedFactsHash,
        status: 'succeeded',
        error: null,
        manifest: succeededManifest(first.json.jobId, firstSpec.json.executionId, firstSpec.json.selectedFactsHash, null),
      },
    })
    expect(forged.status).toBe(400)
    expect(forged.json.code).toBe('INVALID_BODY')
    const row = db.select().from(nativeJobs).where(eq(nativeJobs.id, second.json.jobId)).get()
    expect(row?.status).toBe('assigned')
  })

  test('artifact manifest is stored on result and returned by GET native build', async () => {
    const project = registerProject('manifest-stored')
    const native = await registerNativeRunner('manifest-stored-mac')
    expect((await heartbeatNative(native.runnerToken)).status).toBe(200)
    const submitted = await call('POST', '/v2/native-builds', {
      token: project.token,
      body: { project: 'manifest-stored', target: 'ios.simulator-build', simulatorHostArch: 'arm64', sourceDigest: 'sha256:' + 'b'.repeat(64) },
    })
    const assigned = await call('GET', '/v2/jobs/next', { token: native.runnerToken })
    expect(assigned.status).toBe(200)

    const manifest = succeededManifest(submitted.json.jobId, assigned.json.executionId, assigned.json.selectedFactsHash, 'sha256:' + 'b'.repeat(64))
    const done = await call('POST', `/v2/jobs/${submitted.json.jobId}/result`, {
      token: native.runnerToken,
      body: { executionId: assigned.json.executionId, epoch: assigned.json.selectedRunnerEpoch, factsHash: assigned.json.selectedFactsHash, status: 'succeeded', error: null, manifest },
    })
    expect(done.status).toBe(200)
    expect(done.json.accepted).toBe(true)

    const observed = await call('GET', `/v2/native-builds/${submitted.json.jobId}`, { token: project.token })
    expect(observed.status).toBe(200)
    expect(observed.json.status).toBe('succeeded')
    expect(observed.json.sourceDigest).toBe('sha256:' + 'b'.repeat(64))
    expect(observed.json.artifactManifest).toEqual(manifest)
  })

  // 递归全量 manifest（relativePath）落库前的两道闸。这两道闸保护的是**同一件事**：
  // client 按 relativePath 去 runner 拉字节，而 runner 的下载端点 open 的是 path ——
  // 两个字段说了不同的事，"manifest 说 A、下载给 B"就成立了，而这看起来完全自洽
  // （同一次上报、同一份 JSON、每条都过得了前缀校验），所以必须在落库前当场响。
  test('manifest entries must not disagree between relativePath and path, nor repeat a key', async () => {
    const stagingRoot = '/srv/forge-native/artifacts'
    const project = registerProject('manifest-leaf-bind')
    const native = await registerNativeRunner('manifest-leaf-bind-mac')
    expect((await heartbeatNative(native.runnerToken)).status).toBe(200)

    const submitAndAssign = async () => {
      const submitted = await call('POST', '/v2/native-builds', {
        token: project.token,
        body: { project: 'manifest-leaf-bind', target: 'ios.simulator-build', simulatorHostArch: 'arm64' },
      })
      const assigned = await call('GET', '/v2/jobs/next', { token: native.runnerToken })
      expect(assigned.status).toBe(200)
      return { jobId: submitted.json.jobId as string, executionId: assigned.json.executionId as string, factsHash: assigned.json.selectedFactsHash as string, epoch: assigned.json.selectedRunnerEpoch as number }
    }

    // 每条被拒的 manifest 之后，那个 job 仍占着 native 唯一的 slot（canary 语义恰好一台一个），
    // 不先把它推到终态，下一次 submitAndAssign 的长轮询只会拿到 204「没活可派」。
    const settleAsFailed = async (job: Awaited<ReturnType<typeof submitAndAssign>>) => {
      const settled = await call('POST', `/v2/jobs/${job.jobId}/result`, {
        token: native.runnerToken,
        body: { executionId: job.executionId, epoch: job.epoch, factsHash: job.factsHash, status: 'failed', error: '清理 slot', manifest: null },
      })
      expect(settled.status).toBe(200)
    }

    const postResult = async (job: Awaited<ReturnType<typeof submitAndAssign>>, artifacts: unknown[]) =>
      await call('POST', `/v2/jobs/${job.jobId}/result`, {
        token: native.runnerToken,
        body: {
          executionId: job.executionId,
          epoch: job.epoch,
          factsHash: job.factsHash,
          status: 'succeeded',
          error: null,
          manifest: { version: 1, jobId: job.jobId, executionId: job.executionId, sourceDigest: null, factsHash: job.factsHash, stagingRoot, artifacts },
        },
      })

    const entry = (over: Record<string, unknown>) => ({
      type: 'file' as const,
      sizeBytes: 10,
      treeSha256: 'c'.repeat(64),
      executableSha256: null,
      architectures: null,
      symlinkTarget: null,
      ...over,
    })

    // ① relativePath 说的是一个文件、path 指的是另一个（两条都在 scope 内，前缀校验拦不住）。
    const lying = await submitAndAssign()
    const rejected = await postResult(lying, [
      entry({
        relativePath: 'forge_ios.app/binary',
        path: `${stagingRoot}/${lying.jobId}/${lying.executionId}/forge_ios.app/Info.plist`,
      }),
    ])
    expect(rejected.status).toBe(400)
    expect(rejected.json.code).toBe('INVALID_BODY')
    expect(rejected.json.error).toContain('relativePath')
    // 被拒之后 job 必须还停在非终态，不能"拒绝了但还是把结果记进去"。
    expect(db.select().from(nativeJobs).where(eq(nativeJobs.id, lying.jobId)).get()?.status).toBe('assigned')
    await settleAsFailed(lying)

    // ② 同一个查表键两条：哪一条算数没有定义，等价于对同一路径声明两个 hash。
    const dup = await submitAndAssign()
    const dupPath = `${stagingRoot}/${dup.jobId}/${dup.executionId}/forge_ios.app/binary`
    const rejectedDup = await postResult(dup, [
      entry({ relativePath: 'forge_ios.app/binary', path: dupPath, treeSha256: 'c'.repeat(64) }),
      entry({ relativePath: 'forge_ios.app/binary', path: dupPath, treeSha256: 'd'.repeat(64) }),
    ])
    expect(rejectedDup.status).toBe(400)
    expect(rejectedDup.json.error).toContain('重复')
    await settleAsFailed(dup)

    // ③ 反证（同一套构造下合法的必须过）：目录 + 内部叶子两条，relativePath 与 path 严格一致。
    const good = await submitAndAssign()
    const prefix = `${stagingRoot}/${good.jobId}/${good.executionId}/`
    const accepted = await postResult(good, [
      entry({ relativePath: 'forge_ios.app', path: `${prefix}forge_ios.app`, type: 'dir', sizeBytes: null, treeSha256: 'e'.repeat(64) }),
      entry({ relativePath: 'forge_ios.app/binary', path: `${prefix}forge_ios.app/binary`, mode: 0o755 }),
    ])
    expect(accepted.status).toBe(200)
    const observed = await call('GET', `/v2/native-builds/${good.jobId}`, { token: project.token })
    const stored = observed.json.artifactManifest.artifacts as Array<Record<string, unknown>>
    expect(stored.map((a) => a.relativePath)).toEqual(['forge_ios.app', 'forge_ios.app/binary'])
    // mode 要原样回传给 client（目录同步要照它 chmod）。
    expect(stored[1]?.mode).toBe(0o755)
  })

  /// §8.1「定义精确基数」——敌意用例「放两个 IPA」。`assertManifestBindsToExecution` 答不了它：
  /// 两条顶层产物都落在本次 execution 的 staging 目录里、彼此不自相矛盾，只有**基数**能拒。
  /// 反证同样必要（§㊸）：一个"顶层永远只取第一条、后面的默默丢掉"的笨实现，会通过所有
  /// "两个产物要失败"以外的用例；所以这里必须同时断言"一个产物 + 一千个内部叶子"能过。
  test('manifest cardinality is exact per target: two top-level products are rejected', async () => {
    const stagingRoot = '/srv/forge-native/artifacts'
    const project = registerProject('manifest-cardinality')
    const native = await registerNativeRunner('manifest-cardinality-mac')
    expect((await heartbeatNative(native.runnerToken)).status).toBe(200)

    const submitAndAssign = async () => {
      const submitted = await call('POST', '/v2/native-builds', {
        token: project.token,
        body: { project: 'manifest-cardinality', target: 'ios.simulator-build', simulatorHostArch: 'arm64' },
      })
      const assigned = await call('GET', '/v2/jobs/next', { token: native.runnerToken })
      expect(assigned.status).toBe(200)
      return { jobId: submitted.json.jobId as string, executionId: assigned.json.executionId as string, factsHash: assigned.json.selectedFactsHash as string, epoch: assigned.json.selectedRunnerEpoch as number }
    }
    const settle = async (job: Awaited<ReturnType<typeof submitAndAssign>>) => {
      await call('POST', `/v2/jobs/${job.jobId}/result`, {
        token: native.runnerToken,
        body: { executionId: job.executionId, epoch: job.epoch, factsHash: job.factsHash, status: 'failed', error: '清理 slot', manifest: null },
      })
    }
    const postManifest = async (job: Awaited<ReturnType<typeof submitAndAssign>>, artifacts: unknown[]) =>
      await call('POST', `/v2/jobs/${job.jobId}/result`, {
        token: native.runnerToken,
        body: {
          executionId: job.executionId,
          epoch: job.epoch,
          factsHash: job.factsHash,
          status: 'succeeded',
          error: null,
          manifest: { version: 1, jobId: job.jobId, executionId: job.executionId, sourceDigest: null, factsHash: job.factsHash, stagingRoot, artifacts },
        },
      })
    const prefix = (job: Awaited<ReturnType<typeof submitAndAssign>>) => `${stagingRoot}/${job.jobId}/${job.executionId}/`
    const dirEntry = (job: Awaited<ReturnType<typeof submitAndAssign>>, rel: string) => ({
      relativePath: rel,
      path: `${prefix(job)}${rel}`,
      type: 'dir' as const,
      mode: 0o755,
      sizeBytes: null,
      treeSha256: 'a'.repeat(64),
      executableSha256: null,
      architectures: null,
      symlinkTarget: null,
    })

    // ① 两个 .app（"放两个 IPA"的同形用例）→ 400，且 job 不得被推进终态。
    const twoApps = await submitAndAssign()
    const rejected = await postManifest(twoApps, [dirEntry(twoApps, 'A.app'), dirEntry(twoApps, 'B.app')])
    expect(rejected.status).toBe(400)
    expect(rejected.json.code).toBe('INVALID_BODY')
    expect(rejected.json.error).toContain('恰好一个')
    expect(db.select().from(nativeJobs).where(eq(nativeJobs.id, twoApps.jobId)).get()?.status).toBe('assigned')
    await settle(twoApps)

    // ② 清单里只有目录内部的叶子、**没有顶层产物本身**（0 个顶层条目）——形态不自洽，同样要拒。
    // 这条是给"更笨的实现"准备的（§㊸）：只写"两条要拒"的话，一个"条数 >= 1 才校验、0 条放行"
    // 的实现会通过它；而 0 条恰恰是 client 一个产物都拉不到的形态。
    const noTopLevel = await submitAndAssign()
    const rejectedEmpty = await postManifest(noTopLevel, [
      { ...dirEntry(noTopLevel, 'Payload.app'), relativePath: 'Payload.app/info.plist', path: `${prefix(noTopLevel)}Payload.app/info.plist`, type: 'file' as const, sizeBytes: 9, mode: 0o644 },
    ])
    expect(rejectedEmpty.status).toBe(400)
    expect(rejectedEmpty.json.error).toContain('0 条')
    await settle(noTopLevel)

    // ③ 反证：一个 .app + 它内部 3 个叶子必须**过**——基数只看顶层，
    //    否则这道闸会把正常目录产物一并拒掉（那才是更糟的失效）。
    const ok = await submitAndAssign()
    const leaf = (rel: string) => ({
      relativePath: rel,
      path: `${prefix(ok)}${rel}`,
      type: 'file' as const,
      mode: 0o644,
      sizeBytes: 7,
      treeSha256: 'c'.repeat(64),
      executableSha256: null,
      architectures: null,
      symlinkTarget: null,
    })
    const accepted = await postManifest(ok, [dirEntry(ok, 'Payload.app'), leaf('Payload.app/info.plist'), leaf('Payload.app/Frameworks/L'), leaf('Payload.app/Frameworks/Plugins/X.app/Y')])
    expect(accepted.status).toBe(200)
    expect(accepted.json.accepted).toBe(true)
  })
})

// ─────────────────────────────────────────────
// runner 钉选（client `--runner <name>`，仅测试/排障）
//
// 这一组测的不是"能不能指定"，而是**指定不得变成绕过环境校验的口子**：钉选叠加在既有准入
// 之后（在线 → 协议兼容 → 不 busy → facts 支持 target → 再筛出那一台），且报错必须说出
// **是哪一条**不满足——"没有兼容的 runner"在池子里明明有好机器时是一句谎话（§㉞）。
//
// 🔴 自查（§㊸）：有没有一个更笨的实现也能通过这一组？
//   ① "指定了就直接用、不做任何过滤" → 被 `facts 不支持 target` 与 `disabled/离线` 三条打死
//      （它们都会变成 200 leased）。
//   ② "钉选完全不生效（照常调度）" → 被 `派给点名的那台而不是默认那台` 与 `waiting 后promotion
//      仍回到那台` 打死。
//   ③ "钉选生效但沿用 NO_COMPATIBLE_NATIVE_RUNNER" → 被逐条 code 断言打死。
//   ④ "钉选只在提交时生效、排队一轮后丢失意图"（即复用 runnerId 而不是新列）→ 被最后一条
//      promotion 用例打死：那时 A 和 B 都空闲，不认意图就会落到 A。
// ─────────────────────────────────────────────
describe('native v2 runner pinning', () => {
  /** 领活 + 成功终态，把这台 runner 的槽位腾出来。 */
  async function runToSuccess(runnerToken: string, jobId: string) {
    const spec = await call('GET', '/v2/jobs/next', { token: runnerToken })
    expect(spec.status).toBe(200)
    expect(spec.json.jobId).toBe(jobId)
    const done = await call('POST', `/v2/jobs/${jobId}/result`, {
      token: runnerToken,
      body: {
        executionId: spec.json.executionId,
        epoch: spec.json.selectedRunnerEpoch,
        factsHash: spec.json.selectedFactsHash,
        status: 'succeeded',
        error: null,
        manifest: succeededManifest(jobId, spec.json.executionId, spec.json.selectedFactsHash, null),
      },
    })
    expect(done.status).toBe(200)
  }

  // 【合并记录】main 09-09（`2f01414`）的原始用例断言"未知磁盘不参与排序、保持候选原顺序"
  // （即未知者胜出）。按 A1 裁决取本实现：native 与 v1 picker **同一语义**——未知磁盘排在
  // 有已知读数的候选**之后**（native 用 `?? 0`，即"未知按 0% 看待、排最后"），因为它
  // **不依赖数组插入顺序**。⚠️ 两台**都未知**时两者结论一致（排序键相同 ⇒ 稳定排序 ⇒
  // 先注册者胜，见下一条用例），差异只在"一台未知 + 一台已知"这一格。
  test('native 调度中未知磁盘排在有已知读数的候选之后（不优待没数据的机器）', async () => {
    const project = registerProject('native-unknown-disk')
    const unknown = await registerNativeRunner('native-unknown-disk-first')
    const known = await registerNativeRunner('native-known-disk-second')
    expect((await heartbeatNative(unknown.runnerToken)).status).toBe(200)
    expect((await heartbeatNative(known.runnerToken)).status).toBe(200)

    db.update(runners).set({ diskFreePct: null, diskTotal: null }).where(eq(runners.id, unknown.runnerId)).run()
    db.update(runners).set({ diskFreePct: 90, diskTotal: 1_000_000 }).where(eq(runners.id, known.runnerId)).run()

    const build = await call('POST', '/v2/native-builds', {
      token: project.token,
      body: { project: 'native-unknown-disk', target: 'ios.simulator-build', simulatorHostArch: 'arm64' },
    })
    expect(build.status).toBe(200)
    expect(build.json.runner.name).toBe('native-known-disk-second')
  })

  test('pinning dispatches to the named runner, and omitting it keeps the previous scheduling result', async () => {
    const project = registerProject('pin-dispatch')
    // 先注册的这台是默认排序下的赢家（diskFreePct 都是 null，sort 稳定 → 插入顺序）。
    const first = await registerNativeRunner('pin-default-mac')
    const second = await registerNativeRunner('pin-target-mac')
    expect((await heartbeatNative(first.runnerToken)).status).toBe(200)
    expect((await heartbeatNative(second.runnerToken)).status).toBe(200)

    const pinned = await call('POST', '/v2/native-builds', {
      token: project.token,
      body: { project: 'pin-dispatch', target: 'ios.simulator-build', simulatorHostArch: 'arm64', runner: 'pin-target-mac' },
    })
    expect(pinned.status).toBe(200)
    expect(pinned.json.status).toBe('leased')
    expect(pinned.json.runner.name).toBe('pin-target-mac')
    const pinnedRow = db.select().from(nativeJobs).where(eq(nativeJobs.id, pinned.json.jobId)).get()
    // 意图与结果分列：两者此刻相同，但它们是两列——waiting 重分配时结果会变，意图不会。
    expect(pinnedRow?.requestedRunnerId).toBe(second.runnerId)
    expect(pinnedRow?.runnerId).toBe(second.runnerId)

    // 腾空槽位后再提交一次不带 runner 的：仍然落到默认那台，证明 pin-target-mac 不是天然首选，
    // 且不指定时的调度结果与改动前完全一致（回归）。
    await runToSuccess(second.runnerToken, pinned.json.jobId)
    const unpinned = await call('POST', '/v2/native-builds', {
      token: project.token,
      body: { project: 'pin-dispatch', target: 'ios.simulator-build', simulatorHostArch: 'arm64' },
    })
    expect(unpinned.status).toBe(200)
    expect(unpinned.json.runner.name).toBe('pin-default-mac')
    const unpinnedRow = db.select().from(nativeJobs).where(eq(nativeJobs.id, unpinned.json.jobId)).get()
    expect(unpinnedRow?.requestedRunnerId).toBeNull()

    // 没钉过 ⇒ requestedRunner 必须是**显式 null**，而不是省略这个键。省略在 JSON 里跟 null
    // 对下游是两回事（typify 生成的 Rust 类型对二者处理不同），而"没点名"是一个确定的事实。
    const unpinnedView = await call('GET', `/v2/native-builds/${unpinned.json.jobId}`, { token: project.token })
    expect(unpinnedView.status).toBe(200)
    expect('requestedRunner' in unpinnedView.json).toBe(true)
    expect(unpinnedView.json.requestedRunner).toBeNull()
    // 列表端点同样带上（两个端点共用同一个投影函数，这条防的是将来有人只改其中一个）。
    const listed = await call('GET', '/v2/native-builds', { token: project.token })
    expect(listed.status).toBe(200)
    const listedPinned = listed.json.items.find((item: { jobId: string }) => item.jobId === pinned.json.jobId)
    expect(listedPinned.requestedRunner.name).toBe('pin-target-mac')
  })

  test('an explicit null runner is treated as unpinned', async () => {
    const project = registerProject('pin-null')
    const native = await registerNativeRunner('pin-null-mac')
    expect((await heartbeatNative(native.runnerToken)).status).toBe(200)

    const submitted = await call('POST', '/v2/native-builds', {
      token: project.token,
      body: { project: 'pin-null', target: 'ios.preflight', runner: null },
    })
    expect(submitted.status).toBe(200)
    expect(submitted.json.status).toBe('leased')
    const row = db.select().from(nativeJobs).where(eq(nativeJobs.id, submitted.json.jobId)).get()
    expect(row?.requestedRunnerId).toBeNull()
  })

  test('pinning an unknown runner name is rejected as a missing machine, not as an empty pool', async () => {
    const project = registerProject('pin-unknown')
    const native = await registerNativeRunner('pin-unknown-healthy-mac')
    expect((await heartbeatNative(native.runnerToken)).status).toBe(200)

    const rejected = await call('POST', '/v2/native-builds', {
      token: project.token,
      body: { project: 'pin-unknown', target: 'ios.preflight', runner: 'no-such-mac' },
    })
    expect(rejected.status).toBe(404)
    expect(rejected.json.code).toBe('NATIVE_RUNNER_PIN_NOT_FOUND')
    // 报错必须点名"你指定的那台"，而不是笼统说池子空——池子此刻是好的，见下面那次提交。
    expect(rejected.json.error).toContain('no-such-mac')
    expect(rejected.json.code).not.toBe('NO_COMPATIBLE_NATIVE_RUNNER')
    // 提前拒绝：不留下任何 job 行（不是"先落库再失败"）。
    expect(db.select().from(nativeJobs).all()).toHaveLength(0)

    const accepted = await call('POST', '/v2/native-builds', {
      token: project.token,
      body: { project: 'pin-unknown', target: 'ios.preflight' },
    })
    expect(accepted.status).toBe(200)
    expect(accepted.json.runner.name).toBe('pin-unknown-healthy-mac')
  })

  test('pinning a docker runner by name is rejected too（executorKind 不是 native）', async () => {
    const project = registerProject('pin-docker')
    const native = await registerNativeRunner('pin-docker-native-mac')
    expect((await heartbeatNative(native.runnerToken)).status).toBe(200)
    db.insert(runners)
      .values({ id: 'run_docker_pin', name: 'android-docker-1', hostname: 'h', httpUrl: 'http://127.0.0.1:7979', workspaceRoot: '/srv/forge', executorKind: 'docker', createdAt: now(), lastHeartbeatAt: now() })
      .run()

    const rejected = await call('POST', '/v2/native-builds', {
      token: project.token,
      body: { project: 'pin-docker', target: 'ios.preflight', runner: 'android-docker-1' },
    })
    expect(rejected.status).toBe(404)
    expect(rejected.json.code).toBe('NATIVE_RUNNER_PIN_NOT_FOUND')
    expect(db.select().from(nativeJobs).all()).toHaveLength(0)
  })

  test('pinning a runner whose facts do not support the target is refused up front, naming the target', async () => {
    const project = registerProject('pin-facts')
    const healthy = await registerNativeRunner('pin-facts-healthy-mac')
    const incapable = await registerNativeRunner('pin-facts-no-runtime-mac')
    expect((await heartbeatNative(healthy.runnerToken)).status).toBe(200)
    // 这台没有 Simulator runtime：preflight 仍可派（诊断），simulator-build 不可。
    expect((await heartbeatNative(incapable.runnerToken, facts({ simulatorRuntimeInstalled: false }))).status).toBe(200)

    const rejected = await call('POST', '/v2/native-builds', {
      token: project.token,
      body: { project: 'pin-facts', target: 'ios.simulator-build', simulatorHostArch: 'arm64', runner: 'pin-facts-no-runtime-mac' },
    })
    // 🔴 "指定了就直接用"会在这里返回 200 leased；"钉选不生效"会派给 healthy 那台。
    expect(rejected.status).toBe(503)
    expect(rejected.json.code).toBe('NATIVE_RUNNER_PIN_UNAVAILABLE')
    expect(rejected.json.error).toContain('pin-facts-no-runtime-mac')
    expect(rejected.json.error).toContain('ios.simulator-build')
    expect(db.select().from(nativeJobs).all()).toHaveLength(0)

    // 同一台机器换成它确实支持的 target：照常派得下去（证明拒绝的是 target×facts 这一对，
    // 不是把这台机器整体拉黑）。
    const preflight = await call('POST', '/v2/native-builds', {
      token: project.token,
      body: { project: 'pin-facts', target: 'ios.preflight', runner: 'pin-facts-no-runtime-mac' },
    })
    expect(preflight.status).toBe(200)
    expect(preflight.json.runner.name).toBe('pin-facts-no-runtime-mac')
  })

  test('pinning a disabled or offline runner says which one it is, while the pool stays usable', async () => {
    const project = registerProject('pin-offline')
    const healthy = await registerNativeRunner('pin-offline-healthy-mac')
    const target = await registerNativeRunner('pin-offline-target-mac')
    expect((await heartbeatNative(healthy.runnerToken)).status).toBe(200)
    expect((await heartbeatNative(target.runnerToken)).status).toBe(200)

    db.update(runners).set({ state: 'disabled' }).where(eq(runners.id, target.runnerId)).run()
    const disabled = await call('POST', '/v2/native-builds', {
      token: project.token,
      body: { project: 'pin-offline', target: 'ios.preflight', runner: 'pin-offline-target-mac' },
    })
    expect(disabled.status).toBe(503)
    expect(disabled.json.code).toBe('NATIVE_RUNNER_PIN_UNAVAILABLE')
    expect(disabled.json.error).toContain('disabled')

    // 重新启用，但让心跳过期：文案必须换成"离线"，不能跟 disabled 混成同一句。
    db.update(runners).set({ state: 'active', lastHeartbeatAt: now() - 60_000 }).where(eq(runners.id, target.runnerId)).run()
    const offline = await call('POST', '/v2/native-builds', {
      token: project.token,
      body: { project: 'pin-offline', target: 'ios.preflight', runner: 'pin-offline-target-mac' },
    })
    expect(offline.status).toBe(503)
    expect(offline.json.code).toBe('NATIVE_RUNNER_PIN_UNAVAILABLE')
    expect(offline.json.error).toContain('离线')
    expect(offline.json.error).not.toContain('disabled')

    // 池子仍然可用：不带 runner 的提交照常派给健康那台。报错说的是"你点名那台不行"，
    // 不是"没有可用 runner"——这两句话在这里必须能分开。
    const fallback = await call('POST', '/v2/native-builds', {
      token: project.token,
      body: { project: 'pin-offline', target: 'ios.preflight' },
    })
    expect(fallback.status).toBe(200)
    expect(fallback.json.runner.name).toBe('pin-offline-healthy-mac')
  })

  test('a pinned job waits for its own busy runner and is promoted back to it, never re-routed', async () => {
    const project = registerProject('pin-waiting')
    const other = await registerNativeRunner('pin-waiting-other-mac')
    const target = await registerNativeRunner('pin-waiting-target-mac')
    expect((await heartbeatNative(other.runnerToken)).status).toBe(200)
    expect((await heartbeatNative(target.runnerToken)).status).toBe(200)

    const occupying = await call('POST', '/v2/native-builds', {
      token: project.token,
      body: { project: 'pin-waiting', target: 'ios.preflight', runner: 'pin-waiting-target-mac' },
    })
    expect(occupying.json.runner.name).toBe('pin-waiting-target-mac')

    // 点名的那台正忙 → 排队等它，而不是失败、也不是改派空闲的 other。
    const queued = await call('POST', '/v2/native-builds', {
      token: project.token,
      body: { project: 'pin-waiting', target: 'ios.preflight', runner: 'pin-waiting-target-mac' },
    })
    expect(queued.status).toBe(200)
    expect(queued.json.status).toBe('waiting')
    expect(queued.json.runner).toBeNull()
    const queuedRow = db.select().from(nativeJobs).where(eq(nativeJobs.id, queued.json.jobId)).get()
    // 意图已落库，结果列此刻为空——正是这两列必须分开的理由。
    expect(queuedRow?.requestedRunnerId).toBe(target.runnerId)
    expect(queuedRow?.runnerId).toBeNull()

    // 🔴 意图与结果**不一致的这一刻**，正是响应必须同时回两个字段的理由：只回 runner 的话，
    // 排队中的钉选 job 在 API 上跟一个普通排队 job 完全同形，事后没有任何办法查"谁钉了谁"。
    const queuedView = await call('GET', `/v2/native-builds/${queued.json.jobId}`, { token: project.token })
    expect(queuedView.status).toBe(200)
    expect(queuedView.json.runner).toBeNull()
    expect(queuedView.json.requestedRunner.name).toBe('pin-waiting-target-mac')

    // 占住 other，稍后先把它放掉：促成"两台都空闲"的那一刻，让 promotion 必须靠意图做选择。
    const onOther = await call('POST', '/v2/native-builds', {
      token: project.token,
      body: { project: 'pin-waiting', target: 'ios.preflight' },
    })
    expect(onOther.json.runner.name).toBe('pin-waiting-other-mac')

    await runToSuccess(other.runnerToken, onOther.json.jobId)
    await runToSuccess(target.runnerToken, occupying.json.jobId)

    const promoted = await call('GET', `/v2/native-builds/${queued.json.jobId}`, { token: project.token })
    expect(promoted.status).toBe(200)
    expect(promoted.json.status).toBe('leased')
    // 🔴 此刻 other 也空闲，且它是默认排序的赢家：不认 requestedRunnerId 的实现会落到 other。
    expect(promoted.json.runner.name).toBe('pin-waiting-target-mac')
    // 派下去之后意图仍在（不是被结果覆盖掉），两者形态一致、指向同一台。
    expect(promoted.json.requestedRunner.name).toBe('pin-waiting-target-mac')
    expect(promoted.json.requestedRunner.id).toBe(promoted.json.runner.id)
  })

  test('the job spec handed to the runner is unchanged by pinning（钉选不进 runner wire）', async () => {
    const project = registerProject('pin-wire')
    const native = await registerNativeRunner('pin-wire-mac')
    expect((await heartbeatNative(native.runnerToken)).status).toBe(200)
    const submitted = await call('POST', '/v2/native-builds', {
      token: project.token,
      body: { project: 'pin-wire', target: 'ios.preflight', runner: 'pin-wire-mac' },
    })
    expect(submitted.status).toBe(200)

    const spec = await call('GET', '/v2/jobs/next', { token: native.runnerToken })
    expect(spec.status).toBe(200)
    // 钉选是 manager 侧的调度意图，runner 不需要也不该知道。这里断言的是**整个键集合**而不是
    // "没有 requestedRunnerId 这一个键"——后者只能挡住这一次改名，挡不住下次顺手多塞一个字段。
    // 当前 forge-proto 生成的 NativeJobSpecV1 没有 deny_unknown_fields（其 derive 只有
    // Deserialize/Serialize/Clone/Debug），所以多发字段会被旧 runner **静默丢弃**——错了不会响，
    // 这条断言就是补上那个响声。deny 是 2026-08-22 commit 83898a5（#74/#84）主动移除的：
    // schema 生成层删掉 `additionalProperties: false` 键，职责交给 revision + min-peer 判据。
    // ⚠️ 要复核这一点，看已提交的 `schema/*.json`（107 个文件、0 个含 additionalProperties:false）
    // 或按 mtime 取最新的那一个 forge-proto out 目录——**别拿整个 target/ 去数**，那里新旧两代
    // 产物并存，全盘扫会得出相反结论（详见 docs/testing/08 那条补记）。
    expect(Object.keys(spec.json).sort()).toEqual(
      [
        'executionId',
        'jobId',
        'jobSecret',
        'nativeTargetCatalogRevision',
        'project',
        'projectId',
        'selectedFactsHash',
        'selectedRunnerEpoch',
        'simulatorHostArch',
        'sourceDigest',
        'target',
        'workspaceTag',
        'wrapperDigest',
      ].sort(),
    )
  })

  test('a pinned waiting job fails with the pinned machine as the reason when that machine goes away', async () => {
    const project = registerProject('pin-vanish')
    const other = await registerNativeRunner('pin-vanish-other-mac')
    const target = await registerNativeRunner('pin-vanish-target-mac')
    expect((await heartbeatNative(other.runnerToken)).status).toBe(200)
    expect((await heartbeatNative(target.runnerToken)).status).toBe(200)

    const occupying = await call('POST', '/v2/native-builds', {
      token: project.token,
      body: { project: 'pin-vanish', target: 'ios.preflight', runner: 'pin-vanish-target-mac' },
    })
    const queued = await call('POST', '/v2/native-builds', {
      token: project.token,
      body: { project: 'pin-vanish', target: 'ios.preflight', runner: 'pin-vanish-target-mac' },
    })
    expect(queued.json.status).toBe('waiting')

    // 点名那台掉线（other 仍然健康、空闲）：waiting 不能靠 other 复活，必须收敛成终态，
    // 否则就是一个永远等不到唤醒的死队列。
    db.update(runners).set({ lastHeartbeatAt: now() - 60_000 }).where(eq(runners.id, target.runnerId)).run()
    const observed = await call('GET', `/v2/native-builds/${queued.json.jobId}`, { token: project.token })
    expect(observed.status).toBe(200)
    expect(observed.json.status).toBe('failed')
    expect(observed.json.errorCode).toBe('RUNNER_UNAVAILABLE')
    // 反证：other 此刻确实可用——所以上面那个 failed 不是"池子空了"。
    const stillWorking = await call('POST', '/v2/native-builds', {
      token: project.token,
      body: { project: 'pin-vanish', target: 'ios.preflight' },
    })
    expect(stillWorking.status).toBe(200)
    expect(stillWorking.json.runner.name).toBe('pin-vanish-other-mac')
    expect(occupying.json.status).toBe('leased')
  })
})
