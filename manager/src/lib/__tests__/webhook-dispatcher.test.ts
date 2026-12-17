// manager/src/lib/__tests__/webhook-dispatcher.test.ts
import http from 'node:http'
import type Database from 'better-sqlite3'
import { eq } from 'drizzle-orm'
import { afterEach, beforeEach, describe, expect, test } from 'vitest'
import { closeDb, openDb, type Db } from '../../db/client.ts'
import { webhookDeliveries, webhookTargets } from '../../db/schema.ts'
import { newWebhookDeliveryId, newWebhookTargetId } from '../id.ts'
import { WebhookDispatcher } from '../webhook-dispatcher.ts'

let sqlite: Database.Database
let db: Db
let server: http.Server | null = null
let baseUrl = ''

type RequestHandler = (req: http.IncomingMessage, body: string, res: http.ServerResponse) => void

async function startMockServer(handler: RequestHandler): Promise<string> {
  server = http.createServer((req, res) => {
    const chunks: Buffer[] = []
    req.on('data', (chunk) => chunks.push(chunk as Buffer))
    req.on('end', () => {
      handler(req, Buffer.concat(chunks).toString('utf8'), res)
    })
  })
  await new Promise<void>((resolve) => {
    server!.listen(0, '127.0.0.1', () => resolve())
  })
  const addr = server.address() as { port: number }
  baseUrl = `http://127.0.0.1:${addr.port}`
  return baseUrl
}

beforeEach(() => {
  const opened = openDb(':memory:')
  sqlite = opened.sqlite
  db = opened.db
})

afterEach(async () => {
  if (server) {
    server.closeAllConnections?.()
    await new Promise<void>((resolve) => server!.close(() => resolve()))
    server = null
  }
  closeDb(sqlite)
})

function insertTarget(overrides: Partial<typeof webhookTargets.$inferInsert> = {}) {
  const t = Date.now()
  const row: typeof webhookTargets.$inferInsert = {
    id: newWebhookTargetId(),
    name: 'mock-target',
    format: 'generic',
    url: `${baseUrl}/hook`,
    secret: null,
    enabled: true,
    events: ['runner.offline', 'runner.recovered', 'runner.fault'],
    runnerTagsFilter: [],
    cooldownSeconds: 300,
    createdAt: t,
    updatedAt: t,
    ...overrides,
  }
  db.insert(webhookTargets).values(row).run()
  return row
}

describe('WebhookDispatcher（A8 / A9 / A10 / A11）', () => {
  test('A8：按 enabled、订阅事件与 runnerTagsFilter 精确路由', async () => {
    const received: string[] = []
    await startMockServer((req, _body, res) => {
      received.push(req.url ?? '')
      res.writeHead(200, { 'Content-Type': 'application/json' })
      res.end('{"ok":true}')
    })

    insertTarget({ name: 'ios-only', url: `${baseUrl}/ios`, runnerTagsFilter: ['acme-app-ios'] })
    insertTarget({ name: 'all-runners', url: `${baseUrl}/all`, runnerTagsFilter: [] })
    insertTarget({ name: 'disabled-target', url: `${baseUrl}/disabled`, enabled: false })
    insertTarget({ name: 'disk-only', url: `${baseUrl}/disk`, events: ['runner.disk_critical'] })

    const dispatcher = new WebhookDispatcher(db, { retryDelaysMs: [] })
    try {
      const ids = dispatcher.enqueue({
        event: 'runner.offline',
        severity: 'critical',
        occurredAt: Date.now(),
        summary: 'android runner offline',
        runner: {
          id: 'run_1',
          name: 'runner-linux-1',
          hostname: 'gl1',
          executorKind: 'docker',
          tags: ['acme-app-android'],
        },
        details: {},
        links: { runnerUrl: null },
      })
      await dispatcher.flush()

      expect(ids).toHaveLength(1)
      expect(received).toEqual(['/all'])
    } finally {
      dispatcher.close()
    }
  })

  test('A9：慢目标超时隔离，enqueue 立即返回不阻塞调用方，且支持 5xx 重试与 4xx 不重试', async () => {
    let attempts500 = 0
    let attempts400 = 0
    await startMockServer((req, _body, res) => {
      if (req.url === '/slow') {
        // 故意挂起超过 timeoutMs
        return
      }
      if (req.url === '/flaky') {
        attempts500 += 1
        if (attempts500 < 3) {
          res.writeHead(503)
          res.end('busy')
          return
        }
        res.writeHead(200)
        res.end('ok')
        return
      }
      if (req.url === '/bad400') {
        attempts400 += 1
        res.writeHead(400)
        res.end('bad payload')
        return
      }
    })

    const slowTarget = insertTarget({ name: 'slow', url: `${baseUrl}/slow` })
    const flakyTarget = insertTarget({ name: 'flaky', url: `${baseUrl}/flaky` })
    const badTarget = insertTarget({ name: 'bad400', url: `${baseUrl}/bad400` })

    const dispatcher = new WebhookDispatcher(db, {
      timeoutMs: 80,
      retryDelaysMs: [10, 10],
    })
    try {
      const t0 = Date.now()
      dispatcher.enqueue({
        event: 'runner.offline',
        severity: 'critical',
        occurredAt: t0,
        summary: 'test isolation',
        runner: { id: 'run_1', name: 'r1', hostname: 'h1', executorKind: 'docker', tags: [] },
        details: {},
        links: { runnerUrl: null },
      })
      const elapsed = Date.now() - t0
      expect(elapsed).toBeLessThan(50)

      // 等待首次请求 + 两次 10ms 退避重试 + 80ms 超时结束
      await new Promise((r) => setTimeout(r, 400))
      await dispatcher.flush()

      const rows = db.select().from(webhookDeliveries).all()
      const slowRow = rows.find((r) => r.targetId === slowTarget.id)!
      const flakyRow = rows.find((r) => r.targetId === flakyTarget.id)!
      const badRow = rows.find((r) => r.targetId === badTarget.id)!

      expect(slowRow.status).toBe('failed')
      expect(slowRow.attemptCount).toBe(3)
      expect(slowRow.errorMessage).toContain('超时')

      expect(flakyRow.status).toBe('succeeded')
      expect(flakyRow.attemptCount).toBe(3)

      expect(badRow.status).toBe('failed')
      expect(badRow.attemptCount).toBe(1)
    } finally {
      dispatcher.close()
    }
  })

  test('A10 & A11：POPO HTTP 200 业务错标 failed，长响应截断，错误信息脱敏 URL', async () => {
    const bigPadding = 'x'.repeat(2_000)
    await startMockServer((req, _body, res) => {
      if (req.url?.startsWith('/popo')) {
        res.writeHead(200, { 'Content-Type': 'application/json' })
        res.end(JSON.stringify({ errcode: 462, errmsg: 'sign invalid', padding: bigPadding }))
        return
      }
      if (req.url?.startsWith('/huge')) {
        res.writeHead(200, { 'Content-Type': 'text/plain' })
        res.end('y'.repeat(120_000))
        return
      }
      res.writeHead(302, { Location: 'http://127.0.0.1/redirected?token=secret' })
      res.end()
    })

    const popoTarget = insertTarget({
      name: 'popo-test',
      format: 'popo',
      url: `${baseUrl}/popo/secret_hook_id?access_token=abc`,
    })
    const hugeTarget = insertTarget({
      name: 'huge-test',
      format: 'generic',
      url: `${baseUrl}/huge`,
    })
    const redirTarget = insertTarget({
      name: 'redir-test',
      format: 'generic',
      url: `${baseUrl}/redir?access_token=abc`,
    })

    const dispatcher = new WebhookDispatcher(db, { retryDelaysMs: [] })
    try {
      const popoRes = await dispatcher.sendTest(popoTarget.id)
      expect(popoRes).not.toBeNull()
      expect(popoRes!.ok).toBe(false)
      expect(popoRes!.httpStatus).toBe(200)
      expect(popoRes!.errorMessage).toContain('462')
      expect(popoRes!.responseSnippet!.length).toBeLessThanOrEqual(500)

      const hugeRes = await dispatcher.sendTest(hugeTarget.id)
      expect(hugeRes!.ok).toBe(true)
      expect(hugeRes!.responseSnippet!.length).toBe(500)

      const redirRes = await dispatcher.sendTest(redirTarget.id)
      expect(redirRes!.ok).toBe(false)
      expect(redirRes!.errorMessage).not.toContain('abc')
    } finally {
      dispatcher.close()
    }
  })

  test('sweepOldDeliveries 清理超过 30 天记录并按 5000 条截断', () => {
    const t = 1_800_000_000_000
    const oldTs = t - 31 * 24 * 3600_000
    const idOld = newWebhookDeliveryId()
    const idFresh = newWebhookDeliveryId()

    db.insert(webhookDeliveries)
      .values([
        {
          id: idOld,
          targetId: 'whk_1',
          targetNameSnapshot: 't1',
          targetFormatSnapshot: 'generic',
          eventType: 'runner.offline',
          status: 'succeeded',
          attemptCount: 1,
          payloadJson: '{}',
          createdAt: oldTs,
          completedAt: oldTs,
        },
        {
          id: idFresh,
          targetId: 'whk_1',
          targetNameSnapshot: 't1',
          targetFormatSnapshot: 'generic',
          eventType: 'runner.offline',
          status: 'succeeded',
          attemptCount: 1,
          payloadJson: '{}',
          createdAt: t - 1000,
          completedAt: t - 1000,
        },
      ])
      .run()

    const dispatcher = new WebhookDispatcher(db, { now: () => t })
    try {
      const deleted = dispatcher.sweepOldDeliveries(t)
      expect(deleted).toBe(1)
      expect(db.select().from(webhookDeliveries).where(eq(webhookDeliveries.id, idOld)).get()).toBeUndefined()
      expect(db.select().from(webhookDeliveries).where(eq(webhookDeliveries.id, idFresh)).get()).toBeDefined()
    } finally {
      dispatcher.close()
    }
  })

  test('popo_app：获取并缓存 accessToken、42001 自动刷新重发、错误不泄露 AppSecret/Token', async () => {
    let tokenCalls = 0
    let sendCalls = 0
    const receivedTokens: string[] = []
    const receivedPayloads: Array<{ receiver: string; msgType: string; message: Record<string, unknown> }> = []
    await startMockServer((req, body, res) => {
      if (req.url === '/open-apis/robots/v1/token') {
        tokenCalls += 1
        const parsed = JSON.parse(body) as { appKey: string; appSecret: string }
        expect(parsed.appKey).toBe('DEMO9_TEST_KEY')
        expect(parsed.appSecret).toBe('super-secret-value-never-leak')
        res.writeHead(200, { 'Content-Type': 'application/json' })
        res.end(
          JSON.stringify({
            errcode: 0,
            errmsg: '成功',
            data: {
              accessToken: `tok_${tokenCalls}`,
              accessExpiredAt: Date.now() + 24 * 3600_000,
            },
          }),
        )
        return
      }
      if (req.url === '/open-apis/robots/v1/im/send-msg') {
        sendCalls += 1
        const tokenHeader = String(req.headers['open-access-token'] ?? '')
        receivedTokens.push(tokenHeader)
        receivedPayloads.push(JSON.parse(body) as { receiver: string; msgType: string; message: Record<string, unknown> })
        if (sendCalls === 2) {
          // 模拟第二次发送时旧 token 失效，触发清除缓存并在本次直接刷新重发
          res.writeHead(200, { 'Content-Type': 'application/json' })
          res.end(JSON.stringify({ errcode: 42001, errmsg: 'invalid token' }))
          return
        }
        res.writeHead(200, { 'Content-Type': 'application/json' })
        res.end(JSON.stringify({ errcode: 0, errmsg: 'ok', data: { msgInfo: { '1234567': `m_${sendCalls}` } } }))
        return
      }
      if (req.url === '/fail-token/open-apis/robots/v1/token') {
        res.writeHead(200, { 'Content-Type': 'application/json' })
        res.end(JSON.stringify({ errcode: 40013, errmsg: 'invalid appSecret' }))
        return
      }
    })

    const appTarget = insertTarget({
      name: 'popo-app-test',
      format: 'popo_app',
      url: baseUrl,
      appKey: 'DEMO9_TEST_KEY',
      receiver: '1234567',
      secret: 'super-secret-value-never-leak',
      events: ['runner.offline'],
    })

    const badTokenTarget = insertTarget({
      name: 'popo-app-bad-token',
      format: 'popo_app',
      url: `${baseUrl}/fail-token`,
      appKey: 'DEMO9_TEST_KEY',
      receiver: '1234567',
      secret: 'super-secret-value-never-leak',
      events: [],
    })

    const dispatcher = new WebhookDispatcher(db, { retryDelaysMs: [] })
    try {
      // 1) 第一次发送：取 tokenCalls=1 并发送 sendCalls=1
      const first = await dispatcher.sendTest(appTarget.id)
      expect(first!.ok).toBe(true)
      expect(tokenCalls).toBe(1)
      expect(sendCalls).toBe(1)
      expect(receivedTokens).toEqual(['tok_1'])
      expect(receivedPayloads[0]!.receiver).toBe('1234567')
      expect(receivedPayloads[0]!.msgType).toBe('rich_text')

      // 审计载荷不包含 appSecret / accessToken
      const deliveryRow = db.select().from(webhookDeliveries).where(eq(webhookDeliveries.id, first!.deliveryId)).get()!
      expect(deliveryRow.payloadJson).not.toContain('super-secret-value-never-leak')
      expect(deliveryRow.payloadJson).not.toContain('tok_1')

      // 2) 第二次发送：复用缓存 tok_1 -> 服务端返回 42001 -> 当场刷新拿到 tok_2 并重发成功
      const second = await dispatcher.sendTest(appTarget.id)
      expect(second!.ok).toBe(true)
      expect(tokenCalls).toBe(2)
      expect(sendCalls).toBe(3)
      expect(receivedTokens).toEqual(['tok_1', 'tok_1', 'tok_2'])

      // 3) 获取 token 失败时错误信息不夹带 secret
      const bad = await dispatcher.sendTest(badTokenTarget.id)
      expect(bad!.ok).toBe(false)
      expect(bad!.errorMessage).toContain('40013')
      expect(bad!.errorMessage).not.toContain('super-secret-value-never-leak')
    } finally {
      dispatcher.close()
    }
  })
})
