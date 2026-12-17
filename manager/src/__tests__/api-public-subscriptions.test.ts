// manager/src/__tests__/api-public-subscriptions.test.ts
//
// /api/public/subscriptions/* 与 /api/webhooks/subscriptions/* 集成测试，
// 以及 popo_app 多接收人与纯订阅通道分发测试。

import http from 'node:http'
import type Database from 'better-sqlite3'
import type { Hono } from 'hono'
import { afterEach, beforeEach, describe, expect, test } from 'vitest'
import { createApp } from '../app.ts'
import { closeDb, openDb, type Db } from '../db/client.ts'
import { subscriptionTokens, webhookDeliveries } from '../db/schema.ts'
import type { AppDeps } from '../deps.ts'
import type { Config } from '../lib/config.ts'
import { hashToken } from '../lib/token.ts'

const BOOTSTRAP_KEY = 'test-bootstrap-key'

let sqlite: Database.Database
let db: Db
let app: Hono
let deps: AppDeps
let server: http.Server | null = null

async function startMockPopoServer() {
  const sentMessages: Array<{ receiver: string; msgType: string; message: Record<string, unknown> }> = []
  server = http.createServer((req, res) => {
    const chunks: Buffer[] = []
    req.on('data', (chunk) => chunks.push(chunk as Buffer))
    req.on('end', () => {
      const body = Buffer.concat(chunks).toString('utf8')
      if (req.url === '/open-apis/robots/v1/token') {
        res.writeHead(200, { 'Content-Type': 'application/json' })
        res.end(
          JSON.stringify({
            errcode: 0,
            errmsg: 'ok',
            data: { accessToken: 'mock_tok_sub', accessExpiredAt: Date.now() + 3600_000 },
          }),
        )
        return
      }
      if (req.url === '/open-apis/robots/v1/im/send-msg') {
        const payload = JSON.parse(body) as {
          receiver: string
          msgType: string
          message: Record<string, unknown>
        }
        sentMessages.push(payload)
        res.writeHead(200, { 'Content-Type': 'application/json' })
        res.end(
          JSON.stringify({
            errcode: 0,
            errmsg: 'ok',
            data: { msgInfo: { [payload.receiver]: `msg_${sentMessages.length}` } },
          }),
        )
        return
      }
      res.writeHead(404)
      res.end()
    })
  })
  await new Promise<void>((resolve) => server!.listen(0, '127.0.0.1', () => resolve()))
  const addr = server.address() as { port: number }
  return { baseUrl: `http://127.0.0.1:${addr.port}`, sentMessages }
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

async function call(
  method: string,
  path: string,
  opts: { cookie?: string; subToken?: string; body?: unknown } = {},
) {
  const headers: Record<string, string> = {}
  if (opts.cookie) headers.Cookie = opts.cookie
  if (opts.subToken) headers['X-Subscription-Token'] = opts.subToken
  if (opts.body !== undefined) headers['Content-Type'] = 'application/json'
  const res = await app.request(path, {
    method,
    headers,
    body: opts.body !== undefined ? JSON.stringify(opts.body) : undefined,
  })
  const text = await res.text()
  return { status: res.status, json: text.length > 0 ? JSON.parse(text) : null, headers: res.headers }
}

async function loginBootstrap(): Promise<string> {
  const res = await call('POST', '/api/session', { body: { token: BOOTSTRAP_KEY } })
  const raw = res.headers.get('set-cookie')!
  return raw.split(';')[0]!
}

describe('个人自助告警订阅与 popo_app 多接收人分发', () => {
  test('完整闭环：meta 状态、Magic Link 发送与审计脱敏、CRUD、测试发送、退订与管理面控制', async () => {
    const adminCookie = await loginBootstrap()
    const { baseUrl, sentMessages } = await startMockPopoServer()

    // 未配置机器人与公网地址前 meta.available=false
    const meta0 = await call('GET', '/api/public/subscriptions/meta')
    expect(meta0.status).toBe(200)
    expect(meta0.json.available).toBe(false)
    expect(meta0.json.managerPublicUrlConfigured).toBe(false)

    // 创建留空 receiver 的 popo_app 纯订阅发信机器人 + 配置 managerPublicUrl
    const botRes = await call('POST', '/api/webhooks', {
      cookie: adminCookie,
      body: {
        name: 'Forge构建告警',
        format: 'popo_app',
        url: baseUrl,
        appKey: 'DEMO9SUB1234',
        receiver: '',
        cardTemplateId: 'series_demo_card',
        secret: 'sub-app-secret',
        events: ['runner.offline', 'runner.recovered'],
      },
    })
    expect(botRes.status).toBe(201)
    expect(botRes.json.receiver).toBeNull()

    // 纯订阅机器人点固定测试返回明确引导提示（ok=false）
    const botTestRes = await call('POST', `/api/webhooks/${botRes.json.id}/test`, { cookie: adminCookie })
    expect(botTestRes.status).toBe(200)
    expect(botTestRes.json.ok).toBe(false)
    expect(botTestRes.json.errorMessage).toContain('自助订阅')

    // 配上 managerPublicUrl
    const settingsRes = await call('PATCH', '/api/settings/alerts', {
      cookie: adminCookie,
      body: { managerPublicUrl: 'https://forge.example.internal' },
    })
    expect(settingsRes.status).toBe(200)

    const meta1 = await call('GET', '/api/public/subscriptions/meta')
    expect(meta1.status).toBe(200)
    expect(meta1.json.available).toBe(true)
    expect(meta1.json.robotName).toBe('Forge构建告警')
    expect(meta1.json.managerPublicUrlConfigured).toBe(true)

    // 非法邮箱与群 ID 拒绝
    const badEmail = await call('POST', '/api/public/subscriptions/request-link', {
      body: { email: '1234567' },
    })
    expect(badEmail.status).toBe(400)

    // 申请 Magic Link：POPO Mock 收到蓝色验证卡片（不含回传明文 token 给前端）
    const reqRes = await call('POST', '/api/public/subscriptions/request-link', {
      body: { email: 'Alice@Corp.example-org.com' },
    })
    expect(reqRes.status).toBe(200)
    expect(reqRes.json.sent).toBe(true)
    expect(reqRes.json.token).toBeUndefined()
    expect(sentMessages).toHaveLength(1)
    expect(sentMessages[0]!.receiver).toBe('alice@corp.example-org.com')
    expect(sentMessages[0]!.msgType).toBe('card')

    const pvm = sentMessages[0]!.message.publicVariableMap as Record<string, unknown>
    expect(pvm.headerType).toBe(1)
    expect(pvm.headerTitle).toBe('Forge 告警订阅验证')
    const linkUrl = String(pvm.linkUrl)
    const issuedToken = new URL(linkUrl).searchParams.get('token')!
    expect(issuedToken.startsWith('subt_')).toBe(true)

    // 审计表 webhook_deliveries.payload_json 中明文 token 已被脱敏成 token=***
    const verifyDeliveries = db.select().from(webhookDeliveries).all()
    expect(verifyDeliveries.some((d) => d.payloadJson.includes(issuedToken))).toBe(false)
    expect(verifyDeliveries.some((d) => d.payloadJson.includes('token=***'))).toBe(true)

    // 60s 内同邮箱限流 429
    const rateLimited = await call('POST', '/api/public/subscriptions/request-link', {
      body: { email: 'alice@corp.example-org.com' },
    })
    expect(rateLimited.status).toBe(429)

    // 无 token / 假 token 返回 401 BAD_TOKEN
    expect((await call('GET', '/api/public/subscriptions/me')).status).toBe(401)
    expect((await call('GET', '/api/public/subscriptions/me', { subToken: 'subt_invalid' })).status).toBe(401)

    // 凭真 token 查初始状态（subscribed: false）
    const me0 = await call('GET', '/api/public/subscriptions/me', { subToken: issuedToken })
    expect(me0.status).toBe(200)
    expect(me0.json.email).toBe('alice@corp.example-org.com')
    expect(me0.json.subscribed).toBe(false)

    // PUT /me 保存订阅
    const saved = await call('PUT', '/api/public/subscriptions/me', {
      subToken: issuedToken,
      body: {
        enabled: true,
        events: ['runner.offline', 'runner.recovered'],
        runnerTagsFilter: ['acme-app-ios'],
        cooldownSeconds: 900,
      },
    })
    expect(saved.status).toBe(200)
    expect(saved.json.subscribed).toBe(true)
    expect(saved.json.subscription.runnerTagsFilter).toEqual(['acme-app-ios'])

    // POST /me/test 发送个人测试卡片
    const testCardRes = await call('POST', '/api/public/subscriptions/me/test', { subToken: issuedToken })
    expect(testCardRes.status).toBe(200)
    expect(testCardRes.json.ok).toBe(true)
    expect(sentMessages).toHaveLength(2)
    expect(sentMessages[1]!.receiver).toBe('alice@corp.example-org.com')

    // 告警分发：仅匹配 tag=acme-app-ios 且事件=runner.offline 才会推给 alice
    const unmatched = deps.webhookDispatcher.enqueue({
      event: 'runner.offline',
      severity: 'critical',
      occurredAt: Date.now(),
      summary: 'Android runner 离线',
      runner: { id: 'run_and', name: 'and-1', hostname: 'h1', executorKind: 'docker', tags: ['acme-app-android'] },
      details: {},
      links: { runnerUrl: 'https://forge.example.internal/runners/run_and', manageUrl: 'https://forge.example.internal/subscribe' },
    })
    await deps.webhookDispatcher.flush()
    expect(unmatched).toHaveLength(0)

    const matched = deps.webhookDispatcher.enqueue({
      event: 'runner.offline',
      severity: 'critical',
      occurredAt: Date.now(),
      summary: 'iOS runner 离线',
      runner: { id: 'run_ios', name: 'ios-1', hostname: 'h2', executorKind: 'native', tags: ['acme-app-ios'] },
      details: {},
      links: { runnerUrl: 'https://forge.example.internal/runners/run_ios', manageUrl: 'https://forge.example.internal/subscribe' },
    })
    await deps.webhookDispatcher.flush()
    expect(matched).toHaveLength(1)
    expect(sentMessages).toHaveLength(3)
    expect(sentMessages[2]!.receiver).toBe('alice@corp.example-org.com')
    expect((sentMessages[2]!.message.publicVariableMap as Record<string, unknown>).manageUrl).toBe(
      'https://forge.example.internal/subscribe',
    )

    // 管理员查看个人订阅列表并停用
    const adminList = await call('GET', '/api/webhooks/subscriptions', { cookie: adminCookie })
    expect(adminList.status).toBe(200)
    expect(adminList.json.items).toHaveLength(1)
    expect(adminList.json.activeBotName).toBe('Forge构建告警')
    expect(adminList.json.subscribeUrl).toBe('https://forge.example.internal/subscribe')

    const subId = adminList.json.items[0].id as string
    const toggleOff = await call('PATCH', `/api/webhooks/subscriptions/${subId}`, {
      cookie: adminCookie,
      body: { enabled: false },
    })
    expect(toggleOff.status).toBe(200)
    expect(toggleOff.json.enabled).toBe(false)

    // 停用后不再分发
    const afterDisable = deps.webhookDispatcher.enqueue({
      event: 'runner.offline',
      severity: 'critical',
      occurredAt: Date.now(),
      summary: 'iOS runner 再次离线',
      runner: { id: 'run_ios', name: 'ios-1', hostname: 'h2', executorKind: 'native', tags: ['acme-app-ios'] },
      details: {},
      links: { runnerUrl: null },
    })
    expect(afterDisable).toHaveLength(0)

    // 退订删除
    const delRes = await call('DELETE', '/api/public/subscriptions/me', { subToken: issuedToken })
    expect(delRes.status).toBe(200)
    expect(delRes.json.deleted).toBe(true)

    const meAfterDel = await call('GET', '/api/public/subscriptions/me', { subToken: issuedToken })
    expect(meAfterDel.json.subscribed).toBe(false)
    expect(meAfterDel.json.subscription).toBeNull()

    // 过期 token 被拒绝
    db.update(subscriptionTokens)
      .set({ expiresAt: Date.now() - 1000 })
      .run()
    expect((await call('GET', '/api/public/subscriptions/me', { subToken: issuedToken })).status).toBe(401)
    expect(hashToken(issuedToken)).toBeTypeOf('string')
  })

  test('popo_app 多接收人（逗号/换行分隔）逐一派发与统一测试', async () => {
    const adminCookie = await loginBootstrap()
    const { baseUrl, sentMessages } = await startMockPopoServer()

    const botRes = await call('POST', '/api/webhooks', {
      cookie: adminCookie,
      body: {
        name: '多接收人机器人',
        format: 'popo_app',
        url: baseUrl,
        appKey: 'DEMO9MULTI',
        receiver: '1234567\nbob@corp.example-org.com, 1234567',
        secret: 'multi-secret',
        events: ['runner.offline'],
      },
    })
    expect(botRes.status).toBe(201)
    // 创建后已规范化去重拼接
    expect(botRes.json.receiver).toBe('1234567, bob@corp.example-org.com')

    const testRes = await call('POST', `/api/webhooks/${botRes.json.id}/test`, { cookie: adminCookie })
    expect(testRes.status).toBe(200)
    expect(testRes.json.ok).toBe(true)
    expect(sentMessages.map((m) => m.receiver)).toEqual(['1234567', 'bob@corp.example-org.com'])

    const ids = deps.webhookDispatcher.enqueue({
      event: 'runner.offline',
      severity: 'critical',
      occurredAt: Date.now(),
      summary: 'r1 离线',
      runner: { id: 'r1', name: 'r1', hostname: 'h1', executorKind: 'docker', tags: [] },
      details: {},
      links: { runnerUrl: null },
    })
    await deps.webhookDispatcher.flush()
    expect(ids).toHaveLength(2)
    expect(sentMessages.slice(2).map((m) => m.receiver)).toEqual(['1234567', 'bob@corp.example-org.com'])
  })
})
