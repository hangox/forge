import { revokeRunnerEndpoints } from '../lib/network-endpoints.ts'
// 真实HTTP入口测试：必须消费正式迁移，不能在这里关闭外键假装删除成功。
import { afterEach, beforeEach, describe, expect, test, vi } from 'vitest'
import { eq } from 'drizzle-orm'
import { createApp } from '../app.ts'
import { openDb, closeDb } from '../db/client.ts'
import { jobs, nativeJobs, networkChallenges, networkEndpoints, runners, tokens, workspaces, projects } from '../db/schema.ts'
import { hashToken } from '../lib/token.ts'
import { registerRunner, getNativeBuild, buildSnapshot } from '../../schema/index.ts'

let opened: ReturnType<typeof openDb>
let app: ReturnType<typeof createApp>['app']
let cookie: string
let runnerId: string
let runnerToken: string
const baseConfig = { mounts: [], dockerArgs: {}, env: {}, sync: { exclude: [] }, tags: [], relay: { enabled: false, role: 'client' as const }, image: { source: 'registry' as const, image: 'test:latest' } }

beforeEach(async () => {
  opened = openDb(':memory:')
  app = createApp(opened.db, { port: 0, dbPath: ':memory:', bootstrapKey: 'bootstrap-test', protocolCompatibility: 'observe' }).app
  const session = await app.request('/api/session', { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify({ token: 'bootstrap-test' }) })
  expect(session.status).toBe(200)
  cookie = session.headers.get('set-cookie')!.split(';')[0]!
  const response = await app.request('/v1/runners/register', { method: 'POST', headers: { Authorization: 'Bearer bootstrap-test', 'content-type': 'application/json' }, body: JSON.stringify({ name: 'runner-removal-test', hostname: 'host-test', httpUrl: 'http://127.0.0.1:7979', labels: [], maxConcurrent: 1, workspaceRoot: '/test/workspace' }) })
  expect(response.status).toBe(200)
  const registration = registerRunner.res.parse(await response.json())
  runnerId = registration.runnerId
  runnerToken = registration.runnerToken
  opened.db.insert(projects).values({ id: 'prj_test', name: 'test', state: 'active', createdAt: 1 }).run()
  opened.db.insert(tokens).values({ id: 'tok_project', kind: 'project', role: 'admin', hash: hashToken('fgp_test'), projectId: 'prj_test', createdAt: 1 }).run()
})
afterEach(() => { closeDb(opened.sqlite); vi.restoreAllMocks() })
function disable() { opened.db.update(runners).set({ state: 'disabled', lastHeartbeatAt: 1 }).where(eq(runners.id, runnerId)).run() }
function remove(confirm = false) { return app.request(`/api/runners/${runnerId}${confirm ? '?confirmFreshHeartbeat=true' : ''}`, { method: 'DELETE', headers: { Cookie: cookie } }) }
function addJob(status: typeof jobs.$inferInsert.status, id = 'job_test') {
  opened.db.insert(jobs).values({ id, projectId: 'prj_test', project: 'test', runnerId, command: ['true'], artifacts: [], config: baseConfig, imageTag: 'test:latest', syncRulesHash: 'sha256:test', status, jobSecret: 'js_test', createdAt: 1 }).run()
}
function addNative(status: typeof nativeJobs.$inferInsert.status, id = 'job_native', requestedOnly = false) {
  opened.db.insert(nativeJobs).values({ id, projectId: 'prj_test', project: 'test', submitTokenId: 'tok_project', runnerId: requestedOnly ? null : runnerId, requestedRunnerId: runnerId, target: 'ios.preflight', status, jobSecret: 'js_test', createdAt: 1 }).run()
}

describe('DELETE /api/runners/:id', () => {
  test('无会话/readonly拒绝，管理员可用', async () => {
    disable()
    expect((await app.request(`/api/runners/${runnerId}`, { method: 'DELETE' })).status).toBe(401)
    opened.db.insert(tokens).values({ id: 'tok_readonly', kind: 'page', role: 'readonly', hash: hashToken('fgv_readonly'), createdAt: 1 }).run()
    const login = await app.request('/api/session', { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify({ token: 'fgv_readonly' }) })
    const readonlyCookie = login.headers.get('set-cookie')!.split(';')[0]!
    expect((await app.request(`/api/runners/${runnerId}`, { method: 'DELETE', headers: { Cookie: readonlyCookie } })).status).toBe(403)
    expect((await remove()).status).toBe(204)
  })
  test('必须先disabled，确认心跳不绕过；禁用后允许', async () => {
    expect((await remove(true)).status).toBe(409)
    expect(opened.db.select().from(runners).where(eq(runners.id, runnerId)).get()?.state).toBe('active')
    disable()
    expect((await remove()).status).toBe(204)
  })
  test.each(['leased', 'syncing', 'ready', 'queued', 'assigned', 'running'] as const)('%s关联任务拒绝，终态后允许', async (status) => {
    disable(); addJob(status)
    expect((await remove(true)).status).toBe(409)
    expect(opened.db.select().from(tokens).where(eq(tokens.runnerId, runnerId)).all()).toHaveLength(1)
    opened.db.update(jobs).set({ status: 'succeeded' }).where(eq(jobs.id, 'job_test')).run()
    expect((await remove()).status).toBe(204)
    expect(opened.db.select().from(jobs).where(eq(jobs.id, 'job_test')).get()?.runnerId).toBe(runnerId)
  })
  test.each(['waiting', 'leased', 'assigned', 'running'] as const)('native %s也保护指定意图，终态后允许', async (status) => {
    disable(); addNative(status, 'job_native', true)
    expect((await remove(true)).status).toBe(409)
    opened.db.update(nativeJobs).set({ status: 'failed' }).where(eq(nativeJobs.id, 'job_native')).run()
    expect((await remove()).status).toBe(204)
  })
  test('失败但清理未确认仍拒绝，确认后允许', async () => {
    disable(); addNative('failed')
    opened.db.update(nativeJobs).set({ errorCode: 'RUNNER_ENV_CHANGED', executionId: 'exe_test', fenceAckAt: null }).where(eq(nativeJobs.id, 'job_native')).run()
    expect((await remove(true)).status).toBe(409)
    opened.db.update(nativeJobs).set({ fenceAckAt: Date.now() }).where(eq(nativeJobs.id, 'job_native')).run()
    expect((await remove()).status).toBe(204)
  })
  test('新鲜心跳默认拒绝，额外确认允许', async () => {
    disable(); opened.db.update(runners).set({ lastHeartbeatAt: Date.now() }).where(eq(runners.id, runnerId)).run()
    expect((await remove()).status).toBe(409)
    expect((await app.request(`/api/runners/${runnerId}?confirmFreshHeartbeat=1`, { method: 'DELETE', headers: { Cookie: cookie } })).status).toBe(400)
    expect((await remove(true)).status).toBe(204)
  })
  test('身份退役、20条历史和2条指定意图原值保留、历史API可读', async () => {
    disable(); addJob('succeeded', 'job_v1_history')
    for (let i = 0; i < 20; i++) {
      addNative('succeeded', `job_native_${i}`)
      if (i >= 2) opened.db.update(nativeJobs).set({ requestedRunnerId: null }).where(eq(nativeJobs.id, `job_native_${i}`)).run()
    }
    opened.db.insert(networkEndpoints).values({ endpointId: 'a'.repeat(64), kind: 'runner', runnerId, boundAt: 1 }).run()
    opened.db.insert(networkChallenges).values({ id: 'nch_test', entityKind: 'runner', entityId: runnerId, nonce: 'test', expiresAt: 999, createdAt: 1 }).run()
    opened.db.insert(workspaces).values({ runnerId, projectId: 'prj_test', project: 'test', workspaceTag: 'wst_test', bytes: 1, lastBuildAt: 1 }).run()
    expect((await remove()).status).toBe(204)
    expect(opened.db.select().from(runners).where(eq(runners.id, runnerId)).get()).toMatchObject({ state: 'disabled', retiredAt: expect.any(Number) })
    expect(opened.db.select().from(nativeJobs).where(eq(nativeJobs.runnerId, runnerId)).all()).toHaveLength(20)
    expect(opened.db.select().from(nativeJobs).where(eq(nativeJobs.requestedRunnerId, runnerId)).all()).toHaveLength(2)
    expect(opened.db.select().from(tokens).where(eq(tokens.runnerId, runnerId)).all()).toEqual([expect.objectContaining({ revokedAt: expect.any(Number) })])
    expect(opened.db.select().from(networkEndpoints).all()).toEqual([expect.objectContaining({ revokedAt: expect.any(Number) })])
    expect(opened.db.select().from(networkChallenges).all()).toHaveLength(0)
    expect(opened.db.select().from(workspaces).all()).toHaveLength(0)
    const history = await app.request('/v2/native-builds/job_native_0', { headers: { Authorization: 'Bearer fgp_test' } })
    expect(history.status).toBe(200)
    const native = getNativeBuild.res.parse(await history.json())
    expect(native.runner).toMatchObject({ id: runnerId, name: 'runner-removal-test' })
    expect(native.requestedRunner?.id).toBe(runnerId)
    const v1 = await app.request('/api/jobs/job_v1_history', { headers: { Cookie: cookie } })
    expect(v1.status).toBe(200)
    expect(buildSnapshot.parse(await v1.json()).runner?.name).toBe('runner-removal-test')
    expect(opened.sqlite.pragma('foreign_keys', { simple: true })).toBe(1)
    expect(opened.sqlite.pragma('foreign_key_check')).toEqual([])
    expect(() => opened.db.update(jobs).set({ runnerId }).where(eq(jobs.id, 'job_v1_history')).run()).not.toThrow()
    expect(() => opened.db.update(nativeJobs).set({ requestedRunnerId: runnerId }).where(eq(nativeJobs.id, 'job_native_0')).run()).not.toThrow()
    const heartbeat = await app.request('/v1/runners/heartbeat', { method: 'POST', headers: { Authorization: `Bearer ${runnerToken}`, 'content-type': 'application/json' }, body: '{}' })
    expect(heartbeat.status).toBe(401)
  })
  test('只移除精确ID，七台非目标runner逐字段不变，包括名称含native的host', async () => {
    disable()
    for (let i = 0; i < 7; i++) {
      opened.db.insert(runners).values({ id: 'run_other_' + i, name: i === 0 ? 'runner-mac-2-ios-native' : 'other-' + i, hostname: 'other-host-' + i, httpUrl: 'http://127.0.0.1:7979', labels: [], tags: ['keep'], executorKind: i === 1 ? 'native' : 'docker', state: i === 0 ? 'disabled' : 'active', lastHeartbeatAt: Date.now(), workspaceRoot: '/other/workspace', createdAt: 1 }).run()
    }
    const others = () => opened.db.select().from(runners).all().filter(r => r.id !== runnerId).sort((a, b) => a.id.localeCompare(b.id))
    const before = others()
    expect((await remove()).status).toBe(204)
    expect(others()).toEqual(before)
  })

  test('最终退役更新失败时整个事务回滚，不留下半份身份', async () => {
    disable(); vi.spyOn(console, 'error').mockImplementation(() => {})
    opened.sqlite.exec("CREATE TRIGGER prevent_test_removal BEFORE UPDATE OF retired_at ON runners BEGIN SELECT RAISE(ABORT,'测试删除失败'); END")
    expect((await remove()).status).toBe(500)
    expect(opened.db.select().from(runners).where(eq(runners.id, runnerId)).get()).toBeDefined()
    expect(opened.db.select().from(tokens).where(eq(tokens.runnerId, runnerId)).all()).toHaveLength(1)
    expect(opened.db.select().from(runners).where(eq(runners.id, runnerId)).get()?.retiredAt).toBeNull()
    expect(opened.db.select().from(tokens).where(eq(tokens.runnerId, runnerId)).get()?.revokedAt).toBeNull()
  })
})


    test('普通disabled可启用，退役后PATCH拒绝、默认隐藏而显式可查、DELETE幂等', async () => {
      disable()
      const patch = () => app.request('/api/runners/' + runnerId, { method: 'PATCH', headers: { Cookie: cookie, 'content-type': 'application/json' }, body: JSON.stringify({ state: 'active' }) })
      expect((await patch()).status).toBe(200)
      disable()
      expect((await remove()).status).toBe(204)
      const before = opened.db.select().from(runners).where(eq(runners.id, runnerId)).get()!
      expect((await patch()).status).toBe(409)
      const normal = await app.request('/api/runners', { headers: { Cookie: cookie } })
      expect(await normal.json()).toMatchObject({ items: [] })
      const all = await app.request('/api/runners?includeRetired=true', { headers: { Cookie: cookie } })
      expect(await all.json()).toMatchObject({ items: [expect.objectContaining({ id: runnerId, retiredAt: before.retiredAt, online: false })] })
      expect((await remove()).status).toBe(204)
      expect(opened.db.select().from(runners).where(eq(runners.id, runnerId)).get()).toEqual(before)
    })


    function bindTestEndpoint(revokedAt: number | null = null) {
      const endpointId = 'b'.repeat(64)
      opened.db.insert(networkEndpoints).values({ endpointId, kind: 'runner', runnerId, boundAt: 1, revokedAt }).run()
      opened.db.update(runners).set({ irohEndpointId: endpointId, irohEndpointBoundAt: 1, irohEndpointRevokedAt: null }).where(eq(runners.id, runnerId)).run()
      return endpointId
    }
    function revocationFacts(endpointId: string) {
      return {
        registry: opened.db.select().from(networkEndpoints).where(eq(networkEndpoints.endpointId, endpointId)).get()!.revokedAt,
        projection: opened.db.select().from(runners).where(eq(runners.id, runnerId)).get()!.irohEndpointRevokedAt,
      }
    }
    test('未退役两处未撤销、守卫拒绝不修改，退役同步撤销且重复调用不改首次时间', async () => {
      const endpointId = bindTestEndpoint()
      expect(revocationFacts(endpointId)).toEqual({ registry: null, projection: null })
      expect((await remove(true)).status).toBe(409)
      expect(revocationFacts(endpointId)).toEqual({ registry: null, projection: null })
      disable()
      expect((await remove()).status).toBe(204)
      const first = revocationFacts(endpointId)
      expect(first).toEqual({ registry: expect.any(Number), projection: first.registry })
      expect(first.registry).toBeGreaterThan(1)
      // 直接重调共享入口，排除仅靠removeRunner的retired早退掩盖helper覆盖时间的错误。
      opened.db.transaction(tx => revokeRunnerEndpoints(tx, runnerId, first.registry! + 12345))
      expect(revocationFacts(endpointId)).toEqual(first)
      expect((await remove()).status).toBe(204)
      expect(revocationFacts(endpointId)).toEqual(first)
    })
    test('registry已撤销时补投影沿用原时间，不将旧撤销时间刷新成退役时间', async () => {
      const endpointId = bindTestEndpoint(123)
      disable()
      expect((await remove()).status).toBe(204)
      expect(revocationFacts(endpointId)).toEqual({ registry: 123, projection: 123 })
    })
