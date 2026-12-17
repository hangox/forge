// manager/src/__tests__/debug-sessions-route.test.ts
//
// 远程求助会话的 manager 侧端到端测试（docs/design/36 §7.1）——**不是**分别测
// `routes/debug-sessions.ts` 和 `lib/debug-session-registry.ts` 再假装拼起来能工作：
// 这里真起 `@hono/node-server`、用真 `ws` 客户端扮演"求助方的常驻连接"和"协助方的
// 逐命令连接"，走真实 HTTP Upgrade 握手（`app.request()` 喂不动 WS 这条路径）。
// 手法与 `tunnel-route.test.ts` 一致（那是本仓库第三次落地的同一个测试哲学）。
//
// 【为什么两段校验必须分开测：升级前的 HTTP 错误 vs 升级后的关闭】
// §7.1 明写 join "升级前完成校验，失败直接回 HTTP 错误"。这不是风格问题——
// 协助方那边**只有 HTTP 状态码**能告诉它"码错了(401)"还是"被别人先用了(409)"还是
// "被锁了(423)"；如果这些都变成"连接被关掉"，它对用户说的话就只剩一句"连不上"。
// 所以下面每一条拒绝路径都断言的是 `status` + `body.code`，不是"WS 被关了"。

import { serve } from '@hono/node-server'
import type { AddressInfo } from 'node:net'
import { afterEach, beforeEach, describe, expect, test } from 'vitest'
import { WebSocket, WebSocketServer } from 'ws'
import { createApp } from '../app.ts'
import { closeDb, openDb, type Db } from '../db/client.ts'
import { debugSessions, projects, tokens } from '../db/schema.ts'
import type { Config } from '../lib/config.ts'
import { hashToken } from '../lib/token.ts'
import { now } from '../lib/time.ts'

const BOOTSTRAP_KEY = 'test-bootstrap-key'
const VERIFIER = 'A'.repeat(43)
const WRONG_VERIFIER = 'B'.repeat(43)
/** 协作方自己造的连接 id（16 字节 hex，§7.3），每条命令一个。 */
const CONN_ID = 'ab'.repeat(16)

let sqlite: ReturnType<typeof openDb>['sqlite']
let db: Db
let deps: ReturnType<typeof createApp>['deps']
let server: ReturnType<typeof serve>
let httpBase: string
let wsBase: string
const opened: WebSocket[] = []

beforeEach(async () => {
  const openedDb = openDb(':memory:')
  sqlite = openedDb.sqlite
  db = openedDb.db
  const config: Config = { port: 0, dbPath: ':memory:', bootstrapKey: BOOTSTRAP_KEY, protocolCompatibility: 'observe' }
  const created = createApp(db, config)
  const app = created.app
  deps = created.deps
  const wss = new WebSocketServer({ noServer: true })
  server = serve({ fetch: app.fetch, port: 0, websocket: { server: wss } })
  await new Promise<void>((resolve) => server.once('listening', resolve))
  const addr = server.address() as AddressInfo
  httpBase = `http://127.0.0.1:${addr.port}`
  wsBase = `ws://127.0.0.1:${addr.port}`
  registerProject('proj')
})

afterEach(async () => {
  // 🔴 **顺序不能换，而且"关掉 ws"必须等到真的关上**：manager 侧的 `onClose` 里还有落库
  // （`detachJoiner` 记计数、`detachHost` 结束会话）。先 `closeDb` 再让那些回调跑，
  // 每条连接都会往 stderr 打一行 "The database connection is not open"——那是测试自己的
  // 时序问题，不是产品缺陷，但它会淹没真正的失败信息。
  //
  // 为什么等**客户端**的 `close` 就够：`ws.close()` 是握手，客户端的 `close` 事件在收到
  // 服务端的确认之后才触发 ⇒ 它发生时，服务端的 `onClose` 一定已经跑完了。
  // （不写成 `sleep(30)` 之类的等待——那是"CI 上偶发"的标准配方。）
  await Promise.all(
    opened.map(
      (ws) =>
        new Promise<void>((resolve) => {
          if (ws.readyState === WebSocket.CLOSED) return resolve()
          ws.once('close', () => resolve())
          ws.close()
        }),
    ),
  )
  opened.length = 0
  await new Promise<void>((resolve) => server.close(() => resolve()))
  closeDb(sqlite)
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

async function postSession(body: Record<string, unknown>, token = 'fgp_proj') {
  const res = await fetch(`${httpBase}/v1/debug/sessions`, {
    method: 'POST',
    headers: { Authorization: `Bearer ${token}`, 'Content-Type': 'application/json' },
    body: JSON.stringify(body),
  })
  return { status: res.status, json: (await res.json()) as Record<string, unknown> }
}

/**
 * 一个**本次测试内唯一**的 sid。
 *
 * §5.1 订正之后 sid 由求助方生成，而 `create()` 会拒掉**用过的** sid（活跃的、或已结束
 * 但行还在库里的）。所以这里不能写死一个常量：本文件里有好几处连续建 3 个会话，
 * 用同一个 sid 时第二条起就会拿到 `DEBUG_SESSION_ID_TAKEN`——那是**另一条**被测行为，
 * 会让"并发上限"那几条用例红在一个跟它无关的原因上。
 */
let sidCounter = 0
function nextSid(): string {
  const ALPHABET = '0123456789ABCDEFGHJKMNPQRSTVWXYZ'
  let n = (sidCounter += 1)
  let out = ''
  for (let i = 0; i < 6; i += 1) {
    out = ALPHABET[n % 32]! + out
    n = Math.floor(n / 32)
  }
  return out
}

/** 一份合法请求体（**每次都换一个新 sid**）。要改哪一格就传 `over`，不要自己拼整份。 */
function validBody(over: Record<string, unknown> = {}): Record<string, unknown> {
  return { sid: nextSid(), ttlSeconds: 3600, joinVerifier: VERIFIER, hostLabel: 'macbook', clientVersion: '0.15.0', ...over }
}

async function newSession(body: Record<string, unknown> = validBody()) {
  const { status, json } = await postSession(body)
  expect(status).toBe(201)
  return json as { sessionId: string; codeExpiresAt: number; ttlSeconds: number }
}

type ConnectResult =
  | { kind: 'open'; ws: WebSocket; texts: Record<string, unknown>[]; frames: Buffer[] }
  | { kind: 'rejected'; status: number }

/**
 * 连一条 WS。**两种结局都要能拿到**：升级成功（open），或升级被 HTTP 拒绝
 * （`unexpected-response`）。
 *
 * 🔴 **拒绝对只断言 `status`，不断言 `code`——因为响应体在这条路径上根本不存在。**
 * `@hono/node-server` 把被拒的升级交给 `rejectUpgradeRequest(socket, status, headers)`
 * （`dist/index.mjs:1188`），它只写状态行与响应头，**丢弃 body**。所以 `code` 字段拿不到，
 * 这不是本测试的写法问题，是框架行为。
 * ⇒ 想验"错误码映射对不对"时，用下面 `probeJoin` / `probeHost`（普通 HTTP GET，
 * 走**同一个中间件**，只是不带 `Upgrade` 头 ⇒ 正常 Hono 响应，body 在）。
 * 两者是同一个判定的两个观测点，缺一不可：WS 那条证明"协助方看到的状态码是对的"，
 * 普通 GET 那条证明"manager 判定的错误码是对的"。
 */
function connectWs(path: string, headers: Record<string, string> = {}): Promise<ConnectResult> {
  return new Promise((resolve) => {
    const ws = new WebSocket(`${wsBase}${path}`, { headers })
    const texts: Record<string, unknown>[] = []
    const frames: Buffer[] = []
    let settled = false
    ws.on('unexpected-response', (_req, res) => {
      res.resume()
      res.on('end', () => {
        if (settled) return
        settled = true
        resolve({ kind: 'rejected', status: res.statusCode ?? 0 })
      })
    })
    ws.on('error', () => {
      /* unexpected-response 之后 ws 还会补发一个 error，忽略 */
    })
    ws.on('open', () => {
      if (settled) return
      settled = true
      opened.push(ws)
      ws.on('message', (data: Buffer, isBinary: boolean) => {
        if (isBinary) frames.push(Buffer.from(data))
        else texts.push(JSON.parse(data.toString()) as Record<string, unknown>)
      })
      resolve({ kind: 'open', ws, texts, frames })
    })
  })
}

/**
 * 不带 `Upgrade` 头的普通 GET——走**同一个中间件**，但 `upgradeWebSocket` 那一步直接返回，
 * 于是响应是正常的 Hono 错误响应，**body 里的 `code` 可读**。
 *
 * ⚠️ 只在**中间件会拒绝**的路径上用它：中间件通过的话，`join` 会把会话真的绑定
 * （`joinSession` 的副作用）而连接并不存在——那正是 registry 的 `boundSent` 注释描述的
 * 那个窗口，别用它来制造那个窗口。
 */
async function probeGet(path: string, headers: Record<string, string> = {}) {
  const res = await fetch(`${httpBase}${path}`, { headers })
  const raw = await res.text()
  let code: string | undefined
  try {
    code = (JSON.parse(raw) as { code?: string }).code
  } catch {
    /* 非 JSON：留着 status 就够 */
  }
  return { status: res.status, code }
}

function joinHeaders(extra: Record<string, string> = {}) {
  return { 'X-Forge-Debug-Verifier': VERIFIER, 'X-Forge-Debug-Conn': CONN_ID, ...extra }
}

function hostHeaders(token = 'fgp_proj') {
  return { Authorization: `Bearer ${token}` }
}

/** 等一个条件成立（WS 帧是异步到达的）。超时就抛，**不静默返回 false**——"等不到"
 * 必须表现成一次失败，而不是"这个断言没跑"。 */
async function waitFor(label: string, cond: () => boolean, timeoutMs = 2000) {
  const deadline = Date.now() + timeoutMs
  while (Date.now() < deadline) {
    if (cond()) return
    await new Promise((r) => setTimeout(r, 5))
  }
  throw new Error(`等不到：${label}`)
}

function openOrFail(r: ConnectResult) {
  // 错误信息只带状态码：升级被拒时响应体拿不到（见 connectWs 的注释），
  // 而一个"期望 200 实际 500"的报错在这里已经足够定位。
  if (r.kind !== 'open') throw new Error(`期望升级成功，实际被拒：HTTP ${r.status}`)
  return r
}

// ─────────────────────────────────────────────
// POST /v1/debug/sessions
// ─────────────────────────────────────────────

describe('POST /v1/debug/sessions', () => {
  test('创建成功 → 201，返回 sid / 配对码过期时刻 / 时长', async () => {
    const before = Date.now()
    const json = await newSession()
    expect(json.sessionId).toMatch(/^[0-9A-HJKMNP-TV-Z]{6}$/) // Crockford Base32，不含 I L O U
    expect(json.ttlSeconds).toBe(3600)
    expect(json.codeExpiresAt).toBeGreaterThanOrEqual(before + 10 * 60 * 1000)

    const row = db.select().from(debugSessions).all()[0]
    expect(row?.id).toBe(json.sessionId)
    // 🔴 verifier 与其哈希都不入库（§5.2 / §7.6）
    expect(JSON.stringify(db.select().from(debugSessions).all())).not.toContain(VERIFIER)
  })

  test('时长越界 → 400 DEBUG_TTL_OUT_OF_RANGE（两个方向各一次）', async () => {
    for (const ttlSeconds of [299, 24 * 60 * 60 + 1]) {
      const { status, json } = await postSession(validBody({ ttlSeconds }))
      expect(status).toBe(400)
      expect(json.code).toBe('DEBUG_TTL_OUT_OF_RANGE')
    }
    // 边界值本身是合法的（下界 5 分钟、上界 24 小时）
    for (const ttlSeconds of [300, 24 * 60 * 60]) {
      expect((await postSession(validBody({ ttlSeconds }))).status).toBe(201)
    }
  })

  test('没有 project token → 401；请求体形态不对 → 400 INVALID_BODY', async () => {
    const noAuth = await fetch(`${httpBase}/v1/debug/sessions`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(validBody()),
    })
    expect(noAuth.status).toBe(401)

    const badBody = await postSession(validBody({ joinVerifier: 'too-short' }))
    expect(badBody.status).toBe(400)
    expect(badBody.json.code).toBe('INVALID_BODY')
  })

  test('同一 project 并发 3 个之后第 4 个 → 429 DEBUG_RATE_LIMITED', async () => {
    await newSession()
    await newSession()
    await newSession()
    const { status, json } = await postSession(validBody())
    expect(status).toBe(429)
    expect(json.code).toBe('DEBUG_RATE_LIMITED')
    // 文案要说清"去结束一个"（并发满）而不是"等一下"（频率满）
    expect(String(json.error)).toContain('结束一个')
  })

  test('另一个 project 的 token 不受这个 project 的并发上限影响', async () => {
    registerProject('other')
    await newSession()
    await newSession()
    await newSession()
    expect((await postSession(validBody(), 'fgp_other')).status).toBe(201)
  })

  test('🔴 用过的 sid 不能复用 → 409 DEBUG_SESSION_ID_TAKEN（**不是** DEBUG_SESSION_TAKEN）', async () => {
    // ① 活跃会话的 sid 撞车
    const first = await newSession()
    const taken = await postSession(validBody({ sid: first.sessionId }))
    expect(taken.status).toBe(409)
    expect(taken.json.code).toBe('DEBUG_SESSION_ID_TAKEN')
    // 🔴 判据是"**不是**另一个 409"：DEBUG_SESSION_TAKEN 说的是"这次求助被别人接手了"，
    // 用户动作是"去问一句"；而这里是"换一个 sid 重发"（本地动作）。两个码混用在界面/CLI
    // 上会给出完全错误的一步（§㉞：说了但说错了，比不说更贵）。
    expect(taken.json.code).not.toBe('DEBUG_SESSION_TAKEN')
    expect(String(taken.json.error)).toContain('换一个')

    // ② **已结束、但行还在库里**的会话同样不能复用 —— 这一档最容易被漏掉：
    // 只查活跃会话时它会走完创建、insert 撞主键被那条刻意宽的 catch 吞掉，调用方拿到
    // 一个"成功"，而库里那一行属于**另一条**会话（`endSession` 的 UPDATE 按 id 命中老行）。
    const sid = first.sessionId
    deps.debugSessionRegistry.endSession(sid, 'host_ended')
    const afterEnd = await postSession(validBody({ sid }))
    expect(afterEnd.status).toBe(409)
    expect(afterEnd.json.code).toBe('DEBUG_SESSION_ID_TAKEN')
    // 正对照：库里那一行**确实还在**（否则上面那条"拒绝了"可能只是因为会话没了、
    // 而实现改成"查历史行"这件事根本没被验到）
    expect(db.select().from(debugSessions).all().map((r) => r.id)).toContain(sid)
    // 正对照：换一个新的 sid 立刻就能建（证明上面那两条不是因为"这个 project 建不了了"）
    expect((await postSession(validBody())).status).toBe(201)
  })

  test('🔴 撞车不扣创建配额（`sidAvailable` 必须在 `tryConsume` 之前）', async () => {
    // 【这条护的是一个**顺序**，而顺序错了不会有任何东西报错】
    // `create()` 里 `tryConsume` 是**扣配额**的动作（同一 token 每小时 20 次），
    // 而撞车是"求助方换一个 sid 重发就能成功"的事。把唯一性检查放在它之后 ⇒
    // 每撞一次车就烧掉一个名额 ⇒ 用户的体感是"重试几次之后忽然要我等一小时"
    // （拿到的是 `DEBUG_RATE_LIMITED`，下一步是"等"），而他真正该做的是"换一个 sid"
    // （§㉞：下一步动作给错了比不给更贵）。第一版的注释就写着"不该先扣配额"，
    // 而代码把它放在了后面 —— 注释与代码相反，是靠人读出来的，测试拦不住。
    const first = await newSession() // 消耗 1 次配额
    for (let i = 0; i < 12; i += 1) {
      const r = await postSession(validBody({ sid: first.sessionId }))
      expect(r.status).toBe(409)
      expect(r.json.code).toBe('DEBUG_SESSION_ID_TAKEN')
    }

    // 把剩下的配额用满（建一个立刻结束，绕开并发上限），数一共还能建几个。
    // 判据是"**还剩 19 个**"，不是"还能建几个算几个"——前者才证明那 12 次撞车
    // 一次都没扣（扣了的话这里最多 7 个）。
    let built = 0
    for (let i = 0; i < 25; i += 1) {
      const r = await postSession(validBody())
      if (r.status !== 201) {
        expect(r.json.code, '把配额打满之后应当拿到"等一下"那个码').toBe('DEBUG_RATE_LIMITED')
        break
      }
      built += 1
      deps.debugSessionRegistry.endSession((r.json as { sessionId: string }).sessionId, 'host_ended')
    }
    expect(
      built,
      '撞车重试扣掉了创建配额 —— 那会把"换一个 sid 重发"变成"等一小时"（12 次撞车之后应当还能建 19 个）',
    ).toBe(19)
  })

  /**
   * 🔴 **能读到响应体的每一档错误，`error` 都必须给人话，不能退化成码本身。**
   *
   * `manager/src/lib/errors.ts:29` 是 `{ error: message ?? code, code }`——**调用方忘记传
   * message 时，界面上给用户看的就是一串 `DEBUG_SESSION_ID_TAKEN`**（2026-09-16 qa 复核时提的）。
   * 它还会让"文案要能看出下一步"那类验收规则**假通过**：码里恰好含某个词，正则就对上了。
   *
   * 判据写成 **`error !== code`**，而不是"文案里包含某几个词"——后者钉的是这一句话的措辞，
   * 前者钉的是**那件事本身**：这个码到底有没有给人话。
   *
   * ⚠️ **只覆盖 POST 路径**：`GET …/join` 那条 WS 升级被拒时**读不到响应体**
   *（`@hono/node-server` 的结构性行为，见 `routes/debug-sessions.ts` 文件头那次实测），
   * 那里根本没有 `error` 字段可断言——与 `DEBUG_SESSION_ID_TAKEN` 那条注释写的前提是同一件事。
   */
  test('🔴 能读到响应体的三档错误都要给人话（不是把码当文案）', async () => {
    const cases: Array<[string, number, () => Promise<{ status: number; json: Record<string, unknown> }>]> = [
      ['DEBUG_TTL_OUT_OF_RANGE', 400, () => postSession(validBody({ ttlSeconds: 1 }))],
      [
        'DEBUG_SESSION_ID_TAKEN',
        409,
        async () => {
          // ⚠️ **同一个 body 用两次**才是撞车：`validBody()` 每次都换新 sid。
          const body = validBody()
          expect((await postSession(body)).status, '第一次应当建成功').toBe(201)
          return postSession(body)
        },
      ],
      [
        'DEBUG_RATE_LIMITED',
        429,
        async () => {
          // 把这一小时的配额打满（每建一个立刻结束，绕开并发上限）——**建到被拒为止**。
          // ⚠️ **不要写死次数**：上面那一档（ID_TAKEN）自己成功建过一个，也占一个名额，
          // 而"几档共用同一个配额窗口"不是这条用例要表达的东西——写死次数等于把两条无关
          // 的事实绑在一起（第一版写的就是 20，红在"第 20 个不该被限流"上）。
          // `throw` 那一句是反证：限流被摘掉时，它不会静默地"没触发"。
          for (let i = 0; i < 30; i += 1) {
            const r = await postSession(validBody())
            if (r.status !== 201) {
              return r
            }
            deps.debugSessionRegistry.endSession((r.json as { sessionId: string }).sessionId, 'host_ended')
          }
          throw new Error('连建 30 个都没被限流 —— 创建配额没生效？（那这条用例什么都没验到）')
        },
      ],
    ]

    for (const [code, status, run] of cases) {
      const r = await run()
      expect(r.status, `${code} 的 HTTP 状态`).toBe(status)
      expect(r.json.code, `${code} 的 code 字段`).toBe(code)
      // 🔴 核心断言：它必须是一句话，不是码本身
      expect(r.json.error, `${code} 把码当成了文案 —— 用户界面上会看到一串大写 code`).not.toBe(code)
      expect(
        String(r.json.error).length,
        `${code} 的文案太短，像占位符：${String(r.json.error)}`,
      ).toBeGreaterThan(8)
    }
  })
})

// ─────────────────────────────────────────────
// GET /:sid/join
// ─────────────────────────────────────────────

describe('GET /:sid/join（协助方）', () => {
  test('缺请求头 / verifier 形态不对 → 401 DEBUG_CODE_INVALID（不是"连接被关掉"）', async () => {
    const { sessionId } = await newSession()
    const noHeaders = await connectWs(`/v1/debug/sessions/${sessionId}/join`)
    expect(noHeaders).toMatchObject({ kind: 'rejected', status: 401 })
    expect(await probeGet(`/v1/debug/sessions/${sessionId}/join`)).toEqual({
      status: 401,
      code: 'DEBUG_CODE_INVALID',
    })

    const badConn = await connectWs(`/v1/debug/sessions/${sessionId}/join`, {
      'X-Forge-Debug-Verifier': VERIFIER,
      'X-Forge-Debug-Conn': 'NOT-HEX',
    })
    expect(badConn).toMatchObject({ kind: 'rejected', status: 401 })
    const probed = await probeGet(`/v1/debug/sessions/${sessionId}/join`, {
      'X-Forge-Debug-Verifier': VERIFIER,
      'X-Forge-Debug-Conn': 'NOT-HEX',
    })
    expect(probed).toEqual({ status: 401, code: 'DEBUG_CODE_INVALID' })
  })

  test('升级被拒时读不到响应体（框架行为，钉住它：哪天它变了，client 就能用上 code）', async () => {
    const { sessionId } = await newSession()
    const rejected = await new Promise<{ status: number; body: string; contentLength: string | undefined }>(
      (resolve) => {
        const ws = new WebSocket(`${wsBase}/v1/debug/sessions/${sessionId}/join`, {
          headers: { 'X-Forge-Debug-Verifier': WRONG_VERIFIER, 'X-Forge-Debug-Conn': CONN_ID },
        })
        ws.on('error', () => {})
        ws.on('unexpected-response', (_req, res) => {
          let body = ''
          res.setEncoding('utf8')
          res.on('data', (c: string) => {
            body += c
          })
          res.on('end', () =>
            resolve({
              status: res.statusCode ?? 0,
              body,
              contentLength: res.headers['content-length'] as string | undefined,
            }),
          )
        })
      },
    )
    expect(rejected.status).toBe(401)
    // ⚠️ **这条红了是好消息**（按 reviewer 阶段 2 的 m3 把这句话从测试名挪进断言消息）：
    // 它失败只有一种原因——框架开始在拒绝升级时回响应体了。那时 `joiner` 就不必再靠
    // 状态码猜错误码（`join_failure_message` 那张表可以退化成读 `code`），
    // **这是要去做的一件事，不是要修的一个缺陷**。
    expect(rejected.body, '框架开始回 body 了 ⇒ 去读 client 侧 join_failure_message 那张表').toBe('')
    expect(
      rejected.contentLength,
      'content-length 不再是 0 ⇒ 同上，框架行为变了',
    ).toBe('0')
  })

  test('码不对 → 401；连错 5 次 → 423 锁定，随后正确的码也进不来', async () => {
    const { sessionId } = await newSession()
    const path = `/v1/debug/sessions/${sessionId}/join`
    const wrongHeaders = { 'X-Forge-Debug-Verifier': WRONG_VERIFIER, 'X-Forge-Debug-Conn': CONN_ID }

    // 第一次用真 WS 走：证明**升级被拒的状态码**是对的（协助方实际看到的就是这个）
    expect(await connectWs(path, wrongHeaders)).toMatchObject({ kind: 'rejected', status: 401 })
    // 第 2~4 次用普通 GET：同一个中间件，能读到 code
    for (let i = 0; i < 3; i += 1) {
      expect(await probeGet(path, wrongHeaders)).toEqual({ status: 401, code: 'DEBUG_CODE_INVALID' })
    }
    // 第 5 次：越过上限 ⇒ 锁定并结束会话
    expect(await probeGet(path, wrongHeaders)).toEqual({ status: 423, code: 'DEBUG_SESSION_LOCKED' })

    // 验收用例「锁定」的判据：锁定之后用【正确的码】也被拒
    expect(await connectWs(path, joinHeaders())).toMatchObject({ kind: 'rejected', status: 410 })
    expect(db.select().from(debugSessions).all()[0]?.endReason).toBe('code_locked')
  })

  test('未知 sid → 410 DEBUG_CODE_EXPIRED', async () => {
    const r = await connectWs('/v1/debug/sessions/ZZZZZZ/join', joinHeaders())
    expect(r).toMatchObject({ kind: 'rejected', status: 410 })
    expect(await probeGet('/v1/debug/sessions/ZZZZZZ/join', joinHeaders())).toEqual({
      status: 410,
      code: 'DEBUG_CODE_EXPIRED',
    })
  })

  test('首次成功绑定 → 先收 bound（带令牌）再收 ready', async () => {
    const { sessionId } = await newSession()
    const r = openOrFail(await connectWs(`/v1/debug/sessions/${sessionId}/join`, joinHeaders()))
    await waitFor('bound + ready', () => r.texts.length >= 2)
    expect(r.texts[0]).toMatchObject({ type: 'bound' })
    expect(r.texts[0]!.joinerToken).toMatch(/^[A-Za-z0-9_-]{43}$/)
    expect(r.texts[1]).toEqual({ type: 'ready' })
  })

  test('第二个用正确码但没带令牌的连接 → 409 DEBUG_SESSION_TAKEN，且求助方看到 foreign_join_attempt', async () => {
    const { sessionId } = await newSession()
    const host = openOrFail(await connectWs(`/v1/debug/sessions/${sessionId}/host`, hostHeaders()))
    const joiner = openOrFail(await connectWs(`/v1/debug/sessions/${sessionId}/join`, joinHeaders()))
    await waitFor('首次绑定完成', () => joiner.texts.length >= 2)

    // 换一条连接（新 connId）但仍是正确的码、且不带令牌
    const intruder = await connectWs(`/v1/debug/sessions/${sessionId}/join`, {
      'X-Forge-Debug-Verifier': VERIFIER,
      'X-Forge-Debug-Conn': 'cd'.repeat(16),
    })
    expect(intruder).toMatchObject({ kind: 'rejected', status: 409 })
    await waitFor('foreign_join_attempt', () => host.texts.some((t) => t.type === 'foreign_join_attempt'))
    // 409 只能由 `taken` 产生（§7.4），所以这一格的状态码已经等于错误码
    expect(db.select().from(debugSessions).all()[0]?.foreignJoinAttempts).toBe(1)
  })

  test('带着正确令牌的重连成功，不再发 bound', async () => {
    const { sessionId } = await newSession()
    const first = openOrFail(await connectWs(`/v1/debug/sessions/${sessionId}/join`, joinHeaders()))
    await waitFor('bound', () => first.texts.length >= 2)
    const token = first.texts[0]!.joinerToken as string

    const again = openOrFail(
      await connectWs(`/v1/debug/sessions/${sessionId}/join`, {
        'X-Forge-Debug-Verifier': VERIFIER,
        'X-Forge-Debug-Conn': 'ef'.repeat(16),
        'X-Forge-Debug-Joiner': token,
      }),
    )
    await waitFor('ready', () => again.texts.length >= 1)
    expect(again.texts).toEqual([{ type: 'ready' }])
  })
})

// ─────────────────────────────────────────────
// GET /:sid/host
// ─────────────────────────────────────────────

describe('GET /:sid/host（求助方）', () => {
  test('没有 token → 401；用【另一个】合法 project token → 403（不是 404，也不是 401）', async () => {
    registerProject('other')
    const { sessionId } = await newSession()
    const path = `/v1/debug/sessions/${sessionId}/host`

    expect(await connectWs(path)).toMatchObject({ kind: 'rejected', status: 401 })

    const otherToken = await connectWs(path, hostHeaders('fgp_other'))
    expect(otherToken).toMatchObject({ kind: 'rejected', status: 403 })
    // 403 而不是 404（会话确实存在，只是不归你）、也不是 401（你的凭据有效，只是不是
    // 创建这个会话的那一个）——两种错的指引都会把人送到错误的下一步
    expect(await probeGet(path, hostHeaders('fgp_other'))).toEqual({
      status: 403,
      code: 'OPERATION_FORBIDDEN',
    })
  })

  test('未知 sid → 410', async () => {
    const r = await connectWs('/v1/debug/sessions/ZZZZZZ/host', hostHeaders())
    expect(r).toMatchObject({ kind: 'rejected', status: 410 })
    expect(await probeGet('/v1/debug/sessions/ZZZZZZ/host', hostHeaders())).toEqual({
      status: 410,
      code: 'DEBUG_CODE_EXPIRED',
    })
  })

  test('求助方连上 → 协助方绑定时收到 peer_bound；协助方连接开/关各有一次通知', async () => {
    const { sessionId } = await newSession()
    const host = openOrFail(await connectWs(`/v1/debug/sessions/${sessionId}/host`, hostHeaders()))

    const joiner = openOrFail(await connectWs(`/v1/debug/sessions/${sessionId}/join`, joinHeaders()))
    await waitFor('peer_bound 与 conn_opened', () => host.texts.length >= 2)
    expect(host.texts[0]).toEqual({ type: 'peer_bound', joinerIp: null })
    expect(host.texts[1]).toEqual({ type: 'conn_opened', connId: CONN_ID })

    joiner.ws.close()
    await waitFor('conn_closed', () => host.texts.some((t) => t.type === 'conn_closed'))
  })

  test('🔴 数据帧双向转发：求助方帧剥 connId，协助方帧补 connId', async () => {
    const { sessionId } = await newSession()
    const host = openOrFail(await connectWs(`/v1/debug/sessions/${sessionId}/host`, hostHeaders()))
    const joiner = openOrFail(await connectWs(`/v1/debug/sessions/${sessionId}/join`, joinHeaders()))
    await waitFor('绑定完成', () => joiner.texts.length >= 2)

    // 求助方 → 协助方：24 字节头（connId ‖ 计数器）+ 密文
    const counter = Buffer.alloc(8)
    counter.writeBigUInt64BE(7n)
    const ciphertext = Buffer.from('cipher-from-host')
    host.ws.send(Buffer.concat([Buffer.from(CONN_ID, 'hex'), counter, ciphertext]))
    await waitFor('协助方收到帧', () => joiner.frames.length > 0)
    expect(joiner.frames[0]).toEqual(Buffer.concat([counter, ciphertext]))

    // 协助方 → 求助方：只有 8 字节计数器 + 密文，manager 补上 connId
    const back = Buffer.from('cipher-from-joiner')
    joiner.ws.send(Buffer.concat([counter, back]))
    await waitFor('求助方收到帧', () => host.frames.length > 0)
    expect(host.frames[0]).toEqual(Buffer.concat([Buffer.from(CONN_ID, 'hex'), counter, back]))
  })

  test('求助方主动结束（ending）→ 两端都收到 closed，原因原样带过去', async () => {
    const { sessionId } = await newSession()
    const host = openOrFail(await connectWs(`/v1/debug/sessions/${sessionId}/host`, hostHeaders()))
    const joiner = openOrFail(await connectWs(`/v1/debug/sessions/${sessionId}/join`, joinHeaders()))
    await waitFor('绑定完成', () => joiner.texts.length >= 2)

    host.ws.send(JSON.stringify({ type: 'ending', reason: 'host_ended' }))
    await waitFor('closed', () => joiner.texts.some((t) => t.type === 'closed'))
    expect(joiner.texts.find((t) => t.type === 'closed')).toEqual({ type: 'closed', reason: 'host_ended' })
    await waitFor(
      '会话结束',
      () => db.select().from(debugSessions).all()[0]?.endReason === 'host_ended',
    )
  })

  test('求助方发来无法解析的控制帧 → 按 protocol_error 结束（不是静默忽略）', async () => {
    const { sessionId } = await newSession()
    const host = openOrFail(await connectWs(`/v1/debug/sessions/${sessionId}/host`, hostHeaders()))
    host.ws.send(JSON.stringify({ type: 'ending', reason: 'NOT_A_REASON' }))
    await waitFor('closed', () => host.texts.some((t) => t.type === 'closed'))
    expect(host.texts.find((t) => t.type === 'closed')).toEqual({ type: 'closed', reason: 'protocol_error' })
  })

  test('求助方断开常驻连接 → 会话以 host_ended 结束', async () => {
    const { sessionId } = await newSession()
    const host = openOrFail(await connectWs(`/v1/debug/sessions/${sessionId}/host`, hostHeaders()))
    await waitFor('连上', () => host.ws.readyState === WebSocket.OPEN)
    const joiner = openOrFail(await connectWs(`/v1/debug/sessions/${sessionId}/join`, joinHeaders()))
    await waitFor('绑定完成', () => joiner.texts.length >= 2)

    host.ws.close()
    await waitFor('closed', () => joiner.texts.some((t) => t.type === 'closed'))
    expect(joiner.texts.find((t) => t.type === 'closed')).toEqual({ type: 'closed', reason: 'host_ended' })
  })
})

// ─────────────────────────────────────────────
// 经理侧不得见到内容（§七）
// ─────────────────────────────────────────────

describe('manager 看不到内容', () => {
  test('🔴 走完整链路的密文标记既不在数据表里，也不被 manager 打印出来', async () => {
    const marker = 'PLAINTEXT-MARKER-7c1e'
    const logs: string[] = []
    // 记原文再改：恢复必须**逐字还原成同一个函数引用**，不能靠"删掉自己那层"猜
    // （猜错的话，这个文件之后所有用例的 console 都被换掉了，而它们不会知道）。
    const originals: Record<string, (...args: unknown[]) => void> = {}
    for (const level of ['log', 'warn', 'error'] as const) {
      originals[level] = console[level].bind(console) as (...args: unknown[]) => void
      console[level] = ((...args: unknown[]) => {
        logs.push(args.map((a) => (typeof a === 'string' ? a : JSON.stringify(a))).join(' '))
        originals[level]!(...args)
      }) as typeof console.log
    }
    try {
      const { sessionId } = await newSession()
      const host = openOrFail(await connectWs(`/v1/debug/sessions/${sessionId}/host`, hostHeaders()))
      const joiner = openOrFail(await connectWs(`/v1/debug/sessions/${sessionId}/join`, joinHeaders()))
      await waitFor('绑定完成', () => joiner.texts.length >= 2)

      const payload = Buffer.from(marker)
      host.ws.send(Buffer.concat([Buffer.from(CONN_ID, 'hex'), Buffer.alloc(8), payload]))
      await waitFor('协助方收到', () => joiner.frames.length > 0)
      // 正对照：这条链路上确实流过这段字节——否则下面两句"搜不到"什么都不证明
      expect(joiner.frames[0]!.includes(payload)).toBe(true)

      const dump = JSON.stringify(db.select().from(debugSessions).all())
      expect(dump).not.toContain(marker)
      expect(logs.join('\n')).not.toContain(marker)
    } finally {
      for (const level of ['log', 'warn', 'error'] as const) {
        console[level] = originals[level] as typeof console.log
      }
    }
  })
})
