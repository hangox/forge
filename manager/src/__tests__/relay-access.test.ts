// manager/src/__tests__/relay-access.test.ts
//
// D 档 T09：Relay 准入 callout（13-02 §6.5）。严格返回字面小写 true/false（Relay 只接受
// 200 + body true）；M2M token 错返回 401。revoked Endpoint 必须 deny（返回 false）。

import type Database from 'better-sqlite3'
import type { Hono } from 'hono'
import { afterEach, beforeEach, describe, expect, test } from 'vitest'
import { createApp } from '../app.ts'
import { closeDb, openDb, type Db } from '../db/client.ts'
import { eq } from 'drizzle-orm'
import { networkEndpoints, runners } from '../db/schema.ts'
import type { Config } from '../lib/config.ts'

const BOOTSTRAP_KEY = 'test-bootstrap-key'
const RELAY_TOKEN = 'relay-access-token'
const ENDPOINT_ID = '0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef'

let sqlite: Database.Database
let db: Db
let app: Hono

beforeEach(() => {
  const opened = openDb(':memory:')
  sqlite = opened.sqlite
  db = opened.db
  const config: Config = {
    port: 0,
    dbPath: ':memory:',
    bootstrapKey: BOOTSTRAP_KEY,
    protocolCompatibility: 'observe',
    relayAccessBearerToken: RELAY_TOKEN,
  }
  ;({ app } = createApp(db, config))
})

afterEach(() => {
  closeDb(sqlite)
})

async function callAccess(token: string, endpointId?: string) {
  const headers: Record<string, string> = { Authorization: `Bearer ${token}` }
  if (endpointId !== undefined) headers['x-iroh-endpoint-id'] = endpointId
  const res = await app.request('/internal/iroh-relay/access', { method: 'POST', headers })
  return { status: res.status, body: await res.text() }
}

function insertEndpoint(endpointId: string, revoked: boolean) {
  // M1：kind 收窄为 runner 后 FK 要求 runnerId 存在——先造一个最小 runner 行（幂等）。
  // callout 本身不看 kind/runnerId，只看 endpointId + revokedAt。
  db.insert(runners)
    .values({ id: 'run_callout_test', name: 'callout-test', hostname: 'h', httpUrl: 'http://127.0.0.1:1', workspaceRoot: '/srv', createdAt: 1 })
    .onConflictDoNothing()
    .run()
  db.insert(networkEndpoints)
    .values({
      endpointId,
      kind: 'runner',
      runnerId: 'run_callout_test',
      boundAt: 1,
      revokedAt: revoked ? 2 : null,
    })
    .run()
}

async function adminCookie(): Promise<string> {
  const res = await app.request('/api/session', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ token: BOOTSTRAP_KEY }),
  })
  return (res.headers.get('set-cookie') ?? '').split(';')[0] ?? ''
}

describe('Relay access callout', () => {
  test('active Endpoint → 200 + 字面 true', async () => {
    insertEndpoint(ENDPOINT_ID, false)
    const res = await callAccess(RELAY_TOKEN, ENDPOINT_ID)
    expect(res.status).toBe(200)
    expect(res.body).toBe('true')
  })

  test('revoked Endpoint → 200 + 字面 false（deny）', async () => {
    insertEndpoint(ENDPOINT_ID, true)
    const res = await callAccess(RELAY_TOKEN, ENDPOINT_ID)
    expect(res.status).toBe(200)
    expect(res.body).toBe('false')
  })

  test('不存在的 Endpoint → 200 + false', async () => {
    const res = await callAccess(RELAY_TOKEN, ENDPOINT_ID)
    expect(res.status).toBe(200)
    expect(res.body).toBe('false')
  })

  test('非法 endpointId（非 64 hex）→ 200 + false', async () => {
    const res = await callAccess(RELAY_TOKEN, 'not-a-valid-endpoint')
    expect(res.status).toBe(200)
    expect(res.body).toBe('false')
  })

  test('M2M token 错 → 401', async () => {
    insertEndpoint(ENDPOINT_ID, false)
    const res = await callAccess('wrong-token', ENDPOINT_ID)
    expect(res.status).toBe(401)
  })
})

// 吊销 → Relay 准入的完整链路（步骤 5 决策 D1）：不直接改库，走真实的
// POST /api/endpoints/:id/revoke 管理端点，确认它落进 networkEndpoints.revokedAt 后，
// relay-access 的下一次 callout 立刻拒绝。双向都测——未吊销放行、吊销后拒绝。
describe('吊销 → Relay 准入完整链路', () => {
  test('未吊销 → 放行 true；直接置 revokedAt 后 → 拒绝 false（M1：revoke 端点已删，改直插 DB 造吊销）', async () => {
    insertEndpoint(ENDPOINT_ID, false)
    const cookie = await adminCookie()
    // 未吊销 → 放行
    const allow = await callAccess(RELAY_TOKEN, ENDPOINT_ID)
    expect(allow.status).toBe(200)
    expect(allow.body).toBe('true')
    // 直接改库置 revokedAt（revoke 端点在 M1 已删——callout 的判定不依赖那个端点，
    // 只要 revokedAt 非空就拒绝，这是这个测试仍然有效的原因）
    db.update(networkEndpoints).set({ revokedAt: 2 }).where(eq(networkEndpoints.endpointId, ENDPOINT_ID)).run()
    const deny = await callAccess(RELAY_TOKEN, ENDPOINT_ID)
    expect(deny.status).toBe(200)
    expect(deny.body).toBe('false')
  })
})

// reviewer 抓到的 fail-open 反证：relayAccessBearerToken 未配置时，空 token 不能恰好因为
// 「expected='' 与空 token 长度相等」而放行——必须 fail-closed 401。
describe('Relay auth fail-closed', () => {
  test('未配置 relayAccessBearerToken 时，空/缺 token 请求 → 401（不 200）', async () => {
    const opened = openDb(':memory:')
    const config: Config = { port: 0, dbPath: ':memory:', bootstrapKey: BOOTSTRAP_KEY, protocolCompatibility: 'observe' }
    const { app: localApp } = createApp(opened.db, config)

    const noHeader = await localApp.request('/internal/iroh-relay/access', { method: 'POST' })
    expect(noHeader.status).toBe(401)

    const emptyBearer = await localApp.request('/internal/iroh-relay/access', {
      method: 'POST',
      headers: { Authorization: 'Bearer ' },
    })
    expect(emptyBearer.status).toBe(401)

    closeDb(opened.sqlite)
  })
})
