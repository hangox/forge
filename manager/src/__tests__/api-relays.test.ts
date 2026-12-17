// manager/src/__tests__/api-relays.test.ts
//
// /api/relays（Relay 列表热更新管理面，docs/manager/08 方案①a）的 HTTP 层集成测试——
// 跟 api-main-path.test.ts 同一个手法（createApp() + app.request()，:memory: db）。
// 覆盖面按方案的风险点排：
//   - 存储/增删/幂等/复活（后悔药语义）；
//   - 🔴 DELETE 的 409 防线（方案 §2.3 的关键机关：有 runner 挂着 → RELAY_IN_USE +
//     占用清单；?force=true 才真删）——这是挡住 §1.3 地雷（删早了打挂 runner 地址上报）
//     的唯一闸门，必须钉死；
//   - 🔴 消费点换源（方案①a 的"热更新"本体）：parameters 发布与 runner 子集校验都改读
//     relays 表——POST 之后**不重启**，下一条 parameters 就带新 relay；DELETE 之后子集
//     校验立刻拒绝仍挂旧 relay 的上报（这正是 409 防线存在的原因，两条测试互为印证）；
//   - 校验沿用 FORGE_ALLOW_HTTP_RELAY 开关（不收紧成 https-only，方案 §2.2 点名）；
//   - 部署模板路由（§3.4）：物料同源、token 明文返回。

import BetterSqlite3 from 'better-sqlite3'
import type Database from 'better-sqlite3'
import type { Hono } from 'hono'
import { afterEach, beforeEach, describe, expect, test } from 'vitest'
import { eq } from 'drizzle-orm'
import { createApp } from '../app.ts'
import { closeDb, openDb, type Db } from '../db/client.ts'
import { relays as relaysTable, runners as runnersTable } from '../db/schema.ts'
import type { Config } from '../lib/config.ts'
import { hashToken } from '../lib/token.ts'
import { now } from '../lib/time.ts'
import { tokens as tokensTable } from '../db/schema.ts'

const BOOTSTRAP_KEY = 'test-bootstrap-key'

let sqlite: Database.Database
let db: Db
let app: Hono
let config: Config

beforeEach(() => {
  const opened = openDb(':memory:')
  sqlite = opened.sqlite
  db = opened.db
  config = {
    port: 0,
    dbPath: ':memory:',
    bootstrapKey: BOOTSTRAP_KEY,
    protocolCompatibility: 'observe',
    allowHttpRelay: true, // 测试环境默认豁免 http relay（同生产 dev 模式形态）
    relayAccessBearerToken: 'test-relay-token',
  }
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

async function loginBootstrap() {
  const res = await call('POST', '/api/session', { body: { token: BOOTSTRAP_KEY } })
  return { ...res, cookie: cookieFrom(res.headers) }
}

async function loginReadonly() {
  const { cookie } = await loginBootstrap()
  const tokenRes = await call('POST', '/api/tokens', { cookie, body: { role: 'readonly', name: '只读' } })
  const login = await call('POST', '/api/session', { body: { token: tokenRes.json.token } })
  return cookieFrom(login.headers)
}

/** 直插一条活跃 relay（绕过 API——API 本身是被测对象）。id 必须是路径安全的形式
 * （不带斜杠——DELETE 的 :id 参数只匹配单个 path segment）。 */
function insertRelay(url: string, id: string): string {
  db.insert(relaysTable).values({ id, url, addedAt: now(), addedBy: 'test' }).run()
  return id
}

/** 直插一台挂着指定 relay 的 runner（模拟地址上报后的落库形态）。 */
function insertRunnerWithRelays(name: string, relayUrls: string[]): string {
  const runnerId = `run_${name}`
  db.insert(runnersTable)
    .values({
      id: runnerId,
      name,
      hostname: name,
      httpUrl: 'http://127.0.0.1:7979',
      workspaceRoot: '/srv/forge',
      irohEndpointAddr: { endpointId: `ep_${name}`, relayUrls, directAddresses: [], dataPlaneVersions: [1], updatedAt: now() },
      irohEndpointUpdatedAt: now(),
      createdAt: now(),
    })
    .run()
  return runnerId
}

/** 直插一台带指定 httpUrl / directAddresses 的 runner——用于 suggestedNames 的
 * directAddresses 匹配测试。与 insertRunnerWithRelays 的区别：那个函数的 httpUrl 是写死的
 * 占位值（relayUrls 才是它要控制的变量）；这里反过来，httpUrl 和 directAddresses 都要能
 * 自定义，因为要测的正是"httpUrl 匹配不到、directAddresses 才匹配得到"这条新路径。 */
function insertRunnerWithAddresses(name: string, opts: { httpUrl?: string; directAddresses?: string[] }): string {
  const runnerId = `run_${name}`
  db.insert(runnersTable)
    .values({
      id: runnerId,
      name,
      hostname: name,
      httpUrl: opts.httpUrl ?? 'http://198.51.100.1:7979', // 默认给一个不会撞车的占位地址（TEST-NET-2，RFC 5737）
      workspaceRoot: '/srv/forge',
      irohEndpointAddr: {
        endpointId: `ep_${name}`,
        relayUrls: [],
        directAddresses: opts.directAddresses ?? [],
        dataPlaneVersions: [1],
        updatedAt: now(),
      },
      irohEndpointUpdatedAt: now(),
      createdAt: now(),
    })
    .run()
  return runnerId
}

describe('/api/relays（Relay 列表热更新，docs/manager/08 ①a）', () => {
  test('GET：items 按 url 排序 + runnerUsage 聚合自 runners 的 irohEndpointAddr', async () => {
    insertRelay('http://relay-2:3340/', 'rel_r2')
    insertRelay('http://relay-1:3340/', 'rel_r1')
    insertRunnerWithRelays('runner-linux-1', ['http://relay-1:3340/', 'http://relay-2:3340/'])
    insertRunnerWithRelays('runner-linux-3', ['http://relay-1:3340/'])

    const { cookie } = await loginBootstrap()
    const res = await call('GET', '/api/relays', { cookie })
    expect(res.status).toBe(200)
    expect(res.json.items.map((i: { url: string }) => i.url)).toEqual(['http://relay-1:3340/', 'http://relay-2:3340/'])
    const usage = Object.fromEntries(res.json.runnerUsage.map((u: { url: string; runners: string[] }) => [u.url, u.runners]))
    expect(usage['http://relay-1:3340/']).toEqual(['runner-linux-1', 'runner-linux-3'])
    expect(usage['http://relay-2:3340/']).toEqual(['runner-linux-1'])
  })

  test('POST：校验、规范化入库、幂等（重跑返回现有行）', async () => {
    const { cookie } = await loginBootstrap()
    // 入库前规范化：不带尾斜杠的输入存成规范化后的 URL
    const first = await call('POST', '/api/relays', { cookie, body: { url: 'http://relay-3:3340' } })
    expect(first.status).toBe(200)
    expect(first.json.url).toBe('http://relay-3:3340/')
    expect(first.json.resurrected).toBe(false)

    // 幂等：同一 URL（这次连写法都不一样）再 POST → 返回现有行，不新增
    const second = await call('POST', '/api/relays', { cookie, body: { url: 'http://relay-3:3340/' } })
    expect(second.status).toBe(200)
    expect(second.json.id).toBe(first.json.id)
    expect(second.json.resurrected).toBe(false)
    const count = db.select().from(relaysTable).all().length
    expect(count).toBe(1)
  })

  test('POST：未开 FORGE_ALLOW_HTTP_RELAY 时 http relay 被拒（沿用启动校验的同一开关）', async () => {
    config.allowHttpRelay = false // createApp 已把闭包 config 传给路由——直接改对象（引用共享）
    const { cookie } = await loginBootstrap()
    const res = await call('POST', '/api/relays', { cookie, body: { url: 'http://relay-3:3340' } })
    expect(res.status).toBe(400)
    expect(res.json.code).toBe('INVALID_RELAY_URL')

    // https 不受影响
    const ok = await call('POST', '/api/relays', { cookie, body: { url: 'https://relay.example.com' } })
    expect(ok.status).toBe(200)
  })

  // 2026-08-28 独立复核补：漏 scheme 的垃圾串（normalizeRelayUrl 会原样放行）必须在入库前
  // 被拒——放进去会被发布给 client/runner，报错等到远端 bind 才炸。WebUI 把误输入门槛
  // 降低了（随手一填就能发布），这条闸门跟着前移。
  test('POST：无法解析的 URL（漏 scheme）被拒 400，不入库', async () => {
    const { cookie } = await loginBootstrap()
    for (const garbage of ['10.211.218.58:3340', 'gl3 relay', 'http//typo.example.com']) {
      const res = await call('POST', '/api/relays', { cookie, body: { url: garbage } })
      expect(res.status, garbage).toBe(400)
      expect(res.json.code, garbage).toBe('INVALID_RELAY_URL')
      expect(res.json.error, garbage).toContain('无法解析')
    }
    // 一条都没入库
    expect(db.select().from(relaysTable).all()).toHaveLength(0)
  })

  // 🔴 与上面那条故意分开：纯空白 url 在 zValidator 这一层就被 `.trim().min(1)` 拒绝
  // （schema/api.ts createRelay.req 的 `.trim()` 是为了对齐这条路由改用 zValidator 之前
  // 手写的 `body.url.trim()` 判空逻辑），根本走不到 assertRelayUrlAllowed/normalizeRelayUrl
  // 那条路径——所以是 400 INVALID_BODY，不是 400 INVALID_RELAY_URL。这条测试钉住这个区分，
  // 防止以后有人"统一走 zValidator"时顺手把 `.trim()` 删掉却没有任何测试报警。
  test('POST：纯空白 url 在 zValidator 层被拒 400 INVALID_BODY（不是 INVALID_RELAY_URL），不入库', async () => {
    const { cookie } = await loginBootstrap()
    for (const blank of ['', '   ']) {
      const res = await call('POST', '/api/relays', { cookie, body: { url: blank } })
      expect(res.status, JSON.stringify(blank)).toBe(400)
      expect(res.json.code, JSON.stringify(blank)).toBe('INVALID_BODY')
    }
    expect(db.select().from(relaysTable).all()).toHaveLength(0)
  })

  test('POST：readonly 会话 403 ROLE_FORBIDDEN；未登录 401', async () => {
    const readonlyCookie = await loginReadonly()
    const forbidden = await call('POST', '/api/relays', { cookie: readonlyCookie, body: { url: 'https://r.example.com' } })
    expect(forbidden.status).toBe(403)
    expect(forbidden.json.code).toBe('ROLE_FORBIDDEN')

    const anon = await call('POST', '/api/relays', { body: { url: 'https://r.example.com' } })
    expect(anon.status).toBe(401)
  })

  test('DELETE：无占用直接软删；软删后 GET 不再列出，但行还在（后悔药的前提）', async () => {
    const id = insertRelay('http://relay-1:3340/', 'rel_r1')
    const { cookie } = await loginBootstrap()

    const res = await call('DELETE', `/api/relays/${id}`, { cookie })
    expect(res.status).toBe(200)
    expect(res.json.removedAt).toBeGreaterThan(0)

    const list = await call('GET', '/api/relays', { cookie })
    expect(list.json.items).toHaveLength(0)
    // 🔴 两条断言分开写、存在性在前：本用例标题里的「行还在（后悔药的前提）」是**关于行存在**
    // 的断言，而下面那句只验 `removedAt` 的值。原来写成 `expect(row?.removedAt).not.toBeNull()`
    // 时，`row` 整个不存在 ⇒ 收到 `undefined` ⇒ **`.not.toBeNull()` 会通过**（undefined !== null），
    // 也就是说"把软删误实现成物理删"这个回归**恰好会让这条用例变绿**——它声称要防的正是这个。
    // ⚠️ 判据（本项目通用）：`not.toBeNull()` **只在静态类型不含 `undefined` 时才成立**；
    //    类型里含 `undefined`（如 `T | undefined`、或加了 `?.` 的链式访问）一律必须用 `toBeDefined()`。
    const row = db.select().from(relaysTable).where(eq(relaysTable.id, id)).get()
    expect(row, '软删不是物理删：这一行必须还在').toBeDefined()
    expect(row!.removedAt, '软删之后 removedAt 必须被置上（不是 null）').not.toBeNull()
  })

  // 🔴 方案 §2.3 的关键机关 + §1.3 的地雷防线：这条测试红了，删 relay 就会开始打挂
  // 仍挂着它的 runner 的地址上报（错误链条见 runner-network.ts 的注释）。
  test('DELETE：仍有 runner 挂着 → 409 RELAY_IN_USE + 占用清单；?force=true 才真删', async () => {
    const id = insertRelay('http://relay-1:3340/', 'rel_r1')
    insertRunnerWithRelays('runner-linux-1', ['http://relay-1:3340/'])
    insertRunnerWithRelays('runner-linux-3', ['http://relay-1:3340/'])
    const { cookie } = await loginBootstrap()

    const blocked = await call('DELETE', `/api/relays/${id}`, { cookie })
    expect(blocked.status).toBe(409)
    expect(blocked.json.code).toBe('RELAY_IN_USE')
    expect(blocked.json.error).toContain('runner-linux-1')
    expect(blocked.json.error).toContain('runner-linux-3')
    expect(blocked.json.error).toContain('force')

    // 不 force：行仍在
    const row = db.select().from(relaysTable).where(eq(relaysTable.id, id)).get()
    expect(row?.removedAt).toBeNull()

    // force：跳过占用检查后执行删除。⚠️ 原注释写的是"真删"，**这是错的**：
    // routes/api-relays.ts 里 force 与不 force 走的是**同一条** `UPDATE … SET removedAt`，
    // 本实现从来不物理删（`removedAt` 就是软删标记）。照"真删"去理解会写出下面那种断言。
    const forced = await call('DELETE', `/api/relays/${id}?force=true`, { cookie })
    expect(forced.status).toBe(200)
    // 存在性在前、值在后（同上一条的判据）：`after?.removedAt` 在"行被物理删掉"时是 undefined，
    // 而 `.not.toBeNull()` 会**放行**它 —— 恰好放过"软删被改成了物理删"这个回归。
    const after = db.select().from(relaysTable).where(eq(relaysTable.id, id)).get()
    expect(after, 'force 之后行应当还在（同样只置 removedAt，不物理删）').toBeDefined()
    expect(after!.removedAt, 'force 生效后 removedAt 必须被置上').not.toBeNull()
  })

  test('DELETE：占用判定对字面不同但规范化后相同的 URL 一致（入库规范化 + 上报规范化同一套）', async () => {
    // 入库存的是规范化后的 http://relay-1:3340/；runner 上报的可能是未规范化的 http://relay-1:3340
    const id = insertRelay('http://relay-1:3340/', 'rel_r1')
    insertRunnerWithRelays('runner-linux-1', ['http://relay-1:3340'])
    const { cookie } = await loginBootstrap()

    const blocked = await call('DELETE', `/api/relays/${id}`, { cookie })
    expect(blocked.status).toBe(409)
  })

  test('POST：软删过的 URL 重新 POST → 复活（resurrected=true，后悔药语义）', async () => {
    const id = insertRelay('http://relay-1:3340/', 'rel_r1')
    const { cookie } = await loginBootstrap()
    await call('DELETE', `/api/relays/${id}`, { cookie })

    const back = await call('POST', '/api/relays', { cookie, body: { url: 'http://relay-1:3340/' } })
    expect(back.status).toBe(200)
    expect(back.json.resurrected).toBe(true)
    expect(back.json.id).toBe(id)
    expect(back.json.removedAt).toBeNull()

    const list = await call('GET', '/api/relays', { cookie })
    expect(list.json.items.map((i: { url: string }) => i.url)).toContain('http://relay-1:3340/')
  })

  // ── 消费点换源（①a 的"热更新"本体）：两个消费点都读 relays 表，POST 后立即生效 ──

  test('热更新→parameters 发布：POST 之后（不重启）数据源立即带新 relay', async () => {
    insertRelay('http://relay-1:3340/', 'rel_r1')
    const { cookie } = await loginBootstrap()

    // parameters 的 relayUrls 字段 = activeRelayUrls(db)（routes/network.ts 构造时每次查询），
    // 这里直接断言数据源；"路由→响应"链路由 device-network.test.ts 的
    // GET /v1/devices/me/network-parameters 测试覆盖（M1 后恢复的那条，走真实鉴权 +
    // capabilitySigner）。
    const { activeRelayUrls } = await import('../lib/relay-list.ts')
    expect(activeRelayUrls(db)).toEqual(['http://relay-1:3340/'])

    await call('POST', '/api/relays', { cookie, body: { url: 'http://relay-3:3340' } })
    expect(activeRelayUrls(db)).toEqual(['http://relay-1:3340/', 'http://relay-3:3340/'])
  })

  test('热更新→子集校验：DELETE 之后，仍挂被删 relay 的上报立刻 409（这正是 409 防线存在的原因）', async () => {
    const { activeRelayUrls } = await import('../lib/relay-list.ts')
    const { sameRelaySetOrSubset } = await import('../lib/network-policy.ts')
    insertRelay('http://relay-1:3340/', 'rel_r1')
    insertRelay('http://relay-2:3340/', 'rel_r2')

    // 两 relay 都在：挂 gl1+gl2 的上报合法
    expect(sameRelaySetOrSubset(['http://relay-1:3340/', 'http://relay-2:3340/'], activeRelayUrls(db))).toBe(true)

    // 删掉 gl2（无占用直删）：挂 gl2 的上报立刻非法——runner-network.ts 据此回 INVALID_RELAY_URL
    const { cookie } = await loginBootstrap()
    const row = db.select().from(relaysTable).where(eq(relaysTable.url, 'http://relay-2:3340/')).get()
    await call('DELETE', `/api/relays/${row!.id}`, { cookie })
    expect(sameRelaySetOrSubset(['http://relay-2:3340/'], activeRelayUrls(db))).toBe(false)
    expect(sameRelaySetOrSubset(['http://relay-1:3340/'], activeRelayUrls(db))).toBe(true)
  })

  test('启动种子：表空 → env 写入；表非空 → 表为准不覆盖（env 差异只打日志）', async () => {
    const { seedRelaysFromEnv } = await import('../lib/relay-list.ts')
    const seededConfig: Config = { ...config, relayUrls: ['http://relay-1:3340', 'http://relay-2:3340'] }

    seedRelaysFromEnv(db, seededConfig)
    const { activeRelayUrls } = await import('../lib/relay-list.ts')
    expect(activeRelayUrls(db)).toEqual(['http://relay-1:3340/', 'http://relay-2:3340/'])
    const rows = db.select().from(relaysTable).all()
    expect(rows.every((r) => r.addedBy === 'env-seed')).toBe(true)

    // 热删掉 gl1 之后"重启"（再 seed）：env 里的 gl1 **不复活**
    const gl1 = db.select().from(relaysTable).where(eq(relaysTable.url, 'http://relay-1:3340/')).get()
    db.update(relaysTable).set({ removedAt: now() }).where(eq(relaysTable.id, gl1!.id)).run()
    seedRelaysFromEnv(db, seededConfig)
    expect(activeRelayUrls(db)).toEqual(['http://relay-2:3340/'])
  })

  // ── 机器名（2026-09-04，用户诉求："这个地方应该要加上节点的名字……如果某个出问题了，
  // 我确实不知道"）：relays.name 是人工确认的真值，suggestedNames 是按 host 匹配 runner
  // httpUrl 算出的建议，两者独立返回，互不覆盖——覆盖面见 api-relays.ts 的注释 ──

  test('GET：suggestedNames 按 relay URL 的 host 精确匹配某台 runner 的 httpUrl host', async () => {
    insertRelay('http://10.211.218.56:3340/', 'rel_r1')
    db.insert(runnersTable)
      .values({
        id: 'run_gl1',
        name: 'runner-linux-1-forge-a',
        hostname: 'runner-linux-1',
        httpUrl: 'http://10.211.218.56:7979', // 跟 relay 同一台机器（同 IP，不同端口）
        workspaceRoot: '/srv/forge',
        createdAt: now(),
      })
      .run()
    const { cookie } = await loginBootstrap()
    const res = await call('GET', '/api/relays', { cookie })
    expect(res.status).toBe(200)
    const suggested = Object.fromEntries(res.json.suggestedNames.map((s: { url: string; name: string }) => [s.url, s.name]))
    expect(suggested['http://10.211.218.56:3340/']).toBe('runner-linux-1-forge-a')
    // 存量 name 列还没人设过，items 里对应行的 name 是 null——两个字段各自独立。
    expect(res.json.items[0].name).toBeNull()
  })

  // 🔴 真实生产数据实测过这个场景（runner-pool-1-forge-a / runner-pool-3-forge-a 两台的 httpUrl
  // 都是 http://127.0.0.1:7979，隧道/回环地址），不是虚构的边界情况。
  test('GET：多台 runner 共用同一个 host（回环/隧道地址）时，该 host 不给出任何建议——含糊比没有更危险', async () => {
    insertRelay('http://127.0.0.1:3340/', 'rel_x')
    insertRunnerWithRelays('runner-pool-1-forge-a', [])
    insertRunnerWithRelays('runner-pool-3-forge-a', []) // insertRunnerWithRelays 固定用 127.0.0.1:7979
    const { cookie } = await loginBootstrap()
    const res = await call('GET', '/api/relays', { cookie })
    expect(res.json.suggestedNames).toEqual([])
  })

  test('GET：relay 所在机器没有注册成 runner（纯 relay 专用机）时，同样不给出建议', async () => {
    insertRelay('http://10.217.44.137:3340/', 'rel_lonely')
    const { cookie } = await loginBootstrap()
    const res = await call('GET', '/api/relays', { cookie })
    expect(res.json.suggestedNames).toEqual([])
  })

  // ── 2026-09-04：suggestedNames 加入 directAddresses（docs/verification/15 的漂移证据
  // 促成——httpUrl 会漂移过期、天然覆盖不到多网卡机器没登记进 httpUrl 的那张网卡）──

  test('GET：httpUrl 匹配不到时，退到用 directAddresses 里任一地址的 host 匹配（双网机器的第二张网卡）', async () => {
    // 复刻 runner-mac-2 的真实处境：httpUrl 登记的是有线网卡，relay 实际跑在 WiFi 网卡上，
    // 只有 Iroh 上报的 directAddresses 里才看得到 WiFi 那个地址。
    insertRelay('http://10.217.124.10:3340/', 'rel_wifi')
    insertRunnerWithAddresses('runner-mac-2-ios-native', {
      httpUrl: 'http://10.211.219.171:7979',
      directAddresses: ['10.211.219.171:41641', '10.217.124.10:41641'],
    })
    const { cookie } = await loginBootstrap()
    const res = await call('GET', '/api/relays', { cookie })
    const suggested = Object.fromEntries(res.json.suggestedNames.map((s: { url: string; name: string }) => [s.url, s.name]))
    expect(suggested['http://10.217.124.10:3340/']).toBe('runner-mac-2-ios-native')
  })

  test('GET：httpUrl 那条路径不因为加了 directAddresses 匹配而失效（两者取并集，不是互斥）', async () => {
    insertRelay('http://10.211.218.56:3340/', 'rel_r1')
    insertRunnerWithAddresses('runner-linux-1-forge-a', {
      httpUrl: 'http://10.211.218.56:7979',
      directAddresses: [], // 这台还没有过一次 Iroh 上报
    })
    const { cookie } = await loginBootstrap()
    const res = await call('GET', '/api/relays', { cookie })
    const suggested = Object.fromEntries(res.json.suggestedNames.map((s: { url: string; name: string }) => [s.url, s.name]))
    expect(suggested['http://10.211.218.56:3340/']).toBe('runner-linux-1-forge-a')
  })

  // 🔴 含糊防线必须在新数据源下依然生效：几乎每台机器都会在 directAddresses 里报出同一个
  // 本机虚拟网桥地址（如 Docker 默认桥接 172.17.0.1）——这比 httpUrl 回环地址的碰撞更常见。
  // 如果这条防线只保护 httpUrl、不保护 directAddresses，加入 directAddresses 反而会让
  // "一址多机"的错误建议大量出现，比不加这个功能更糟。
  test('GET：directAddresses 撞出同一个 host（本机虚拟网桥）时，含糊防线同样生效，不给建议；且只拦撞车的那个 host，不殃及两台各自真实网卡的建议', async () => {
    insertRelay('http://172.17.0.1:3340/', 'rel_bridge')
    insertRelay('http://10.211.218.56:3340/', 'rel_r1') // runner-linux-1 自己真实网卡上的 relay，不该被连坐
    insertRunnerWithAddresses('runner-linux-1-forge-a', {
      httpUrl: 'http://10.211.218.56:7979',
      directAddresses: ['172.17.0.1:41641', '10.211.218.56:41641'],
    })
    insertRunnerWithAddresses('runner-linux-2-forge-a', {
      httpUrl: 'http://10.211.218.57:7979',
      directAddresses: ['172.17.0.1:41642'], // 同一个网桥 host，不同端口——host 才是判定单位
    })
    const { cookie } = await loginBootstrap()
    const res = await call('GET', '/api/relays', { cookie })
    const suggested = Object.fromEntries(res.json.suggestedNames.map((s: { url: string; name: string }) => [s.url, s.name]))
    expect(suggested['http://172.17.0.1:3340/']).toBeUndefined()
    expect(suggested['http://10.211.218.56:3340/']).toBe('runner-linux-1-forge-a')
  })

  test('PATCH：admin 设置机器名，GET 里带上；null 清空', async () => {
    const id = insertRelay('http://relay-1:3340/', 'rel_r1')
    const { cookie } = await loginBootstrap()

    const set = await call('PATCH', `/api/relays/${id}`, { cookie, body: { name: 'runner-linux-1' } })
    expect(set.status).toBe(200)
    expect(set.json.name).toBe('runner-linux-1')
    const list = await call('GET', '/api/relays', { cookie })
    expect(list.json.items[0].name).toBe('runner-linux-1')

    const cleared = await call('PATCH', `/api/relays/${id}`, { cookie, body: { name: null } })
    expect(cleared.status).toBe(200)
    expect(cleared.json.name).toBeNull()
  })

  test('PATCH：空字符串/纯空白名字被拒 400，不允许"有和没有之间"的状态', async () => {
    const id = insertRelay('http://relay-1:3340/', 'rel_r1')
    const { cookie } = await loginBootstrap()
    for (const bad of ['', '   ']) {
      const res = await call('PATCH', `/api/relays/${id}`, { cookie, body: { name: bad } })
      expect(res.status, JSON.stringify(bad)).toBe(400)
    }
  })

  test('PATCH：对不存在/已软删的 relay 返回 404', async () => {
    const { cookie } = await loginBootstrap()
    const missing = await call('PATCH', '/api/relays/rel_nope', { cookie, body: { name: 'x' } })
    expect(missing.status).toBe(404)

    const id = insertRelay('http://relay-1:3340/', 'rel_r1')
    await call('DELETE', `/api/relays/${id}`, { cookie })
    const onRemoved = await call('PATCH', `/api/relays/${id}`, { cookie, body: { name: 'x' } })
    expect(onRemoved.status).toBe(404)
  })

  test('PATCH：readonly 会话 403；未登录 401', async () => {
    const id = insertRelay('http://relay-1:3340/', 'rel_r1')
    const readonlyCookie = await loginReadonly()
    const forbidden = await call('PATCH', `/api/relays/${id}`, { cookie: readonlyCookie, body: { name: 'x' } })
    expect(forbidden.status).toBe(403)

    const anon = await call('PATCH', `/api/relays/${id}`, { body: { name: 'x' } })
    expect(anon.status).toBe(401)
  })

  // ── §3.4 部署模板 ──
  test('GET /deploy-template：物料同源自 deploy/iroh-relay/，token 明文返回（四轮定稿）', async () => {
    const { cookie } = await loginBootstrap()
    const res = await call('GET', '/api/relays/deploy-template', { cookie })
    expect(res.status).toBe(200)
    // config.toml 是仓库 example 原文（占位 token，不造第三种部署形态）
    expect(res.json.configToml).toContain('dev-token-placeholder')
    expect(res.json.configToml).not.toContain('test-relay-token')
    // compose 与仓库一致（:? fail-fast 那行是识别特征）
    expect(res.json.dockerCompose).toContain('IROH_RELAY_ACCESS_TOKEN')
    // 真实 token 来自 manager 内存，明文返回
    expect(res.json.token).toBe('test-relay-token')
  })

  test('GET /deploy-template：readonly 也能拿（单登录用户小团队，不设 admin 门槛）', async () => {
    const readonlyCookie = await loginReadonly()
    const res = await call('GET', '/api/relays/deploy-template', { cookie: readonlyCookie })
    expect(res.status).toBe(200)
  })

  // ── relay 别名分组（docs/manager/08 方案①c，2026-09-06）：管理面写约束 ──
  //
  // capability 响应侧的展开语义（expandRelayAliases）本身在 lib/__tests__/relay-list.test.ts
  // 和 lib/__tests__/network-endpoints.test.ts 覆盖；这里只测管理面写路径
  // （POST/PATCH/复活 + assertRelayGroupConfiguration 的事务性拒绝）。

  describe('relay 别名分组：POST/PATCH 写约束（docs/manager/08 方案①c）', () => {
    test('POST：显式 groupKey 建组，GET items 里带上', async () => {
      const { cookie } = await loginBootstrap()
      const res = await call('POST', '/api/relays', { cookie, body: { url: 'http://relay-1:3340', groupKey: 'dual-nic-1' } })
      expect(res.status).toBe(200)
      expect(res.json.groupKey).toBe('dual-nic-1')
      const list = await call('GET', '/api/relays', { cookie })
      expect(list.json.items[0].groupKey).toBe('dual-nic-1')
    })

    test('POST：已分组的 URL 重复 POST（不带 groupKey 字段）→ 幂等重跑不清组', async () => {
      const { cookie } = await loginBootstrap()
      await call('POST', '/api/relays', { cookie, body: { url: 'http://relay-1:3340', groupKey: 'g1' } })
      const second = await call('POST', '/api/relays', { cookie, body: { url: 'http://relay-1:3340' } })
      expect(second.status).toBe(200)
      expect(second.json.groupKey).toBe('g1')
    })

    test('POST：已分组的 URL 重复 POST 显式 groupKey:null → 清空（跟"缺省"是两回事）', async () => {
      const { cookie } = await loginBootstrap()
      await call('POST', '/api/relays', { cookie, body: { url: 'http://relay-1:3340', groupKey: 'g1' } })
      const second = await call('POST', '/api/relays', { cookie, body: { url: 'http://relay-1:3340', groupKey: null } })
      expect(second.status).toBe(200)
      expect(second.json.groupKey).toBeNull()
    })

    test('POST：分组第 9 条触发 409 RELAY_GROUP_TOO_LARGE，行数仍是 8，新 URL 未入库（不隐式截断）', async () => {
      const { cookie } = await loginBootstrap()
      for (let i = 0; i < 8; i++) {
        const res = await call('POST', '/api/relays', { cookie, body: { url: `http://r${i}:3340`, groupKey: 'g1' } })
        expect(res.status, `第 ${i} 条建组失败`).toBe(200)
      }
      expect(db.select().from(relaysTable).all()).toHaveLength(8)

      const ninth = await call('POST', '/api/relays', { cookie, body: { url: 'http://r8:3340', groupKey: 'g1' } })
      expect(ninth.status).toBe(409)
      expect(ninth.json.code).toBe('RELAY_GROUP_TOO_LARGE')

      const after = db.select().from(relaysTable).all()
      expect(after).toHaveLength(8) // 没有新增
      expect(after.some((r) => r.url.includes('r8'))).toBe(false)
    })

    test('PATCH：把第 9 条 URL 改组进已满 8 条的组 → 409，目标行的旧 groupKey 不变（事务回滚）', async () => {
      const { cookie } = await loginBootstrap()
      for (let i = 0; i < 8; i++) {
        await call('POST', '/api/relays', { cookie, body: { url: `http://r${i}:3340`, groupKey: 'g1' } })
      }
      const ninthId = insertRelay('http://r8:3340/', 'rel_r8') // 直接插入，无分组
      expect(db.select().from(relaysTable).where(eq(relaysTable.id, ninthId)).get()!.groupKey).toBeNull()

      const res = await call('PATCH', `/api/relays/${ninthId}`, { cookie, body: { groupKey: 'g1' } })
      expect(res.status).toBe(409)
      expect(res.json.code).toBe('RELAY_GROUP_TOO_LARGE')

      const after = db.select().from(relaysTable).where(eq(relaysTable.id, ninthId)).get()!
      expect(after.groupKey).toBeNull() // 未被改动
    })

    test('POST 复活：把已软删的第 9 条 URL 复活进已满 8 条的组 → 409，removedAt 仍非空、groupKey 仍旧值', async () => {
      const { cookie } = await loginBootstrap()
      for (let i = 0; i < 8; i++) {
        await call('POST', '/api/relays', { cookie, body: { url: `http://r${i}:3340`, groupKey: 'g1' } })
      }
      const deadId = insertRelay('http://dead:3340/', 'rel_dead')
      db.update(relaysTable).set({ removedAt: now(), groupKey: 'old-group' }).where(eq(relaysTable.id, deadId)).run()

      const res = await call('POST', '/api/relays', { cookie, body: { url: 'http://dead:3340', groupKey: 'g1' } })
      expect(res.status).toBe(409)
      expect(res.json.code).toBe('RELAY_GROUP_TOO_LARGE')

      const after = db.select().from(relaysTable).where(eq(relaysTable.id, deadId)).get()!
      // ✅ **保持 `.not.toBeNull()`**：`after` 已被 `get()!` 断言存在，且 `removedAt` 列类型是
      // `number | null`（**不含 `undefined`**）⇒ 这里本来就对，不是漏改（判据见本文件开头那条注释）。
      expect(after.removedAt).not.toBeNull()
      expect(after.groupKey).toBe('old-group')
    })

    // 🔴 防住"只检查每个 group 自身大小"这个更笨的实现——两组各自都没超 8，但某台 runner
    // 的原始上报同时命中两组，改动其中一组的成员数会让这台 runner 的 union 展开超限。
    test('POST：单组各自没超，但某台 runner 命中的两组 union 超限 → 409（不能只查各组成员数）', async () => {
      const { cookie } = await loginBootstrap()
      for (let i = 0; i < 4; i++) await call('POST', '/api/relays', { cookie, body: { url: `http://a${i}:3340`, groupKey: 'ga' } })
      for (let i = 0; i < 4; i++) await call('POST', '/api/relays', { cookie, body: { url: `http://b${i}:3340`, groupKey: 'gb' } })
      insertRunnerWithRelays('runner-union', ['http://a0:3340/', 'http://b0:3340/']) // union = 4+4 = 8，恰好没超

      // 给 gb 组新增第 5 条：gb 自身变 5（仍 ≤8），但这台 runner 的 union 变成 4+5=9。
      const res = await call('POST', '/api/relays', { cookie, body: { url: 'http://b4:3340', groupKey: 'gb' } })
      expect(res.status).toBe(409)
      expect(res.json.code).toBe('RELAY_GROUP_TOO_LARGE')
      expect(db.select().from(relaysTable).all().some((r) => r.url.includes('b4'))).toBe(false)
    })

    test('PATCH：只改 name 时 groupKey 逐字不变；只改 groupKey 时 name 逐字不变（两字段互不污染）', async () => {
      const { cookie } = await loginBootstrap()
      const created = await call('POST', '/api/relays', { cookie, body: { url: 'http://relay-1:3340', groupKey: 'g1' } })
      const id = created.json.id
      await call('PATCH', `/api/relays/${id}`, { cookie, body: { name: 'runner-linux-1' } })

      const nameOnly = await call('PATCH', `/api/relays/${id}`, { cookie, body: { name: 'renamed' } })
      expect(nameOnly.status).toBe(200)
      expect(nameOnly.json.name).toBe('renamed')
      expect(nameOnly.json.groupKey).toBe('g1') // 不变

      const groupOnly = await call('PATCH', `/api/relays/${id}`, { cookie, body: { groupKey: 'g2' } })
      expect(groupOnly.status).toBe(200)
      expect(groupOnly.json.groupKey).toBe('g2')
      expect(groupOnly.json.name).toBe('renamed') // 不变
    })

    test('PATCH：既不带 name 也不带 groupKey 的空 body 被拒 400（refine：至少一个字段）', async () => {
      const id = insertRelay('http://relay-1:3340/', 'rel_r1')
      const { cookie } = await loginBootstrap()
      const res = await call('PATCH', `/api/relays/${id}`, { cookie, body: {} })
      expect(res.status).toBe(400)
    })

    // 🔴 展开语义只在 capability 响应侧生效——管理面的 runnerUsage/RELAY_IN_USE 判定必须
    // 继续只看 runner 原始上报，不能因为"A/B 同组"就把 B 也算成"正被挂着"。
    test('GET runnerUsage：runner 只报 A，A/B 同组时 runnerUsage 只记 A，不被展开语义污染', async () => {
      const { cookie } = await loginBootstrap()
      await call('POST', '/api/relays', { cookie, body: { url: 'http://relay-1:3340', groupKey: 'g1' } })
      await call('POST', '/api/relays', { cookie, body: { url: 'http://relay-2:3340', groupKey: 'g1' } })
      insertRunnerWithRelays('runner-linux-1', ['http://relay-1:3340/'])

      const res = await call('GET', '/api/relays', { cookie })
      const usage = Object.fromEntries(
        res.json.runnerUsage.map((u: { url: string; runners: string[] }) => [u.url, u.runners]),
      )
      expect(usage['http://relay-1:3340/']).toEqual(['runner-linux-1'])
      expect(usage['http://relay-2:3340/']).toBeUndefined()
    })

    test('DELETE：同组但 runner 没有直接上报的那一半，删除不受 RELAY_IN_USE 阻挡——占用判定不采用展开语义', async () => {
      const { cookie } = await loginBootstrap()
      await call('POST', '/api/relays', { cookie, body: { url: 'http://relay-1:3340', groupKey: 'g1' } })
      const b = await call('POST', '/api/relays', { cookie, body: { url: 'http://relay-2:3340', groupKey: 'g1' } })
      insertRunnerWithRelays('runner-linux-1', ['http://relay-1:3340/'])

      const del = await call('DELETE', `/api/relays/${b.json.id}`, { cookie })
      expect(del.status).toBe(200) // 不是 409
    })
  })
})
