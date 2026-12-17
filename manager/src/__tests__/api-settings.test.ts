// manager/src/__tests__/api-settings.test.ts
//
// T9 负载感知调度开关的 HTTP 层集成测试：
// - 默认种子为开启，覆写门槛默认为 30；
// - admin PATCH 后，同一进程的 GET 立即看到新值（不依赖重启/查库）；
// - readonly 只能读，不能改；
// - manager 重启后从 settings 表恢复上一次值。

import type Database from 'better-sqlite3'
import type { Hono } from 'hono'
import { mkdtempSync, rmSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { afterEach, beforeEach, describe, expect, test } from 'vitest'
import { createApp } from '../app.ts'
import { closeDb, openDb, type Db } from '../db/client.ts'
import type { Config } from '../lib/config.ts'

const BOOTSTRAP_KEY = 'test-bootstrap-key'

let sqlite: Database.Database
let db: Db
let app: Hono
let config: Config

beforeEach(() => {
  const opened = openDb(':memory:')
  sqlite = opened.sqlite
  db = opened.db
  config = { port: 0, dbPath: ':memory:', bootstrapKey: BOOTSTRAP_KEY, protocolCompatibility: 'observe' }
  ;({ app } = createApp(db, config))
})

afterEach(() => {
  closeDb(sqlite)
})

async function call(method: string, path: string, opts: { cookie?: string; body?: unknown } = {}) {
  const headers: Record<string, string> = {}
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

function cookieFrom(headers: Headers): string {
  const raw = headers.get('set-cookie')
  if (!raw) throw new Error('响应没有 Set-Cookie 头')
  return raw.split(';')[0]!
}

async function loginBootstrap(): Promise<string> {
  const res = await call('POST', '/api/session', { body: { token: BOOTSTRAP_KEY } })
  return cookieFrom(res.headers)
}

async function loginReadonly(): Promise<string> {
  const adminCookie = await loginBootstrap()
  const tokenRes = await call('POST', '/api/tokens', { cookie: adminCookie, body: { role: 'readonly', name: '只读' } })
  expect(tokenRes.status).toBe(200)
  const login = await call('POST', '/api/session', { body: { token: tokenRes.json.token } })
  return cookieFrom(login.headers)
}

describe('/api/settings/load-aware-scheduling', () => {
  test('未登录 ⇒ GET 401', async () => {
    const res = await call('GET', '/api/settings/load-aware-scheduling')
    expect(res.status).toBe(401)
  })

  test('默认种子为 true', async () => {
    const cookie = await loginBootstrap()
    const res = await call('GET', '/api/settings/load-aware-scheduling', { cookie })
    expect(res.status).toBe(200)
    expect(res.json).toEqual({ enabled: true, threshold: 30 })
  })

  test('PATCH 后 GET 立即看到新值，不需要重启 manager', async () => {
    const cookie = await loginBootstrap()

    const patched = await call('PATCH', '/api/settings/load-aware-scheduling', { cookie, body: { enabled: false } })
    expect(patched.status).toBe(200)
    expect(patched.json).toEqual({ enabled: false, threshold: 30 })

    const readBack = await call('GET', '/api/settings/load-aware-scheduling', { cookie })
    expect(readBack.status).toBe(200)
    expect(readBack.json).toEqual({ enabled: false, threshold: 30 })
  })

  test('readonly 会话可读但不能 PATCH', async () => {
    const cookie = await loginReadonly()

    const read = await call('GET', '/api/settings/load-aware-scheduling', { cookie })
    expect(read.status).toBe(200)
    expect(read.json).toEqual({ enabled: true, threshold: 30 })

    const patch = await call('PATCH', '/api/settings/load-aware-scheduling', { cookie, body: { enabled: false } })
    expect(patch.status).toBe(403)
    expect(patch.json.code).toBe('ROLE_FORBIDDEN')
  })

  test('PATCH 可热更新 threshold，且 GET 立即返回新值', async () => {
    const cookie = await loginBootstrap()
    const patched = await call('PATCH', '/api/settings/load-aware-scheduling', { cookie, body: { threshold: 1000 } })
    expect(patched.status).toBe(200)
    expect(patched.json).toEqual({ enabled: true, threshold: 1000 })
    const readBack = await call('GET', '/api/settings/load-aware-scheduling', { cookie })
    expect(readBack.json).toEqual({ enabled: true, threshold: 1000 })
  })

  test('PATCH threshold 必须是正数，且空 patch 被拒绝', async () => {
    const cookie = await loginBootstrap()
    for (const body of [{ threshold: 0 }, { threshold: -1 }, { threshold: '30' }, {}]) {
      const res = await call('PATCH', '/api/settings/load-aware-scheduling', { cookie, body })
      expect(res.status).toBe(400)
      expect(res.json.code).toBe('INVALID_BODY')
    }
  })

  test('PATCH 请求体必须是 boolean', async () => {
    const cookie = await loginBootstrap()
    const res = await call('PATCH', '/api/settings/load-aware-scheduling', { cookie, body: { enabled: 'false' } })
    expect(res.status).toBe(400)
    expect(res.json.code).toBe('INVALID_BODY')
  })

  test('manager 重启后从 settings 表恢复 PATCH 的值', async () => {
    const dir = mkdtempSync(join(tmpdir(), 'forge-settings-test-'))
    const dbPath = join(dir, 'forge.db')
    let firstSqlite: Database.Database | undefined
    let secondSqlite: Database.Database | undefined
    try {
      const first = openDb(dbPath)
      firstSqlite = first.sqlite
      const firstConfig: Config = { port: 0, dbPath, bootstrapKey: BOOTSTRAP_KEY, protocolCompatibility: 'observe' }
      const firstApp = createApp(first.db, firstConfig).app
      const firstLogin = await firstApp.request('/api/session', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ token: BOOTSTRAP_KEY }),
      })
      const firstCookie = cookieFrom(firstLogin.headers)
      const patch = await firstApp.request('/api/settings/load-aware-scheduling', {
        method: 'PATCH',
        headers: { Cookie: firstCookie, 'Content-Type': 'application/json' },
        body: JSON.stringify({ enabled: false, threshold: 1000 }),
      })
      expect(patch.status).toBe(200)
      closeDb(firstSqlite)
      firstSqlite = undefined

      const second = openDb(dbPath)
      secondSqlite = second.sqlite
      const secondApp = createApp(second.db, firstConfig).app
      const secondLogin = await secondApp.request('/api/session', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ token: BOOTSTRAP_KEY }),
      })
      const secondCookie = cookieFrom(secondLogin.headers)
      const readBack = await secondApp.request('/api/settings/load-aware-scheduling', {
        headers: { Cookie: secondCookie },
      })
      expect(readBack.status).toBe(200)
      expect(await readBack.json()).toEqual({ enabled: false, threshold: 1000 })
    } finally {
      if (firstSqlite) closeDb(firstSqlite)
      if (secondSqlite) closeDb(secondSqlite)
      rmSync(dir, { recursive: true, force: true })
    }
  })
})
