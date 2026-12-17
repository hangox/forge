// manager/src/__tests__/api-log-view.test.ts
//
// 新 log-view manager 代理的黑盒测试：用真实 Hono app.request()、内存 SQLite 与
// TunnelRegistry 假 socket，验证鉴权/参数/隧道/原始 SSE/旧 runner 兼容都在同一条链上。

import BetterSqlite3 from 'better-sqlite3'
import type Database from 'better-sqlite3'
import type { Hono } from 'hono'
import { afterEach, beforeEach, describe, expect, test } from 'vitest'
import { eq } from 'drizzle-orm'
import { createApp } from '../app.ts'
import { closeDb, openDb, type Db } from '../db/client.ts'
import { jobs as jobsTable, projects as projectsTable, tokens as tokensTable } from '../db/schema.ts'
import type { Config } from '../lib/config.ts'
import { decodeRelayMessage, encodeRelayMessage, type RelayMessage } from '../lib/relay-protocol.ts'
import { hashToken } from '../lib/token.ts'
import { now } from '../lib/time.ts'
import type { TunnelSession, TunnelSocket } from '../lib/tunnel-registry.ts'

const BOOTSTRAP_KEY = 'test-bootstrap-key'
const SAMPLE_CONFIG = {
  mounts: [],
  dockerArgs: {},
  env: {},
  sync: { exclude: [] },
  image: { source: 'registry' as const, image: 'img:latest' },
}

let sqlite: Database.Database
let db: Db
let app: Hono
let tunnel: ReturnType<typeof createApp>['deps']['tunnelRegistry']

beforeEach(() => {
  const opened = openDb(':memory:')
  sqlite = opened.sqlite
  db = opened.db
  const config: Config = { port: 0, dbPath: ':memory:', bootstrapKey: BOOTSTRAP_KEY, protocolCompatibility: 'observe' }
  const created = createApp(db, config)
  app = created.app
  tunnel = created.deps.tunnelRegistry
})

afterEach(() => closeDb(sqlite))

async function request(method: string, path: string, options: { token?: string; cookie?: string; body?: unknown; headers?: Record<string, string> } = {}) {
  const headers: Record<string, string> = { ...options.headers }
  if (options.token) headers.Authorization = `Bearer ${options.token}`
  if (options.cookie) headers.Cookie = options.cookie
  if (options.body !== undefined) headers['Content-Type'] = 'application/json'
  const response = await app.request(path, {
    method,
    headers,
    body: options.body === undefined ? undefined : JSON.stringify(options.body),
  })
  return { response, text: await response.text() }
}

function cookieFrom(response: Response): string {
  const raw = response.headers.get('set-cookie')
  if (!raw) throw new Error('登录响应缺少 Set-Cookie')
  return raw.split(';')[0]!
}

async function registerProject(name = 'proj') {
  const projectId = `prj_${name}`
  db.insert(projectsTable).values({ id: projectId, name, state: 'active', createdAt: now() }).run()
  const token = `fgp_${name}`
  db.insert(tokensTable)
    .values({ id: `tok_${name}`, kind: 'project', role: 'admin', hash: hashToken(token), projectId, createdAt: now() })
    .run()
  return { projectId, token }
}

async function registerRunner(name = 'runner-a') {
  const { text } = await request('POST', '/v1/runners/register', {
    token: BOOTSTRAP_KEY,
    body: { name, hostname: 'h', httpUrl: 'http://127.0.0.1:7979', labels: [], maxConcurrent: 1, workspaceRoot: '/srv/forge', tags: [] },
  })
  return JSON.parse(text) as { runnerId: string; runnerToken: string }
}

async function submitBuild(projectToken: string, project = 'proj') {
  const { text } = await request('POST', '/v1/builds', {
    token: projectToken,
    body: { project, command: ['gradle', 'build'], artifacts: [], imageTag: 'img:tag', config: SAMPLE_CONFIG },
  })
  return JSON.parse(text) as { jobId: string; jobSecret: string; runner: { id: string } | null }
}

async function runningJob() {
  const project = await registerProject()
  const runner = await registerRunner()
  const build = await submitBuild(project.token)
  db.update(jobsTable).set({ status: 'running', startedAt: now() }).where(eq(jobsTable.id, build.jobId)).run()
  const login = await request('POST', '/api/session', { body: { token: BOOTSTRAP_KEY } })
  return { jobId: build.jobId, jobSecret: build.jobSecret, runnerId: runner.runnerId, cookie: cookieFrom(login.response) }
}

class FakeLogViewSocket implements TunnelSocket {
  sent: RelayMessage[] = []
  closed = false
  session: TunnelSession | undefined
  requestText: string | undefined
  constructor(private readonly responseBody: Buffer, private readonly status = 200, private readonly contentType = 'text/event-stream') {}

  send(bytes: Uint8Array): void {
    const message = decodeRelayMessage(bytes)
    this.sent.push(message)
    if (!this.session) return
    if (message.type === 'open') {
      this.session.handleInbound(encodeRelayMessage({ type: 'openOk', streamId: message.streamId }))
      return
    }
    if (message.type === 'data') {
      this.requestText = Buffer.from(message.bytes).toString('utf8')
      const reason = this.status === 200 ? 'OK' : this.status === 404 ? 'Not Found' : this.status === 405 ? 'Method Not Allowed' : 'Not Implemented'
      const contentTypeHeader = this.contentType === '' ? '' : `Content-Type: ${this.contentType}\r\n`
      const allowHeader = this.status === 405 ? 'Allow: GET,HEAD\r\n' : ''
      const head = Buffer.from(
        `HTTP/1.1 ${this.status} ${reason}\r\n${contentTypeHeader}${allowHeader}Content-Length: ${this.responseBody.length}\r\n\r\n`,
        'latin1',
      )
      this.session.handleInbound(encodeRelayMessage({ type: 'data', streamId: message.streamId, bytes: Buffer.concat([head, this.responseBody]) }))
      this.session.handleInbound(encodeRelayMessage({ type: 'close', streamId: message.streamId }))
    }
  }

  close(): void {
    this.closed = true
  }
}

function eventBody(event: string, data: unknown, id?: string): Buffer {
  return Buffer.from(`${id === undefined ? '' : `id: ${id}\n`}event: ${event}\ndata: ${JSON.stringify(data)}\n\n`)
}

describe('GET /api/jobs/:id/log-view', () => {
  test('固定预算、Last-Event-ID 与 jobSecret 透传，成功 SSE 原样返回且不走直连', async () => {
    const job = await runningJob()
    const body = Buffer.concat([
      eventBody('meta', {
        jobId: job.jobId,
        protocolVersion: 1,
        generation: 'gen-1',
        history: { beforeCursor: null, hasMore: false },
        live: { lastSeq: 1, cursor: 'cursor-gen-1-1' },
        retention: { available: true, truncated: false },
      }),
      eventBody(
        'snapshot',
        { jobId: job.jobId, generation: 'gen-1', lines: [{ key: 'line-1', text: 'ok', omitted: false }], beforeCursor: null, hasMoreBefore: false, lastSeq: 1, liveCursor: 'cursor-gen-1-1' },
        'cursor-gen-1-1',
      ),
      eventBody('done', { jobId: job.jobId, generation: 'gen-1', reason: 'eof', liveCursor: 'cursor-gen-1-1' }),
    ])
    const socket = new FakeLogViewSocket(body)
    const session = tunnel.register(job.runnerId, socket)
    socket.session = session

    const result = await request('GET', `/api/jobs/${job.jobId}/log-view?follow=1&before=older-cursor`, {
      cookie: job.cookie,
      headers: { 'Last-Event-ID': 'cursor-gen-0-8', 'X-Forge-Request-Id': 'req_testRequest1' },
    })

    expect(result.response.status).toBe(200)
    expect(result.response.headers.get('x-forge-request-id')).toBe('req_testRequest1')
    expect(result.response.headers.get('content-type')).toContain('text/event-stream')
    expect(result.text).toBe(body.toString('utf8'))
    expect(socket.requestText).toContain(`GET /v1/jobs/${job.jobId}/log-view?follow=1&limitLines=1000&maxBytes=524288&before=older-cursor HTTP/1.1`)
    expect(socket.requestText).toContain(`X-Forge-Job-Secret: ${job.jobSecret}`)
    expect(socket.requestText).toContain('X-Forge-Request-Id: req_testRequest1')
    expect(socket.requestText).toContain('Last-Event-ID: cursor-gen-0-8')
  })

  test('未知 query 明确 400，不静默忽略也不创建隧道请求', async () => {
    const job = await runningJob()
    const result = await request('GET', `/api/jobs/${job.jobId}/log-view?limitLines=999999`, { cookie: job.cookie })
    expect(result.response.status).toBe(400)
    expect(JSON.parse(result.text)).toMatchObject({ code: 'INVALID_BODY' })
  })

  test('follow=0 携带 Last-Event-ID 明确 400，避免静默忽略 resume 输入', async () => {
    const job = await runningJob()
    const result = await request('GET', `/api/jobs/${job.jobId}/log-view?follow=0`, {
      cookie: job.cookie,
      headers: { 'Last-Event-ID': 'cursor-gen-1-1' },
    })
    expect(result.response.status).toBe(400)
    expect(JSON.parse(result.text)).toMatchObject({ code: 'INVALID_BODY' })
  })

  test('Last-Event-ID 超过 4096 UTF-8 bytes 明确 400', async () => {
    const job = await runningJob()
    const result = await request('GET', `/api/jobs/${job.jobId}/log-view?follow=1`, {
      cookie: job.cookie,
      // Fetch/Headers 的 ByteString 约束本身拒绝非-Latin-1 header；runner 接收的实际 header
      // 仍以字节为单位，所以 ASCII 4097 已足以验证 manager 的 4096 bytes 闸。
      headers: { 'Last-Event-ID': 'x'.repeat(4097) },
    })
    expect(result.response.status).toBe(400)
    expect(JSON.parse(result.text)).toMatchObject({ code: 'INVALID_BODY' })
  })

  test('没有隧道时明确 runner_unreachable，绝不 fallback 旧全量 SSE', async () => {
    const job = await runningJob()
    const result = await request('GET', `/api/jobs/${job.jobId}/log-view?follow=1`, { cookie: job.cookie })
    expect(result.response.status).toBe(200)
    expect(result.response.headers.get('x-forge-request-id')).toMatch(/^req_[A-Za-z0-9_-]{12}$/)
    expect(result.text).toContain('event: unavailable')
    expect(result.text).toContain('"reason":"runner_unreachable"')
    expect(result.text).not.toContain('event: log')
  })

  test.each([404, 405])('旧 runner 未知路由 %s 且匹配 axum 默认空响应指纹时给 upgrade_required', async (status) => {
    const job = await runningJob()
    const socket = new FakeLogViewSocket(Buffer.alloc(0), status, '')
    const session = tunnel.register(job.runnerId, socket)
    socket.session = session

    const result = await request('GET', `/api/jobs/${job.jobId}/log-view`, { cookie: job.cookie })
    expect(result.text).toContain('"reason":"upgrade_required"')
    expect(result.text).toContain('不支持 log-view')
  })

  test('404 HTML 代理错误不误判成旧 runner，报告 request_failed', async () => {
    const job = await runningJob()
    const socket = new FakeLogViewSocket(Buffer.from('<html>gateway error</html>'), 404, 'text/html')
    const session = tunnel.register(job.runnerId, socket)
    socket.session = session

    const result = await request('GET', `/api/jobs/${job.jobId}/log-view`, { cookie: job.cookie })
    expect(result.text).toContain('"reason":"request_failed"')
    expect(result.text).not.toContain('upgrade_required')
  })

  test('runner 以 LOGS_GONE machine code 回报 404 时保留 gone 语义，不误报升级', async () => {
    const job = await runningJob()
    const socket = new FakeLogViewSocket(Buffer.from(JSON.stringify({ code: 'LOGS_GONE', message: 'gone' })), 404, 'application/json')
    const session = tunnel.register(job.runnerId, socket)
    socket.session = session

    const result = await request('GET', `/api/jobs/${job.jobId}/log-view`, { cookie: job.cookie })
    expect(result.text).toContain('"reason":"gone"')
    expect(result.text).not.toContain('upgrade_required')
  })
})
