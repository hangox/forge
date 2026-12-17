// manager/src/__tests__/device-network.test.ts
//
// M1（docs/design/16 §三）后只剩一条路由：GET /v1/devices/me/network-parameters。
// machine 的 challenge/bind 路由已删（身份层下线），本文件改为验证：
//   1. network-parameters 照常 200（鉴权链路完整，这是方案 T2 硬门槛要求保留的覆盖）
//   2. 已删的 machine challenge/bind 路径 → 404（确认删除干净、无残留挂载）

import type Database from 'better-sqlite3'
import type { Hono } from 'hono'
import { afterEach, beforeEach, describe, expect, test } from 'vitest'
import { generateKeyPairSync } from 'node:crypto'
import { mkdtempSync, writeFileSync, rmSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { createApp } from '../app.ts'
import { closeDb, openDb, type Db } from '../db/client.ts'
import { projects, tokens } from '../db/schema.ts'
import type { Config } from '../lib/config.ts'
import { hashToken } from '../lib/token.ts'
import { now } from '../lib/time.ts'

const BOOTSTRAP_KEY = 'test-bootstrap-key'
const CAPABILITY_KID = 'cap-key-0000000000000001'

let sqlite: Database.Database
let db: Db
let app: Hono
let tmpDir: string

beforeEach(() => {
  const opened = openDb(':memory:')
  sqlite = opened.sqlite
  db = opened.db
  // network-parameters 要求 capabilitySigner（没配 key 时 503 CAPABILITY_KEY_UNAVAILABLE），
  // 这里生成临时 Ed25519 key——跟 network-capabilities.test.ts 同一个做法。
  tmpDir = mkdtempSync(join(tmpdir(), 'devnet-'))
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
  }
  ;({ app } = createApp(db, config))
})

afterEach(() => {
  closeDb(sqlite)
  rmSync(tmpDir, { recursive: true, force: true })
})

function registerProject(name = 'proj') {
  const projectId = `prj_${name}`
  db.insert(projects).values({ id: projectId, name, state: 'active', createdAt: now() }).run()
  const token = `fgp_${name}`
  db.insert(tokens)
    .values({ id: `tok_${name}`, kind: 'project', role: 'admin', hash: hashToken(token), projectId, createdAt: now() })
    .run()
  return { projectId, token }
}

describe('GET /v1/devices/me/network-parameters（M1 后唯一保留的 client 路由）', () => {
  test('project token → 200，带 relayUrls / dataPlaneWireVersion / capabilityKeys（T2 覆盖）', async () => {
    const proj = registerProject()
    const res = await app.request('/v1/devices/me/network-parameters', {
      headers: { Authorization: `Bearer ${proj.token}` },
    })
    expect(res.status).toBe(200)
    const json = (await res.json()) as { relayUrls: string[]; dataPlaneWireVersion: number; capabilityKeys: unknown[] }
    expect(Array.isArray(json.relayUrls)).toBe(true)
    expect(json.dataPlaneWireVersion).toBeGreaterThan(0)
    expect(Array.isArray(json.capabilityKeys)).toBe(true)
  })

  test('无鉴权 → 401（不是匿名开放）', async () => {
    const res = await app.request('/v1/devices/me/network-parameters')
    expect(res.status).toBe(401)
  })
})

describe('已删的 machine challenge/bind 路径（M1 确认删除干净）', () => {
  test('POST /v1/devices/me/network/challenge → 404（路由不存在）', async () => {
    const proj = registerProject()
    const res = await app.request('/v1/devices/me/network/challenge', {
      method: 'POST',
      headers: { Authorization: `Bearer ${proj.token}`, 'Content-Type': 'application/json' },
      body: JSON.stringify({ endpointId: '0'.repeat(64) }),
    })
    expect(res.status).toBe(404)
  })

  test('PUT /v1/devices/me/network-endpoint → 404（路由不存在）', async () => {
    const proj = registerProject()
    const res = await app.request('/v1/devices/me/network-endpoint', {
      method: 'PUT',
      headers: { Authorization: `Bearer ${proj.token}`, 'Content-Type': 'application/json' },
      body: JSON.stringify({ endpointId: '0'.repeat(64), challengeId: 'nch_x', signature: 'sig' }),
    })
    expect(res.status).toBe(404)
  })
})
