// manager/src/__tests__/api-runner-telemetry.test.ts
//
// GET /api/runner-telemetry（T7）的 HTTP 层集成测试——同 api-relays.test.ts 的手法
// （createApp() + app.request()，:memory: db，`loginBootstrap()` 换 session cookie）。
//
// 覆盖 T7 裁决③④⑤⑥ 在这条路由上的落地：
//   - not-planned：memory.pressure_level 从没进过 CURRENT_PLAN_INSTANCES，必须显示"未参与"；
//   - awaiting-first-report vs missing：manager 刚启动 vs 早该等到过样本，靠 managerStartedAt
//     区分（team-lead T7 裁决 b）；
//   - ok/failed/unsupported/stale：telemetrySampleStore.ingest() 之后如实透传；
//   - 🔴 纯读：不触碰 deps.reduce/persistTransition，见路由文件头。

import BetterSqlite3 from 'better-sqlite3'
import type Database from 'better-sqlite3'
import type { Hono } from 'hono'
import { afterEach, beforeEach, describe, expect, test } from 'vitest'
import { createApp } from '../app.ts'
import { closeDb, openDb, type Db } from '../db/client.ts'
import { runners as runnersTable } from '../db/schema.ts'
import type { Config } from '../lib/config.ts'
import { now } from '../lib/time.ts'
import type { AppDeps } from '../deps.ts'
import type { NormalizedTelemetryObservation } from '../lib/telemetry-normalize.ts'
import type { TelemetrySample } from '../../schema/telemetry.ts'
import { AWAITING_FIRST_REPORT_WINDOW_MS, NO_RECENT_REPORT_ERROR_CODE } from '../routes/api-runner-telemetry.ts'
import { CURRENT_PLAN_INSTANCES } from '../routes/runner-telemetry.ts'

const BOOTSTRAP_KEY = 'test-bootstrap-key'

let sqlite: Database.Database
let db: Db
let app: Hono
let deps: AppDeps

beforeEach(() => {
  const opened = openDb(':memory:')
  sqlite = opened.sqlite
  db = opened.db
  const config: Config = { port: 0, dbPath: ':memory:', bootstrapKey: BOOTSTRAP_KEY, protocolCompatibility: 'observe' }
  ;({ app, deps } = createApp(db, config))
})

afterEach(() => {
  closeDb(sqlite)
})

async function call(method: string, path: string, opts: { cookie?: string; body?: unknown } = {}) {
  const headers: Record<string, string> = {}
  if (opts.cookie) headers.Cookie = opts.cookie
  if (opts.body !== undefined) headers['Content-Type'] = 'application/json'
  const res = await app.request(path, { method, headers, body: opts.body !== undefined ? JSON.stringify(opts.body) : undefined })
  const text = await res.text()
  return { status: res.status, json: text.length > 0 ? JSON.parse(text) : null, headers: res.headers }
}

function cookieFrom(headers: Headers): string {
  const raw = headers.get('set-cookie')
  if (!raw) throw new Error('响应没有 Set-Cookie 头')
  return raw.split(';')[0]!
}

async function loginBootstrap(): Promise<string> {
  const res = await app.request('/api/session', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ token: BOOTSTRAP_KEY }),
  })
  return cookieFrom(res.headers)
}

async function loginReadonly(): Promise<string> {
  const adminCookie = await loginBootstrap()
  const tokenRes = await call('POST', '/api/tokens', { cookie: adminCookie, body: { role: 'readonly', name: '只读' } })
  const login = await call('POST', '/api/session', { body: { token: tokenRes.json.token } })
  return cookieFrom(login.headers)
}

function insertRunner(id: string, name: string): void {
  db.insert(runnersTable)
    .values({ id, name, hostname: name, httpUrl: 'http://127.0.0.1:7979', workspaceRoot: '/srv/forge', createdAt: now() })
    .run()
}

/** 占位 wire 样本——`ingest()` 的去重比对只在同一个身份键重复 ingest 时才用得上，
 * 测试里每次用不同的 (runnerId, instanceId) 组合，内容本身不影响这条路由的行为。 */
function placeholderWireSample(instanceId: string, definitionId: string): TelemetrySample {
  return {
    instanceId,
    definitionId,
    definitionRevision: 1,
    collectorEpoch: 'epoch-test',
    sampleSeq: 1,
    ageMs: 0,
    windowMs: 10_000,
    aggregation: 'delta-ratio',
    scope: 'execution-host',
    status: 'ok',
    value: 0,
  }
}

/** `receivedAt` 可覆盖——staleAfterMs 相关测试需要构造"很久以前收到的"样本，不能只用
 * `now()`。默认仍是当下时刻，不影响既有测试。 */
function ingest(
  runnerId: string,
  instanceId: string,
  definitionId: string,
  observation: NormalizedTelemetryObservation,
  receivedAt: number = now(),
): void {
  deps.telemetrySampleStore.ingest(runnerId, placeholderWireSample(instanceId, definitionId), observation, receivedAt)
}

describe('GET /api/runner-telemetry', () => {
  test('未登录 ⇒ 401', async () => {
    const { status } = await call('GET', '/api/runner-telemetry')
    expect(status).toBe(401)
  })

  test('没有任何 runner ⇒ definitions 非空、runners 为空数组（不是缺字段）', async () => {
    const cookie = await loginBootstrap()
    const { status, json } = await call('GET', '/api/runner-telemetry', { cookie })
    expect(status).toBe(200)
    expect(json.runners).toEqual([])
    // registry 全集：动态三条 + 两条静态硬件事实。
    expect(json.definitions.map((d: { definitionId: string }) => d.definitionId).sort()).toEqual([
      'cpu.busy_ratio',
      'memory.available_ratio',
      'memory.pressure_level',
      'system.logical_cores',
      'system.total_memory_bytes',
    ])
  })

  test('memory.pressure_level 恒为 not-planned（registry 认识、但从没进过 CURRENT_PLAN_INSTANCES）', async () => {
    insertRunner('run_a', 'runner-a')
    const cookie = await loginBootstrap()
    const { json } = await call('GET', '/api/runner-telemetry', { cookie })
    const runnerA = json.runners.find((r: { runnerId: string }) => r.runnerId === 'run_a')
    expect(runnerA.samples['memory.pressure_level']).toEqual({ state: 'not-planned' })
  })

  test('计划里有、manager 刚启动、还没等到样本 ⇒ awaiting-first-report（不是 missing）', async () => {
    insertRunner('run_a', 'runner-a')
    const cookie = await loginBootstrap()
    const { json } = await call('GET', '/api/runner-telemetry', { cookie })
    const runnerA = json.runners.find((r: { runnerId: string }) => r.runnerId === 'run_a')
    expect(runnerA.samples['cpu.busy_ratio']).toEqual({ state: 'awaiting-first-report' })
  })

  test('计划里有、manager 早该等到过样本（超过 AWAITING_FIRST_REPORT_WINDOW_MS）⇒ missing', async () => {
    insertRunner('run_a', 'runner-a')
    // 反证对照：改动前一个测试里同样的输入（没 ingest 任何样本）走 awaiting-first-report，
    // 这里唯一变量是 managerStartedAt 被推到窗口之外——两条测试合起来才证明"是窗口在起作用"。
    deps.managerStartedAt = now() - AWAITING_FIRST_REPORT_WINDOW_MS - 1_000
    const cookie = await loginBootstrap()
    const { json } = await call('GET', '/api/runner-telemetry', { cookie })
    const runnerA = json.runners.find((r: { runnerId: string }) => r.runnerId === 'run_a')
    expect(runnerA.samples['cpu.busy_ratio']).toEqual({ state: 'missing' })
  })

  test('ok 样本如实透传（value + receivedAt）', async () => {
    insertRunner('run_a', 'runner-a')
    ingest('run_a', 'host-cpu', 'cpu.busy_ratio', { status: 'ok', value: 0.42 })
    const cookie = await loginBootstrap()
    const { json } = await call('GET', '/api/runner-telemetry', { cookie })
    const runnerA = json.runners.find((r: { runnerId: string }) => r.runnerId === 'run_a')
    expect(runnerA.samples['cpu.busy_ratio'].state).toBe('ok')
    expect(runnerA.samples['cpu.busy_ratio'].value).toBe(0.42)
    expect(typeof runnerA.samples['cpu.busy_ratio'].receivedAt).toBe('number')
  })

  test('unsupported 样本如实透传 errorCode（不折叠掉三个诊断码的区别）', async () => {
    insertRunner('run_a', 'runner-a')
    ingest('run_a', 'host-cpu', 'cpu.busy_ratio', { status: 'unsupported', errorCode: 'SCOPE_NOT_VERIFIED' })
    const cookie = await loginBootstrap()
    const { json } = await call('GET', '/api/runner-telemetry', { cookie })
    const runnerA = json.runners.find((r: { runnerId: string }) => r.runnerId === 'run_a')
    expect(runnerA.samples['cpu.busy_ratio']).toMatchObject({ state: 'unsupported', errorCode: 'SCOPE_NOT_VERIFIED' })
  })

  test('failed/stale 样本同样如实透传，且没有 value 字段（不是被压成 0）', async () => {
    insertRunner('run_a', 'runner-a')
    ingest('run_a', 'host-cpu', 'cpu.busy_ratio', { status: 'failed', errorCode: 'READ_TIMEOUT' })
    const cookie = await loginBootstrap()
    const { json } = await call('GET', '/api/runner-telemetry', { cookie })
    const runnerA = json.runners.find((r: { runnerId: string }) => r.runnerId === 'run_a')
    expect(runnerA.samples['cpu.busy_ratio'].state).toBe('failed')
    expect(runnerA.samples['cpu.busy_ratio'].value).toBeUndefined()
  })

  test('readonly 会话同样能读（这是只读页面，不需要 admin）', async () => {
    const cookie = await loginReadonly()
    const { status } = await call('GET', '/api/runner-telemetry', { cookie })
    expect(status).toBe(200)
  })
})

// ─────────────────────────────────────────────
// staleAfterMs 执行（reviewer 2026-09-10 复核指出的真实缺陷：不是"预留态"，是一个已经在
// 下发的计划字段、零消费方——仓库纯内存 latestFor() 没有任何过期，一台停止上报的 runner
// 会把最后一条读数永远冻在页面上，标着"刚刚"，冒充当前值）。
// ─────────────────────────────────────────────
describe('staleAfterMs 执行', () => {
  function staleAfterMsFor(definitionId: string): number {
    const instance = CURRENT_PLAN_INSTANCES.find((i) => i.definitionId === definitionId)
    if (!instance) throw new Error(`测试假设 ${definitionId} 在 CURRENT_PLAN_INSTANCES 里——前提已经不成立`)
    return instance.staleAfterMs
  }

  test('一条很久以前的 ok 样本必须显示成 stale，不是继续冒充当前值', async () => {
    insertRunner('run_a', 'runner-a')
    const staleAfterMs = staleAfterMsFor('cpu.busy_ratio')
    ingest('run_a', 'host-cpu', 'cpu.busy_ratio', { status: 'ok', value: 0.42 }, now() - staleAfterMs - 1_000)
    const cookie = await loginBootstrap()
    const { json } = await call('GET', '/api/runner-telemetry', { cookie })
    const runnerA = json.runners.find((r: { runnerId: string }) => r.runnerId === 'run_a')
    expect(runnerA.samples['cpu.busy_ratio']).toMatchObject({ state: 'stale', errorCode: NO_RECENT_REPORT_ERROR_CODE })
    expect(runnerA.samples['cpu.busy_ratio'].value).toBeUndefined()
  })

  test('反证：一条刚收到的 ok 样本（未超过 staleAfterMs）必须仍是 ok，不能矫枉过正', async () => {
    insertRunner('run_a', 'runner-a')
    const staleAfterMs = staleAfterMsFor('cpu.busy_ratio')
    ingest('run_a', 'host-cpu', 'cpu.busy_ratio', { status: 'ok', value: 0.42 }, now() - staleAfterMs + 1_000)
    const cookie = await loginBootstrap()
    const { json } = await call('GET', '/api/runner-telemetry', { cookie })
    const runnerA = json.runners.find((r: { runnerId: string }) => r.runnerId === 'run_a')
    expect(runnerA.samples['cpu.busy_ratio'].state).toBe('ok')
  })

  test('一条很久以前的 failed 样本同样必须显示成 stale（陈旧的"失败"诊断跟陈旧的数值是同一类问题）', async () => {
    insertRunner('run_a', 'runner-a')
    const staleAfterMs = staleAfterMsFor('cpu.busy_ratio')
    ingest('run_a', 'host-cpu', 'cpu.busy_ratio', { status: 'failed', errorCode: 'READ_TIMEOUT' }, now() - staleAfterMs - 1_000)
    const cookie = await loginBootstrap()
    const { json } = await call('GET', '/api/runner-telemetry', { cookie })
    const runnerA = json.runners.find((r: { runnerId: string }) => r.runnerId === 'run_a')
    expect(runnerA.samples['cpu.busy_ratio']).toMatchObject({ state: 'stale', errorCode: NO_RECENT_REPORT_ERROR_CODE })
  })

  test('unsupported 样本故意不套 staleAfterMs——低频重发（5 分钟）本身就比 staleAfterMs（30 秒）慢得多，套用会把健康的重发节奏误判成陈旧', async () => {
    insertRunner('run_a', 'runner-a')
    const staleAfterMs = staleAfterMsFor('cpu.busy_ratio')
    // 故意选一个"远超 staleAfterMs，但远不到 AWAITING_FIRST_REPORT_WINDOW_MS（6 分钟，
    // unsupported 真正在用的阈值）"的 age，验证它不会被 staleAfterMs 误伤——这正是低频
    // 重发场景里两次重发之间的正常状态。
    ingest('run_a', 'host-cpu', 'cpu.busy_ratio', { status: 'unsupported', errorCode: 'SCOPE_NOT_VERIFIED' }, now() - staleAfterMs * 3)
    const cookie = await loginBootstrap()
    const { json } = await call('GET', '/api/runner-telemetry', { cookie })
    const runnerA = json.runners.find((r: { runnerId: string }) => r.runnerId === 'run_a')
    expect(runnerA.samples['cpu.busy_ratio']).toMatchObject({ state: 'unsupported', errorCode: 'SCOPE_NOT_VERIFIED' })
  })

  // ── team-lead 2026-09-10 裁决①：unsupported 彻底下线也不能永远冻结在页面上，
  //    阈值复用 AWAITING_FIRST_REPORT_WINDOW_MS（已被跨语言测试证明 >= 重发间隔），
  //    不新造常量 ──

  test('unsupported 样本超过 AWAITING_FIRST_REPORT_WINDOW_MS 仍未刷新 ⇒ 必须翻 stale（runner 彻底下线，不能永远冻结）', async () => {
    insertRunner('run_a', 'runner-a')
    ingest(
      'run_a',
      'host-cpu',
      'cpu.busy_ratio',
      { status: 'unsupported', errorCode: 'SCOPE_NOT_VERIFIED' },
      now() - AWAITING_FIRST_REPORT_WINDOW_MS - 1_000,
    )
    const cookie = await loginBootstrap()
    const { json } = await call('GET', '/api/runner-telemetry', { cookie })
    const runnerA = json.runners.find((r: { runnerId: string }) => r.runnerId === 'run_a')
    expect(runnerA.samples['cpu.busy_ratio']).toMatchObject({ state: 'stale', errorCode: NO_RECENT_REPORT_ERROR_CODE })
  })

  test('反证边界：unsupported 样本未超过 AWAITING_FIRST_REPORT_WINDOW_MS（哪怕远超 staleAfterMs）仍必须是 unsupported，不能矫枉过正', async () => {
    insertRunner('run_a', 'runner-a')
    ingest(
      'run_a',
      'host-cpu',
      'cpu.busy_ratio',
      { status: 'unsupported', errorCode: 'SCOPE_NOT_VERIFIED' },
      now() - AWAITING_FIRST_REPORT_WINDOW_MS + 1_000,
    )
    const cookie = await loginBootstrap()
    const { json } = await call('GET', '/api/runner-telemetry', { cookie })
    const runnerA = json.runners.find((r: { runnerId: string }) => r.runnerId === 'run_a')
    expect(runnerA.samples['cpu.busy_ratio']).toMatchObject({ state: 'unsupported', errorCode: 'SCOPE_NOT_VERIFIED' })
  })
})
