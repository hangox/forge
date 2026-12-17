// manager/src/__tests__/runner-network.test.ts
//
// D 档 T07：runner 的 Endpoint challenge/bind（13-02 §6.3）+ 跨实体重复（同一 endpointId
// 绑 device 后再绑 runner → ENDPOINT_ALREADY_BOUND，endpointId 主键全局唯一）。

import { generateKeyPairSync, sign, type KeyObject } from 'node:crypto'
import type Database from 'better-sqlite3'
import type { Hono } from 'hono'
import { afterEach, beforeEach, describe, expect, test } from 'vitest'
import { createApp } from '../app.ts'
import { closeDb, openDb, type Db } from '../db/client.ts'
import { projects, tokens } from '../db/schema.ts'
import { buildEndpointBindingMessage } from '../lib/endpoint-proof.ts'
import type { Config } from '../lib/config.ts'
import { hashToken } from '../lib/token.ts'
import { now } from '../lib/time.ts'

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

async function call(method: string, path: string, token: string, body?: unknown) {
  const headers: Record<string, string> = { Authorization: `Bearer ${token}` }
  if (body !== undefined) headers['Content-Type'] = 'application/json'
  const res = await app.request(path, { method, headers, body: body === undefined ? undefined : JSON.stringify(body) })
  return { status: res.status, json: (await res.json()) as any }
}

// 建一个 project + project token（fixture）——机器登记用 project token 鉴权（决策 C）。
function registerProject(name: string) {
  const projectId = `prj_${name}`
  db.insert(projects).values({ id: projectId, name, state: 'active', createdAt: now() }).run()
  const token = `fgp_${name}`
  db.insert(tokens)
    .values({ id: `tok_${name}`, kind: 'project', role: 'admin', hash: hashToken(token), projectId, createdAt: now() })
    .run()
  return { projectId, token }
}

async function registerRunner() {
  const res = await app.request('/v1/runners/register', {
    method: 'POST',
    headers: { Authorization: `Bearer ${BOOTSTRAP_KEY}`, 'Content-Type': 'application/json' },
    body: JSON.stringify({ name: 'r1', hostname: 'h', httpUrl: 'http://127.0.0.1:7979', labels: [], maxConcurrent: 1, workspaceRoot: '/srv/forge' }),
  })
  return (await res.json()) as { runnerId: string; runnerToken: string }
}

function newTestEndpoint() {
  const { privateKey, publicKey } = generateKeyPairSync('ed25519')
  const spki = publicKey.export({ format: 'der', type: 'spki' }) as Buffer
  const endpointId = spki.subarray(12).toString('hex')
  return { privateKey, endpointId }
}

function signEndpointProof(
  privateKey: KeyObject,
  entityKind: 'runner', // M1：machine 已删
  entityId: string,
  challengeId: string,
  nonceB64: string,
): string {
  const message = buildEndpointBindingMessage({
    entityKind,
    entityId,
    challengeId,
    nonce: Buffer.from(nonceB64, 'base64url'),
  })
  return sign(null, message, privateKey).toString('base64url')
}

describe('runner endpoint challenge/bind', () => {
  test('完整绑定流程：challenge → sign → bind', async () => {
    const runner = await registerRunner()
    const ep = newTestEndpoint()

    const ch = await call('POST', '/v1/runners/me/network/challenge', runner.runnerToken)
    expect(ch.status).toBe(200)
    const sig = signEndpointProof(ep.privateKey, 'runner', runner.runnerId, ch.json.challengeId, ch.json.nonce)
    const bind = await call('PUT', '/v1/runners/me/network-endpoint', runner.runnerToken, {
      endpointId: ep.endpointId,
      challengeId: ch.json.challengeId,
      signature: sig,
    })
    expect(bind.status).toBe(200)
    expect(bind.json.endpointId).toBe(ep.endpointId)
  })


  test('验签失败（错 entityId 签名）→ 401 ENDPOINT_PROOF_INVALID', async () => {
    const runner = await registerRunner()
    const ep = newTestEndpoint()

    const ch = await call('POST', '/v1/runners/me/network/challenge', runner.runnerToken)
    // 用错误的 entityId 签名（runner.runnerId 换成 'run_wrong'）。
    const sig = signEndpointProof(ep.privateKey, 'runner', 'run_wrong', ch.json.challengeId, ch.json.nonce)
    const bind = await call('PUT', '/v1/runners/me/network-endpoint', runner.runnerToken, {
      endpointId: ep.endpointId,
      challengeId: ch.json.challengeId,
      signature: sig,
    })
    expect(bind.status).toBe(401)
    expect(bind.json.code).toBe('ENDPOINT_PROOF_INVALID')
  })
})
