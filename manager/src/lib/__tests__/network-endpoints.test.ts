// manager/src/lib/__tests__/network-endpoints.test.ts
//
// D 档 T09：requireFreshRunnerEndpoint 的反证测试（13-02 §4.4）。这是 workspace/job capability
// 签发前最后一道「runner Endpoint 新鲜度 + optional capability 观测」闸门，四个拒绝分支各测一条：
//   - 未绑定 / revoked / descriptor null → ENDPOINT_NOT_BOUND；
//   - 地址过期 → RUNNER_ENDPOINT_STALE（503 retryable，等重报地址）；
//   - 没声明 iroh-data-v1 → RUNNER_CAPABILITY_UNAVAILABLE；
//   - 声明了但 digest 不符 → RUNNER_CAPABILITY_INCOMPATIBLE。
// 通过分支返回 runner 上报的 EndpointDescriptor 原文。

import { eq } from 'drizzle-orm'
import { afterEach, beforeEach, describe, expect, test } from 'vitest'
import type Database from 'better-sqlite3'
import { closeDb, openDb, type Db } from '../../db/client.ts'
import { relays as relaysTable, runners } from '../../db/schema.ts'
import { ApiError } from '../errors.ts'
import { requireFreshRunnerEndpoint } from '../network-endpoints.ts'
import { MANAGER_CONTROL_PROTOCOL } from '../protocol.ts'
import { now } from '../time.ts'

const ENDPOINT_ID = 'a'.repeat(64)
const IROH_DIGEST = (MANAGER_CONTROL_PROTOCOL.optionalCapabilities as Record<string, { digest: string }>)[
  'iroh-data-v1'
]!.digest

let sqlite: Database.Database
let db: Db

beforeEach(() => {
  const opened = openDb(':memory:')
  sqlite = opened.sqlite
  db = opened.db
})

afterEach(() => {
  closeDb(sqlite)
})

/** 插一个已绑定、已上报地址、已声明 iroh-data-v1 且 digest 匹配的「全绿」runner，再按需覆盖。 */
function insertHealthyRunner(overrides: Record<string, unknown> = {}) {
  const t = now()
  const descriptor = {
    endpointId: ENDPOINT_ID,
    relayUrls: ['https://relay-a.example.com'],
    directAddresses: ['192.168.1.5:3340'],
    dataPlaneVersions: [1],
    updatedAt: t,
  }
  db.insert(runners)
    .values({
      id: 'run_1',
      name: 'r1',
      hostname: 'h',
      httpUrl: 'http://127.0.0.1:7979',
      workspaceRoot: '/srv/forge',
      createdAt: t,
      irohEndpointId: ENDPOINT_ID,
      irohEndpointBoundAt: t,
      irohEndpointRevokedAt: null,
      irohEndpointAddr: descriptor,
      irohEndpointUpdatedAt: t,
      runnerCapabilities: ['iroh-data-v1'],
      capabilityDigests: { 'iroh-data-v1': IROH_DIGEST },
      ...overrides,
    })
    .run()
}

function codeOf(fn: () => unknown): string {
  try {
    fn()
  } catch (e) {
    return (e as ApiError).code
  }
  throw new Error('expected requireFreshRunnerEndpoint to throw')
}

describe('requireFreshRunnerEndpoint', () => {
  test('全绿：返回 runner 上报的 EndpointDescriptor 原文', () => {
    insertHealthyRunner()
    const t = now()
    const descriptor = requireFreshRunnerEndpoint(db, 'run_1', t, 120 * 1000)
    expect(descriptor.endpointId).toBe(ENDPOINT_ID)
    expect(descriptor.relayUrls).toEqual(['https://relay-a.example.com'])
  })

  test('地址过期（t - updatedAt > ttl）→ RUNNER_ENDPOINT_STALE', () => {
    insertHealthyRunner()
    // 把 updatedAt 拨到 10 分钟前，TTL 只有 120s。
    const t = now()
    db.update(runners).set({ irohEndpointUpdatedAt: t - 10 * 60 * 1000 }).run()
    expect(codeOf(() => requireFreshRunnerEndpoint(db, 'run_1', t, 120 * 1000))).toBe('RUNNER_ENDPOINT_STALE')
  })

  test('未声明 iroh-data-v1 → RUNNER_CAPABILITY_UNAVAILABLE', () => {
    insertHealthyRunner({ runnerCapabilities: [], capabilityDigests: {} })
    expect(codeOf(() => requireFreshRunnerEndpoint(db, 'run_1', now(), 120 * 1000))).toBe(
      'RUNNER_CAPABILITY_UNAVAILABLE',
    )
  })

  test('声明了 iroh-data-v1 但 digest 与 Manager 不符 → RUNNER_CAPABILITY_INCOMPATIBLE', () => {
    insertHealthyRunner({ capabilityDigests: { 'iroh-data-v1': 'sha256:known-but-wrong' } })
    expect(codeOf(() => requireFreshRunnerEndpoint(db, 'run_1', now(), 120 * 1000))).toBe(
      'RUNNER_CAPABILITY_INCOMPATIBLE',
    )
  })

  test('descriptor 为 null（绑了但没上报地址）→ ENDPOINT_NOT_BOUND', () => {
    insertHealthyRunner({ irohEndpointAddr: null })
    expect(codeOf(() => requireFreshRunnerEndpoint(db, 'run_1', now(), 120 * 1000))).toBe('ENDPOINT_NOT_BOUND')
  })

  test('已撤销（irohEndpointRevokedAt 非空）→ ENDPOINT_NOT_BOUND', () => {
    insertHealthyRunner({ irohEndpointRevokedAt: now() })
    expect(codeOf(() => requireFreshRunnerEndpoint(db, 'run_1', now(), 120 * 1000))).toBe('ENDPOINT_NOT_BOUND')
  })
})

// docs/manager/08 方案①c：别名分组展开只发生在 requireFreshRunnerEndpoint 的返回值里，
// 纯逻辑（分组语义本身、8 条上限、写路径约束）由 lib/__tests__/relay-list.test.ts 覆盖；
// 这里只测"接线是否正确"——DB 原始事实不被污染、bypass 写路径校验时读路径仍 fail-closed。
describe('requireFreshRunnerEndpoint 的别名分组展开（docs/manager/08 方案①c）', () => {
  test('runner 上报 [A]，A/B 同组 → 返回值展开为 [A,B]，但 DB 里 runners.irohEndpointAddr 仍是原始 [A]（不回写）', () => {
    insertHealthyRunner() // relayUrls: ['https://relay-a.example.com']
    db.insert(relaysTable)
      .values({ id: 'rel_a', url: 'https://relay-a.example.com/', addedAt: now(), addedBy: 'test', groupKey: 'g1' })
      .run()
    db.insert(relaysTable)
      .values({ id: 'rel_b', url: 'https://relay-b.example.com/', addedAt: now(), addedBy: 'test', groupKey: 'g1' })
      .run()

    const t = now()
    const descriptor = requireFreshRunnerEndpoint(db, 'run_1', t, 120 * 1000)
    expect([...descriptor.relayUrls].sort()).toEqual(['https://relay-a.example.com', 'https://relay-b.example.com/'])

    // 🔴 DB 不回写：再查一次 runners 表，原始事实必须原封不动。
    const row = db.select().from(runners).where(eq(runners.id, 'run_1')).get()
    expect(row?.irohEndpointAddr?.relayUrls).toEqual(['https://relay-a.example.com'])
  })

  test('直接改库绕过管理面写约束：某个 group 被塞进 9 条 active URL，读路径仍 fail-closed 拒绝，不隐式截断成 8 条', () => {
    insertHealthyRunner()
    for (let i = 0; i < 9; i++) {
      db.insert(relaysTable)
        .values({ id: `rel_${i}`, url: `https://relay-${i}.example.com/`, addedAt: now(), addedBy: 'test', groupKey: 'overflow' })
        .run()
    }
    // runner 上报的地址命中这个（本该被管理面拒绝、但这里直接绕过写路径插入的）超限组。
    db.update(runners)
      .set({
        irohEndpointAddr: {
          endpointId: ENDPOINT_ID,
          relayUrls: ['https://relay-0.example.com'],
          directAddresses: [],
          dataPlaneVersions: [1],
          updatedAt: now(),
        },
      })
      .where(eq(runners.id, 'run_1'))
      .run()

    expect(codeOf(() => requireFreshRunnerEndpoint(db, 'run_1', now(), 120 * 1000))).toBe(
      'RUNNER_ENDPOINT_RELAY_LIMIT_EXCEEDED',
    )
  })
})
