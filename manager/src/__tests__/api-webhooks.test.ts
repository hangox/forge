// manager/src/__tests__/api-webhooks.test.ts
//
// /api/webhooks/*、/api/alerts/active、/api/settings/alerts 管理面集成测试：
//   - admin CRUD、secret 不回显（hasSecret）、留空不覆盖、clearSecret 清空；
//   - readonly 鉴权（写接口/测试发送均 403 ROLE_FORBIDDEN，GET URL 强制脱敏）；
//   - POST /:id/test 对接真实本地 HTTP Mock Server 并写入投递历史；
//   - 删除目标后保留 webhook_deliveries 审计记录；
//   - /api/alerts/active 与 /api/settings/alerts 热生效与参数校验。

import http from 'node:http'
import type Database from 'better-sqlite3'
import type { Hono } from 'hono'
import { afterEach, beforeEach, describe, expect, test } from 'vitest'
import { createApp } from '../app.ts'
import { closeDb, openDb, type Db } from '../db/client.ts'
import { runners as runnersTable } from '../db/schema.ts'
import type { AppDeps } from '../deps.ts'
import type { Config } from '../lib/config.ts'
import { newRunnerId } from '../lib/id.ts'

const BOOTSTRAP_KEY = 'test-bootstrap-key'

let sqlite: Database.Database
let db: Db
let app: Hono
let deps: AppDeps
let server: http.Server | null = null
let baseUrl = ''

async function startMockServer(
  handler: (req: http.IncomingMessage, body: string, res: http.ServerResponse) => void,
): Promise<string> {
  server = http.createServer((req, res) => {
    const chunks: Buffer[] = []
    req.on('data', (chunk) => chunks.push(chunk as Buffer))
    req.on('end', () => handler(req, Buffer.concat(chunks).toString('utf8'), res))
  })
  await new Promise<void>((resolve) => server!.listen(0, '127.0.0.1', () => resolve()))
  const addr = server.address() as { port: number }
  baseUrl = `http://127.0.0.1:${addr.port}`
  return baseUrl
}

beforeEach(() => {
  const opened = openDb(':memory:')
  sqlite = opened.sqlite
  db = opened.db
  const config: Config = { port: 0, dbPath: ':memory:', bootstrapKey: BOOTSTRAP_KEY, protocolCompatibility: 'observe' }
  ;({ app, deps } = createApp(db, config))
})

afterEach(async () => {
  deps.alertWatcher.close()
  deps.webhookDispatcher.close()
  if (server) {
    server.closeAllConnections?.()
    await new Promise<void>((resolve) => server!.close(() => resolve()))
    server = null
  }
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

async function loginReadonly(adminCookie: string): Promise<string> {
  const tokenRes = await call('POST', '/api/tokens', { cookie: adminCookie, body: { role: 'readonly', name: '只读同事' } })
  expect(tokenRes.status).toBe(200)
  const login = await call('POST', '/api/session', { body: { token: tokenRes.json.token } })
  return cookieFrom(login.headers)
}

describe('/api/webhooks、/api/alerts 与 /api/settings/alerts', () => {
  test('未登录访问全部管理面接口返回 401', async () => {
    expect((await call('GET', '/api/webhooks')).status).toBe(401)
    expect((await call('GET', '/api/webhooks/deliveries')).status).toBe(401)
    expect((await call('GET', '/api/alerts/active')).status).toBe(401)
    expect((await call('GET', '/api/settings/alerts')).status).toBe(401)
  })

  test('A11：CRUD、secret 不回显、留空保持、clearSecret 清空、readonly 脱敏与 403', async () => {
    const adminCookie = await loginBootstrap()
    const readonlyCookie = await loginReadonly(adminCookie)

    // 创建 POPO 目标（含 secret 与 URL token）
    const created = await call('POST', '/api/webhooks', {
      cookie: adminCookie,
      body: {
        name: 'iOS POPO 群机器人',
        format: 'popo',
        url: 'https://open.chat.example.com/open-apis/robots/v1/hook/RealSecretHookToken?foo=bar',
        secret: 'my-signing-secret',
        events: ['runner.offline', 'runner.recovered'],
        runnerTagsFilter: ['acme-app-ios'],
        cooldownSeconds: 120,
      },
    })
    expect(created.status).toBe(201)
    expect(created.json.hasSecret).toBe(true)
    expect(created.json).not.toHaveProperty('secret')
    const targetId = created.json.id as string

    // admin 看到完整 URL，readonly 只看到脱敏 URL
    const adminList = await call('GET', '/api/webhooks', { cookie: adminCookie })
    expect(adminList.status).toBe(200)
    expect(adminList.json.items[0].url).toContain('RealSecretHookToken')
    expect(adminList.json.items[0].hasSecret).toBe(true)

    const readonlyList = await call('GET', '/api/webhooks', { cookie: readonlyCookie })
    expect(readonlyList.status).toBe(200)
    expect(readonlyList.json.items[0].url).toBe('https://open.chat.example.com/open-apis/robots/v1/hook/***?foo=***')
    expect(readonlyList.json.items[0].hasSecret).toBe(true)

    // readonly 调用写接口与测试接口均 403
    expect(
      (
        await call('POST', '/api/webhooks', {
          cookie: readonlyCookie,
          body: { name: 'x', format: 'generic', url: 'http://127.0.0.1/h', events: ['runner.offline'] },
        })
      ).status,
    ).toBe(403)
    expect((await call('PATCH', `/api/webhooks/${targetId}`, { cookie: readonlyCookie, body: { enabled: false } })).status).toBe(403)
    expect((await call('DELETE', `/api/webhooks/${targetId}`, { cookie: readonlyCookie })).status).toBe(403)
    expect((await call('POST', `/api/webhooks/${targetId}/test`, { cookie: readonlyCookie })).status).toBe(403)

    // PATCH 留空 secret 保持原值不变；传 clearSecret: true 才清空
    const keepSecret = await call('PATCH', `/api/webhooks/${targetId}`, {
      cookie: adminCookie,
      body: { name: 'iOS POPO 群机器人 v2', secret: '' },
    })
    expect(keepSecret.status).toBe(200)
    expect(keepSecret.json.hasSecret).toBe(true)

    const cleared = await call('PATCH', `/api/webhooks/${targetId}`, {
      cookie: adminCookie,
      body: { clearSecret: true },
    })
    expect(cleared.status).toBe(200)
    expect(cleared.json.hasSecret).toBe(false)

    // 非法 URL 拒绝（云元数据地址 / ftp）
    expect(
      (
        await call('POST', '/api/webhooks', {
          cookie: adminCookie,
          body: { name: 'bad', format: 'generic', url: 'http://169.254.169.254/latest', events: ['runner.offline'] },
        })
      ).status,
    ).toBe(400)
  })

  test('POST /:id/test 真实送达 Mock Server、写入投递历史，且删目标后保留审计记录', async () => {
    let lastBody: Record<string, unknown> | null = null
    await startMockServer((_req, body, res) => {
      lastBody = JSON.parse(body) as Record<string, unknown>
      res.writeHead(200, { 'Content-Type': 'application/json' })
      res.end(JSON.stringify({ data: { msgId: 'm_1' }, errcode: 0, errmsg: 'ok' }))
    })

    const adminCookie = await loginBootstrap()
    const created = await call('POST', '/api/webhooks', {
      cookie: adminCookie,
      body: {
        name: 'POPO 联调群',
        format: 'popo',
        url: `${baseUrl}/open-apis/robots/v1/hook/mock`,
        secret: 'popo-sec',
        events: ['runner.offline'],
      },
    })
    const targetId = created.json.id as string

    const testRes = await call('POST', `/api/webhooks/${targetId}/test`, { cookie: adminCookie })
    expect(testRes.status).toBe(200)
    expect(testRes.json.ok).toBe(true)
    expect(testRes.json.httpStatus).toBe(200)
    expect(lastBody).toHaveProperty('message')
    expect(lastBody).toHaveProperty('timestamp')
    expect(lastBody).toHaveProperty('signData')

    const deliveries = await call('GET', `/api/webhooks/deliveries?targetId=${targetId}`, { cookie: adminCookie })
    expect(deliveries.status).toBe(200)
    expect(deliveries.json.total).toBe(1)
    expect(deliveries.json.items[0].eventType).toBe('webhook.test')
    expect(deliveries.json.items[0].status).toBe('succeeded')

    // 删除目标后，历史投递记录仍然存在
    expect((await call('DELETE', `/api/webhooks/${targetId}`, { cookie: adminCookie })).status).toBe(204)
    const afterDelete = await call('GET', `/api/webhooks/deliveries?targetId=${targetId}`, { cookie: adminCookie })
    expect(afterDelete.status).toBe(200)
    expect(afterDelete.json.total).toBe(1)
    expect(afterDelete.json.items[0].targetNameSnapshot).toBe('POPO 联调群')
  })

  test('popo_app：必填校验、默认 Base URL、readonly 脱敏 AppKey 与端到端发送', async () => {
    await startMockServer((req, body, res) => {
      if (req.url === '/open-apis/robots/v1/token') {
        res.writeHead(200, { 'Content-Type': 'application/json' })
        res.end(JSON.stringify({ errcode: 0, errmsg: '成功', data: { accessToken: 'app_tok_e2e', accessExpiredAt: Date.now() + 3600_000 } }))
        return
      }
      if (req.url === '/open-apis/robots/v1/im/send-msg') {
        expect(req.headers['open-access-token']).toBe('app_tok_e2e')
        const payload = JSON.parse(body) as { receiver: string; msgType: string; message: Record<string, unknown> }
        expect(payload.msgType).toBe('card')
        expect(payload.message.templateUuid).toBe('series_demo_card')
        res.writeHead(200, { 'Content-Type': 'application/json' })
        res.end(JSON.stringify({ errcode: 0, errmsg: 'ok', data: { msgInfo: { [payload.receiver]: 'msg_app_1' } } }))
        return
      }
      res.writeHead(404).end()
    })

    const adminCookie = await loginBootstrap()
    const readonlyCookie = await loginReadonly(adminCookie)

    // 缺少 appKey/secret/receiver 拒绝
    const missingFields = await call('POST', '/api/webhooks', {
      cookie: adminCookie,
      body: { name: 'bad-app', format: 'popo_app', events: ['runner.offline'] },
    })
    expect(missingFields.status).toBe(400)

    // 不传 url 时默认填 https://open.chat.example.com；此处指向 mock baseUrl 测发送
    const createdDefaultUrl = await call('POST', '/api/webhooks', {
      cookie: adminCookie,
      body: {
        name: 'POPO 应用机器人默认域名',
        format: 'popo_app',
        appKey: 'DEMO9999888777',
        secret: 'app-secret-xyz',
        receiver: '1234567',
        cardTemplateId: 'series_demo_card',
        events: ['runner.offline'],
      },
    })
    expect(createdDefaultUrl.status).toBe(201)
    expect(createdDefaultUrl.json.url).toBe('https://open.chat.example.com')
    expect(createdDefaultUrl.json.appKey).toBe('DEMO9999888777')
    expect(createdDefaultUrl.json.receiver).toBe('1234567')
    expect(createdDefaultUrl.json.cardTemplateId).toBe('series_demo_card')
    expect(createdDefaultUrl.json.hasSecret).toBe(true)

    const readonlyList = await call('GET', '/api/webhooks', { cookie: readonlyCookie })
    expect(readonlyList.status).toBe(200)
    expect(readonlyList.json.items[0].appKey).toBe('DEMO***')
    expect(readonlyList.json.items[0].receiver).toBe('1234567')

    // clearSecret 在 popo_app 上拒绝
    const clearDenied = await call('PATCH', `/api/webhooks/${createdDefaultUrl.json.id}`, {
      cookie: adminCookie,
      body: { clearSecret: true },
    })
    expect(clearDenied.status).toBe(400)

    // 更新为 mock baseUrl 后实测 sendTest
    const patched = await call('PATCH', `/api/webhooks/${createdDefaultUrl.json.id}`, {
      cookie: adminCookie,
      body: { url: baseUrl },
    })
    expect(patched.status).toBe(200)

    const testRes = await call('POST', `/api/webhooks/${createdDefaultUrl.json.id}/test`, { cookie: adminCookie })
    expect(testRes.status).toBe(200)
    expect(testRes.json.ok).toBe(true)
    expect(testRes.json.responseSnippet).toContain('msg_app_1')
  })

  test('/api/alerts/active 与 /api/settings/alerts 热更新与校验', async () => {
    const adminCookie = await loginBootstrap()
    const readonlyCookie = await loginReadonly(adminCookie)

    // 写入一条活跃告警
    const rId = newRunnerId()
    const t = Date.now()
    db.insert(runnersTable)
      .values({
        id: rId,
        name: 'runner-mac-1-ios-host',
        hostname: 'gl4.local',
        httpUrl: 'http://10.0.0.4:7979',
        labels: [],
        tags: ['acme-app-ios'],
        maxConcurrent: 1,
        workspaceRoot: '/srv/forge',
        executorKind: 'native',
        state: 'active',
        lastHeartbeatAt: t - 120_000,
        createdAt: t,
      })
      .run()
    deps.alertWatcher.stateStore.upsertState({
      runnerId: rId,
      alertKey: 'offline',
      status: 'firing',
      firedAt: t - 30_000,
      lastPayloadJson: JSON.stringify({
        event: 'runner.offline',
        severity: 'critical',
        summary: 'Runner runner-mac-1-ios-host 心跳超时离线',
        details: { silentSeconds: 120 },
      }),
      updatedAt: t,
    })

    const active = await call('GET', '/api/alerts/active', { cookie: readonlyCookie })
    expect(active.status).toBe(200)
    expect(active.json.items).toHaveLength(1)
    expect(active.json.items[0].runnerName).toBe('runner-mac-1-ios-host')

    // 读取与更新告警设置
    const initSettings = await call('GET', '/api/settings/alerts', { cookie: readonlyCookie })
    expect(initSettings.status).toBe(200)
    expect(initSettings.json).toEqual({
      offlineThresholdSeconds: 60,
      tunnelThresholdSeconds: 60,
      diskRecoveryPct: 15,
      managerPublicUrl: '',
    })

    expect(
      (await call('PATCH', '/api/settings/alerts', { cookie: readonlyCookie, body: { offlineThresholdSeconds: 90 } })).status,
    ).toBe(403)

    const patched = await call('PATCH', '/api/settings/alerts', {
      cookie: adminCookie,
      body: { offlineThresholdSeconds: 90, diskRecoveryPct: 20, managerPublicUrl: 'https://forge.internal/' },
    })
    expect(patched.status).toBe(200)
    expect(patched.json).toEqual({
      offlineThresholdSeconds: 90,
      tunnelThresholdSeconds: 60,
      diskRecoveryPct: 20,
      managerPublicUrl: 'https://forge.internal',
    })
    expect(deps.alertSettings.offlineThresholdSeconds).toBe(90)

    // diskRecoveryPct <= 10 拒绝
    const invalid = await call('PATCH', '/api/settings/alerts', {
      cookie: adminCookie,
      body: { diskRecoveryPct: 10 },
    })
    expect(invalid.status).toBe(400)
  })

  test('/api/webhooks/subscriptions 新增群聊与成员订阅、冲突校验、readonly 拦截及发送测试', async () => {
    const sentPayloads: Array<{ receiver: string; message: Record<string, unknown> }> = []
    await startMockServer((req, body, res) => {
      if (req.url === '/open-apis/robots/v1/token') {
        res.writeHead(200, { 'Content-Type': 'application/json' })
        res.end(JSON.stringify({ errcode: 0, errmsg: 'ok', data: { accessToken: 'tok_sub_group', accessExpiredAt: Date.now() + 3600_000 } }))
        return
      }
      if (req.url === '/open-apis/robots/v1/im/send-msg') {
        const parsed = JSON.parse(body) as { receiver: string; message: Record<string, unknown> }
        sentPayloads.push(parsed)
        res.writeHead(200, { 'Content-Type': 'application/json' })
        res.end(JSON.stringify({ errcode: 0, errmsg: 'ok', data: { msgInfo: { [parsed.receiver]: 'msg_sub_1' } } }))
        return
      }
      res.writeHead(404).end()
    })

    const adminCookie = await loginBootstrap()
    const readonlyCookie = await loginReadonly(adminCookie)

    // 先启用一个发信机器人
    const botRes = await call('POST', '/api/webhooks', {
      cookie: adminCookie,
      body: {
        name: 'Forge构建告警',
        format: 'popo_app',
        url: baseUrl,
        appKey: 'DEMO9GROUP',
        secret: 'sec_group',
        events: ['runner.offline'],
      },
    })
    expect(botRes.status).toBe(201)

    // readonly 不允许创建群订阅或发送测试
    expect(
      (
        await call('POST', '/api/webhooks/subscriptions', {
          cookie: readonlyCookie,
          body: { target: '8800123', events: ['runner.offline'] },
        })
      ).status,
    ).toBe(403)

    // admin 新增 POPO 群 ID 订阅（纯数字）与普通任意域名邮箱订阅
    const createdGroup = await call('POST', '/api/webhooks/subscriptions', {
      cookie: adminCookie,
      body: {
        target: '8800123',
        events: ['runner.offline', 'runner.recovered'],
        runnerTagsFilter: ['acme-app-ios'],
        cooldownSeconds: 600,
      },
    })
    expect(createdGroup.status).toBe(201)
    expect(createdGroup.json).toMatchObject({
      email: '8800123',
      enabled: true,
      runnerTagsFilter: ['acme-app-ios'],
      cooldownSeconds: 600,
    })

    const createdEmail = await call('POST', '/api/webhooks/subscriptions', {
      cookie: adminCookie,
      body: {
        target: 'dev@example.org',
        events: ['runner.fault'],
      },
    })
    expect(createdEmail.status).toBe(201)
    expect(createdEmail.json.email).toBe('dev@example.org')

    // 重复目标返回 409 NAME_TAKEN
    const dup = await call('POST', '/api/webhooks/subscriptions', {
      cookie: adminCookie,
      body: { target: '8800123', events: ['runner.offline'] },
    })
    expect(dup.status).toBe(409)
    expect(dup.json.code).toBe('NAME_TAKEN')

    // 非法目标返回 400 INVALID_BODY
    expect(
      (
        await call('POST', '/api/webhooks/subscriptions', {
          cookie: adminCookie,
          body: { target: 'bad_target', events: ['runner.offline'] },
        })
      ).status,
    ).toBe(400)

    // 管理员向群聊订阅触发测试通知（直推到群 ID）
    expect((await call('POST', `/api/webhooks/subscriptions/${createdGroup.json.id}/test`, { cookie: readonlyCookie })).status).toBe(403)
    const testGroup = await call('POST', `/api/webhooks/subscriptions/${createdGroup.json.id}/test`, { cookie: adminCookie })
    expect(testGroup.status).toBe(200)
    expect(testGroup.json.ok).toBe(true)
    expect(sentPayloads).toHaveLength(1)
    expect(sentPayloads[0]!.receiver).toBe('8800123')
    expect(JSON.stringify(sentPayloads[0]!.message)).toContain('群聊告警订阅测试通知')
  })
})
