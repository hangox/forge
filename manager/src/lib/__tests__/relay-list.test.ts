// manager/src/lib/__tests__/relay-list.test.ts
//
// docs/manager/08 方案①c：relay 别名分组展开（expandRelayAliases）与管理面写约束
// （assertRelayGroupConfiguration）的反证测试。按"更笨的实现也能通过"这条判据设计
// （CLAUDE.md §㊸）：每条用例都刻意放一个"看起来相关但不该被牵连"的对照项——不相关的
// relay C、name 相同但 group 不同、已软删的组内成员——防住"把所有 active relay 全展开"
// "把 name 相同当成同组"这类更简单却错误的实现。

import { afterEach, beforeEach, describe, expect, test } from 'vitest'
import type Database from 'better-sqlite3'
import { closeDb, openDb, type Db } from '../../db/client.ts'
import { relays as relaysTable, runners as runnersTable } from '../../db/schema.ts'
import { ApiError } from '../errors.ts'
import { assertRelayGroupConfiguration, expandRelayAliases, RelayGroupTooLargeError } from '../relay-list.ts'
import { now } from '../time.ts'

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

function insertRelay(
  id: string,
  url: string,
  groupKey: string | null = null,
  opts: { removedAt?: number | null; name?: string | null } = {},
) {
  db.insert(relaysTable)
    .values({ id, url, addedAt: now(), addedBy: 'test', groupKey, removedAt: opts.removedAt ?? null, name: opts.name ?? null })
    .run()
}

function insertRunnerWithRelayUrls(id: string, relayUrls: string[]) {
  db.insert(runnersTable)
    .values({
      id,
      name: id,
      hostname: 'h',
      httpUrl: 'http://127.0.0.1:7979',
      workspaceRoot: '/srv/forge',
      createdAt: now(),
      irohEndpointAddr: {
        endpointId: 'e'.repeat(64),
        relayUrls,
        directAddresses: [],
        dataPlaneVersions: [1],
        updatedAt: now(),
      },
    })
    .run()
}

function codeOf(fn: () => unknown): string {
  try {
    fn()
  } catch (e) {
    return (e as ApiError).code
  }
  throw new Error('expected expandRelayAliases to throw')
}

// 【注意】expandRelayAliases 对"原始上报 URL"故意不做规范化改写——结果里保留 runner
// 上报时的原始写法（见函数注释"调用方必须把返回值当新对象用……保留第一次出现的那份"）。
// 这里测试组语义时统一把 reportedUrls 也写成带尾斜杠的规范化形式，跟 DB 里存的
// normalizeRelayUrl 输出对齐，避免"原始写法 vs 规范化写法"这个独立维度（已由下面
// 「原始 URL 保留写法」那条单独测过）掺进分组语义的断言里。
describe('expandRelayAliases', () => {
  test('有 group：A/B 同组，另有不相关的 C；runner 上报 [A] → 精确展开为 [A,B]，不含 C', () => {
    insertRelay('rel_a', 'https://a.example.com/', 'g1')
    insertRelay('rel_b', 'https://b.example.com/', 'g1')
    insertRelay('rel_c', 'https://c.example.com/', null) // 不相关，"全量展开"的错误实现会把它带进来
    const out = expandRelayAliases(db, ['https://a.example.com/'], 'run_x')
    expect([...out].sort()).toEqual(['https://a.example.com/', 'https://b.example.com/'])
  })

  test('无 group：A/B 都是 groupKey=null，runner 上报 [A] → 仍只有 A（NULL 不构成"同一个大组"）', () => {
    insertRelay('rel_a', 'https://a.example.com/', null)
    insertRelay('rel_b', 'https://b.example.com/', null)
    const out = expandRelayAliases(db, ['https://a.example.com/'], 'run_x')
    expect(out).toEqual(['https://a.example.com/'])
  })

  test('同 name 不同 group：name 字段不能兼职当分组 key', () => {
    insertRelay('rel_a', 'https://a.example.com/', null, { name: 'same-name' })
    insertRelay('rel_b', 'https://b.example.com/', 'g-other', { name: 'same-name' })
    const out = expandRelayAliases(db, ['https://a.example.com/'], 'run_x')
    expect(out).toEqual(['https://a.example.com/'])
  })

  test('软删成员：A/B/C 同组，B 已软删，runner 上报 [A] → 展开为 [A,C]，不含已下线的 B', () => {
    insertRelay('rel_a', 'https://a.example.com/', 'g1')
    insertRelay('rel_b', 'https://b.example.com/', 'g1', { removedAt: now() })
    insertRelay('rel_c', 'https://c.example.com/', 'g1')
    const out = expandRelayAliases(db, ['https://a.example.com/'], 'run_x')
    expect([...out].sort()).toEqual(['https://a.example.com/', 'https://c.example.com/'])
  })

  test('多 group：runner 上报 [A1,B1]，两组各 4 条 → 结果精确 8 条，两组成员都在', () => {
    for (let i = 0; i < 4; i++) insertRelay(`rel_a${i}`, `https://a${i}.example.com/`, 'ga')
    for (let i = 0; i < 4; i++) insertRelay(`rel_b${i}`, `https://b${i}.example.com/`, 'gb')
    const out = expandRelayAliases(db, ['https://a0.example.com/', 'https://b0.example.com/'], 'run_x')
    expect(out).toHaveLength(8)
    for (let i = 0; i < 4; i++) {
      expect(out).toContain(`https://a${i}.example.com/`)
      expect(out).toContain(`https://b${i}.example.com/`)
    }
  })

  test('正好 8 条：展开成功，不拒绝', () => {
    for (let i = 0; i < 8; i++) insertRelay(`rel_${i}`, `https://r${i}.example.com/`, 'g1')
    const out = expandRelayAliases(db, ['https://r0.example.com/'], 'run_x')
    expect(out).toHaveLength(8)
  })

  test('第 9 条：展开后超限，读路径 fail-closed 抛 RUNNER_ENDPOINT_RELAY_LIMIT_EXCEEDED，不隐式截断成 8 条', () => {
    for (let i = 0; i < 9; i++) insertRelay(`rel_${i}`, `https://r${i}.example.com/`, 'g1')
    expect(codeOf(() => expandRelayAliases(db, ['https://r0.example.com/'], 'run_x'))).toBe(
      'RUNNER_ENDPOINT_RELAY_LIMIT_EXCEEDED',
    )
  })

  test('原始 URL 保留写法：即使不在 active 表/无分组也原样保留（不改写成规范化形式），展开只做新增不做删除', () => {
    const out = expandRelayAliases(db, ['https://unknown.example.com'], 'run_x')
    expect(out).toEqual(['https://unknown.example.com'])
  })
})

describe('assertRelayGroupConfiguration（管理面写约束，routes/api-relays.ts 在事务内调用）', () => {
  test('单组自身超限（9 条 active）→ 抛 RelayGroupTooLargeError', () => {
    for (let i = 0; i < 9; i++) insertRelay(`rel_${i}`, `https://r${i}.example.com/`, 'g1')
    expect(() => assertRelayGroupConfiguration(db)).toThrowError(RelayGroupTooLargeError)
  })

  // 🔴 防住"只检查每个 group 自身大小"这个更笨的实现：两组各 5 条，任何单组都没超 8，
  // 但某台 runner 的原始上报同时命中两组，union 展开会有 10 条——必须也被拒绝。
  test('单组各自没超，但某台 runner 上报命中两个组、union 超限 → 抛 RelayGroupTooLargeError', () => {
    for (let i = 0; i < 5; i++) insertRelay(`rel_a${i}`, `https://a${i}.example.com/`, 'ga')
    for (let i = 0; i < 5; i++) insertRelay(`rel_b${i}`, `https://b${i}.example.com/`, 'gb')
    insertRunnerWithRelayUrls('run_union', ['https://a0.example.com', 'https://b0.example.com'])
    expect(() => assertRelayGroupConfiguration(db)).toThrowError(RelayGroupTooLargeError)
  })

  test('没有任何超限时不抛', () => {
    insertRelay('rel_a', 'https://a.example.com/', 'g1')
    insertRelay('rel_b', 'https://b.example.com/', 'g1')
    insertRunnerWithRelayUrls('run_ok', ['https://a.example.com'])
    expect(() => assertRelayGroupConfiguration(db)).not.toThrow()
  })

  test('runner 未上报任何 relay（relayUrls 为空/irohEndpointAddr 为 null）不参与 union 校验', () => {
    for (let i = 0; i < 9; i++) insertRelay(`rel_${i}`, `https://r${i}.example.com/`, 'g1')
    // 这台 runner 没有上报过任何地址——不应该因为它而额外报错（组自身超限那条判据已经够了，
    // 这里确认"没上报"分支被正确跳过，不会因为读 null 字段抛出无关的运行时异常）。
    db.insert(runnersTable)
      .values({ id: 'run_no_report', name: 'run_no_report', hostname: 'h', httpUrl: 'http://127.0.0.1:7979', workspaceRoot: '/srv/forge', createdAt: now() })
      .run()
    expect(() => assertRelayGroupConfiguration(db)).toThrowError(RelayGroupTooLargeError) // 组①本身超限
  })
})
