// manager/src/__tests__/runner-telemetry-samples.test.ts
//
// HTTP 层集成测试：POST /v1/runners/me/telemetry/samples（T5）。同 http-main-path.test.ts
// 的形态——createApp() 装出的真实 Hono app，用 app.request() 直接喂请求，:memory: SQLite。
//
// 覆盖 §五·T5 清单 A①⑥ 在 HTTP 这一层的落地：epoch 只接受当前值（不管新旧方向）、
// unknown-definition 走 rejected、ack 三态经真实路由往返仍然如实。lib 层（registry/
// normalize/sample-store）的单元测试已经覆盖了内部判断逻辑，这里只验证路由把它们接对了
// ——不重复造轮子去覆盖 lib 层已经测过的每个分支。

import BetterSqlite3 from 'better-sqlite3'
import type Database from 'better-sqlite3'
import type { Hono } from 'hono'
import { afterEach, beforeEach, describe, expect, test } from 'vitest'
import { createApp } from '../app.ts'
import { closeDb, openDb, type Db } from '../db/client.ts'
import type { Config } from '../lib/config.ts'
import { findDefinition } from '../lib/telemetry-registry.ts'
import { CURRENT_PLAN_INSTANCES, wasDefinitionEverPlanned } from '../routes/runner-telemetry.ts'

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

async function call(method: string, path: string, opts: { token?: string; body?: unknown } = {}) {
  const headers: Record<string, string> = {}
  if (opts.token) headers.Authorization = `Bearer ${opts.token}`
  if (opts.body !== undefined) headers['Content-Type'] = 'application/json'
  const res = await app.request(path, { method, headers, body: opts.body !== undefined ? JSON.stringify(opts.body) : undefined })
  const text = await res.text()
  return { status: res.status, json: text.length > 0 ? JSON.parse(text) : null }
}

async function registerRunner(name = 'runner-a') {
  const { json } = await call('POST', '/v1/runners/register', {
    token: BOOTSTRAP_KEY,
    body: { name, hostname: 'h', httpUrl: 'http://127.0.0.1:7979', labels: [], maxConcurrent: 1, workspaceRoot: '/srv/forge' },
  })
  return json as { runnerId: string; runnerToken: string }
}

// register 落库的 epoch 恒为 0（RegisterRunner 事件：`epoch: 0`）——不用另外心跳一次，
// 直接用这个值构造合法请求。
const REGISTERED_EPOCH = 0

function samplesBody(overrides: Record<string, unknown> = {}) {
  return {
    version: 1,
    epoch: REGISTERED_EPOCH,
    collectionRevision: 'p000000000000',
    collectors: { 'cpu.busy_ratio': 1 },
    samples: [
      {
        instanceId: 'host-cpu',
        definitionId: 'cpu.busy_ratio',
        definitionRevision: 1,
        collectorEpoch: 'epoch-a',
        sampleSeq: 1,
        ageMs: 100,
        windowMs: 10_000,
        aggregation: 'delta-ratio',
        scope: 'execution-host',
        status: 'ok',
        value: 0.42,
      },
    ],
    ...overrides,
  }
}

describe('POST /v1/runners/me/telemetry/samples', () => {
  test('合法请求 ⇒ 200，ack 数组与请求样本一一对应，outcome=accepted', async () => {
    const runner = await registerRunner()
    const { status, json } = await call('POST', '/v1/runners/me/telemetry/samples', {
      token: runner.runnerToken,
      body: samplesBody(),
    })
    expect(status).toBe(200)
    expect(json.results).toHaveLength(1)
    expect(json.results[0]).toMatchObject({
      instanceId: 'host-cpu',
      definitionId: 'cpu.busy_ratio',
      definitionRevision: 1,
      collectorEpoch: 'epoch-a',
      sampleSeq: 1,
      outcome: 'accepted',
    })
    expect(typeof json.desiredCollectionRevision).toBe('string')
  })

  test('🔴 第二次相同内容重发 ⇒ duplicate，不是又一次 accepted（ack 真话原则的 HTTP 层落地）', async () => {
    const runner = await registerRunner()
    const body = samplesBody()
    const first = await call('POST', '/v1/runners/me/telemetry/samples', { token: runner.runnerToken, body })
    const second = await call('POST', '/v1/runners/me/telemetry/samples', { token: runner.runnerToken, body })
    expect(first.json.results[0].outcome).toBe('accepted')
    expect(second.json.results[0].outcome).toBe('duplicate')
  })

  test('未知 definitionId ⇒ 该条 rejected（reason=unknown-definition），不是 500、不是被吞掉', async () => {
    const runner = await registerRunner()
    const { status, json } = await call('POST', '/v1/runners/me/telemetry/samples', {
      token: runner.runnerToken,
      body: samplesBody({
        samples: [
          {
            instanceId: 'host-disk',
            definitionId: 'disk.free_ratio', // 从未注册过的信号
            definitionRevision: 1,
            collectorEpoch: 'epoch-a',
            sampleSeq: 1,
            ageMs: 100,
            windowMs: 10_000,
            aggregation: 'single_fresh',
            scope: 'execution-host',
            status: 'ok',
            value: 0.9,
          },
        ],
      }),
    })
    expect(status).toBe(200) // 整批请求仍然成功——拒绝的是这一条样本，不是整个 HTTP 请求
    expect(json.results[0].outcome).toBe('rejected')
    expect(json.results[0].reason).toBe('unknown-definition')
  })

  test('🔴 epoch 不等于 runner 当前 epoch（更旧或更新）⇒ 整个请求被拒绝，不是部分接受', async () => {
    // 32 号 §341：只接受【当前】epoch，双向都拒绝——遥测不能借它推进控制面对 epoch 的认知。
    const runner = await registerRunner()
    const stale = await call('POST', '/v1/runners/me/telemetry/samples', {
      token: runner.runnerToken,
      body: samplesBody({ epoch: REGISTERED_EPOCH - 1 < 0 ? 999 : REGISTERED_EPOCH - 1 }),
    })
    expect(stale.status).not.toBe(200)
    expect(stale.json.code).toBe('STALE_RUNNER_EPOCH')

    const future = await call('POST', '/v1/runners/me/telemetry/samples', {
      token: runner.runnerToken,
      body: samplesBody({ epoch: REGISTERED_EPOCH + 1 }),
    })
    expect(future.status).not.toBe(200)
    expect(future.json.code).toBe('STALE_RUNNER_EPOCH')
  })

  test('缺 Authorization ⇒ 401，不是 500', async () => {
    const { status, json } = await call('POST', '/v1/runners/me/telemetry/samples', { body: samplesBody() })
    expect(status).toBe(401)
    expect(json.code).toBe('BAD_TOKEN')
  })

  test('body 不符合 schema（如 samples 里缺必填字段）⇒ 400 INVALID_BODY，不是 500', async () => {
    const runner = await registerRunner()
    const { status, json } = await call('POST', '/v1/runners/me/telemetry/samples', {
      token: runner.runnerToken,
      body: samplesBody({ samples: [{ instanceId: 'host-cpu' /* 缺其余必填字段 */ }] }),
    })
    expect(status).toBe(400)
    expect(json.code).toBe('INVALID_BODY')
  })

  test('GET /me/telemetry/plan 与 POST /me/telemetry/samples 的 revision 算法一致（desiredCollectionRevision 与 plan 的 revision 相同）', async () => {
    // 两个端点必须从同一份 CURRENT_PLAN_INSTANCES 派生 revision，否则 plan-not-applied
    // 判据（比较两者是否相等）在当前"计划恒为空"这个阶段也会恒判"未生效"。
    const runner = await registerRunner()
    const plan = await call('GET', '/v1/runners/me/telemetry/plan', { token: runner.runnerToken })
    const samples = await call('POST', '/v1/runners/me/telemetry/samples', {
      token: runner.runnerToken,
      body: samplesBody({ collectionRevision: plan.json.revision }),
    })
    expect(samples.json.desiredCollectionRevision).toBe(plan.json.revision)
  })
})

// ─────────────────────────────────────────────
// T5 复核 J-2（team-lead 2026-09-10 裁决，方案 a）：`ageMs` 过旧的防线主体在 runner 侧
// （`SampleBuffer::prune_too_old`，见 Rust 侧测试），一个遵守协议的 runner 永远不会把过旧
// 样本发到这里。这条测试锁的是**已知且接受的最后防线行为**：wire schema 的 `.max()`
// 原样保留，万一有非遵守协议的 runner 发来过旧样本，会是整批 400（不是逐条拒绝）——
// 这不是本批要修的缺陷，是记录下来的权衡（见 `schema/telemetry.ts` 里
// `MAX_TELEMETRY_AGE_MS` 的完整文档）。
//
// 🔴 这条防线真的触发时的症状，排查的人必须知道（team-lead 2026-09-10 要求补充）：
// **不是**"某条样本被拒"（那是 rejected+reason 的形态，这里根本走不到那一步）——是
// **整批 400，那台 runner 的上报通道直接卡住**：runner 侧 `main.rs` 收到非 2xx 走
// `Err` 分支，不调用 `remove_front`，这批样本原样留在本地缓冲里，下一轮上报周期原样
// 重发同一批（还是那条过旧样本在，还是 400）——manager 侧看到的是"这台 runner 的遥测
// 上报一直失败"，不是"偶尔有一条数据不合格"。⚠️ 这两种症状指向完全不同的排查方向：
// 前者会让人去查网络/manager 可用性，后者才会让人想到"检查一下这批里有没有畸形样本"——
// 不写清楚，下一个人大概率会先去查网络，查很久才会想到回头看这条早就记录过的权衡。
// ─────────────────────────────────────────────
describe('ageMs 过旧（wire schema 最后防线，T5 复核 J-2 方案 a）', () => {
  test('批次里有一条 ageMs 越界 ⇒ 整批 400——这是已知且接受的行为，不是缺陷（真正的防线在 runner 侧本地丢弃）', async () => {
    const runner = await registerRunner()
    const { status, json } = await call('POST', '/v1/runners/me/telemetry/samples', {
      token: runner.runnerToken,
      body: samplesBody({
        samples: [
          {
            instanceId: 'host-cpu-old',
            definitionId: 'cpu.busy_ratio',
            definitionRevision: 1,
            collectorEpoch: 'epoch-a',
            sampleSeq: 1,
            ageMs: 3_600_001, // 严格超过 MAX_TELEMETRY_AGE_MS（3_600_000）
            windowMs: 10_000,
            aggregation: 'delta-ratio',
            scope: 'execution-host',
            status: 'ok',
            value: 0.5,
          },
        ],
      }),
    })
    expect(status).toBe(400)
    expect(json.code).toBe('INVALID_BODY')
  })
})

// ─────────────────────────────────────────────
// 「让计划第一次非空」落地后：常量守卫**不删**，改守一个新的不变式（team-lead 2026-09-10
// 裁决——原先那条 `toHaveLength(0)` 会红，是设计好的闭环，标志着计划第一次真正非空；
// 不能删掉这个守卫，要换成一条新的、在非空状态下仍然有意义的检查）。
//
// 新守卫：`CURRENT_PLAN_INSTANCES` 里每一条的 (definitionId, definitionRevision) 都必须是
// `telemetry-registry.ts` 认识的组合。这条防的是"manager 自己下发的计划，引用了自己都不
// 认识的信号"——如果真的写错，后果是这台 runner 上报回来的每条对应样本都会静默落进
// rejected/unknown-definition，且没有任何东西会主动报警（那正是 POST 处理器里
// `findDefinition` 失败时的分支，见文件头）。
// ─────────────────────────────────────────────
describe('CURRENT_PLAN_INSTANCES 常量守卫（让计划第一次非空）', () => {
  test('计划非空，且每条实例的 (definitionId, definitionRevision) 都是 registry 认识的组合', () => {
    // 顺带钉住"非空"本身——避免这条测试在计划被意外清空回 [] 后，因为循环体一次都不执行
    // 而看起来仍然通过（空数组的 for..of 什么都不检查，是一种会安静通过的退化）。
    expect(CURRENT_PLAN_INSTANCES.length).toBeGreaterThan(0)
    for (const instance of CURRENT_PLAN_INSTANCES) {
      expect(
        findDefinition(instance.definitionId, instance.definitionRevision),
        `${instance.instanceId} 引用的 ${instance.definitionId}@${instance.definitionRevision} 在 telemetry-registry.ts 里不存在——manager 自己下发的计划不能引用自己都不认识的信号`,
      ).toBeDefined()
    }
  })

  test('反证：上面那条检查真的有判别力，不是摆设——手动构造一个 registry 不认识的组合，findDefinition 必须查不到', () => {
    // 不等某天真的手滑写错才发现"检查测不出来"；直接验证检查逻辑本身的判别力。
    expect(findDefinition('cpu.does_not_exist', 1)).toBeUndefined()
    expect(findDefinition('cpu.busy_ratio', 999)).toBeUndefined() // definitionId 存在，但 revision 对不上——同样必须查不到
  })
})

// ─────────────────────────────────────────────
// 前提⑥的落地：`wasDefinitionEverPlanned`。这不是在测试一个已知会一直正确的琐碎函数——
// 它要能正确区分"从未下发过"的三种子情形：曾在计划里出现过的、registry 认识但从未进过
// 计划的（如 memory.pressure_level，见该 definitionId 未被列进 CURRENT_PLAN_INSTANCES 的
// 理由注释）、以及 registry 根本不认识的。三种情形对上层调用者的意义不同，混同任何一对都
// 会让"信号缺失"这一判断的前提失真。
// ─────────────────────────────────────────────
describe('wasDefinitionEverPlanned（前提⑥落地）', () => {
  test('CURRENT_PLAN_INSTANCES 里真实出现过的 definitionId ⇒ true', () => {
    expect(wasDefinitionEverPlanned('cpu.busy_ratio')).toBe(true)
    expect(wasDefinitionEverPlanned('memory.available_ratio')).toBe(true)
    expect(wasDefinitionEverPlanned('system.logical_cores')).toBe(true)
    expect(wasDefinitionEverPlanned('system.total_memory_bytes')).toBe(true)
  })

  test('静态 facts definition 已纳入计划，因此缺样本不能显示为 not-planned', () => {
    expect(wasDefinitionEverPlanned('system.logical_cores')).toBe(true)
    expect(wasDefinitionEverPlanned('system.total_memory_bytes')).toBe(true)
  })

  test('registry 认识、但从未进过计划的 definitionId ⇒ false（这正是"沉默成立"要区分的那一半）', () => {
    // memory.pressure_level 是 macOS 专属定义，本次改动故意没有把它列进 CURRENT_PLAN_INSTANCES
    // （原因见该常量旁的注释：本地集成环境是 Linux，填了也验证不到）。这里如实返回 false，
    // 不能因为它"registry 里有"就被误判成"曾经下发过"。
    expect(wasDefinitionEverPlanned('memory.pressure_level')).toBe(false)
  })

  test('registry 完全不认识的 definitionId ⇒ false（不能因为"查不到"就默认 true）', () => {
    expect(wasDefinitionEverPlanned('gpu.utilization')).toBe(false)
  })
})
