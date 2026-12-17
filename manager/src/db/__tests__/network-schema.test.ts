// manager/src/db/__tests__/network-schema.test.ts
//
// D 档 T06：network_endpoints / network_challenges 两张表的约束与结构（13-02 §2.1/§2.2）。
// 重点验证「Endpoint 全局唯一」与「一个实体仅一个 active Endpoint」是**数据库层强约束**，
// 不靠应用查询兜底——SQLite 无法用一张 unique index 跨 devices/runners 两表，所以单独一张
// networkEndpoints 注册表（endpointId 主键 + (entityKind, entityId) 唯一）。

import { eq } from 'drizzle-orm'
import { afterEach, beforeEach, describe, expect, test } from 'vitest'
import type Database from 'better-sqlite3'
import { closeDb, openDb, type Db } from '../client.ts'
import { networkChallenges, networkEndpoints, runners } from '../schema.ts'

let sqlite: Database.Database
let db: Db

beforeEach(() => {
  const opened = openDb(':memory:')
  sqlite = opened.sqlite
  db = opened.db
  // network_endpoints.runner_id 外键要求 runner 行存在（kind='runner' 的测试行引用 run_1）。
  db.insert(runners)
    .values({ id: 'run_1', name: 'r', hostname: 'r', httpUrl: 'http://r', workspaceRoot: '/srv', createdAt: 1 })
    .run()
})

afterEach(() => {
  closeDb(sqlite)
})

const ENDPOINT_ID = '0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef'

describe('network_endpoints：Endpoint 唯一性（13-02 §2.2）', () => {

  test('一个实体仅一个 active Endpoint：(entityKind, entityId) 唯一', () => {
    db.insert(networkEndpoints)
      .values({ endpointId: ENDPOINT_ID, kind: 'runner', runnerId: 'run_1', label: null, boundAt: 1 })
      .run()
    // 同一个实体（runner/run_1）再绑另一个 Endpoint——唯一索引冲突。
    const other = 'fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210'
    expect(() =>
      db
        .insert(networkEndpoints)
        .values({ endpointId: other, kind: 'runner', runnerId: 'run_1', label: null, boundAt: 2 })
        .run(),
    ).toThrow(/UNIQUE|unique/)
  })


  test('revokedAt 可空、可标记撤销', () => {
    // M1：kind 收窄为 runner 后 FK 要求 runnerId 存在——先造 runner 行
    db.insert(runners)
      .values({ id: 'run_schema_test', name: 'schema-test', hostname: 'h', httpUrl: 'http://127.0.0.1:1', workspaceRoot: '/srv', createdAt: 1 })
      .onConflictDoNothing()
      .run()
    db.insert(networkEndpoints)
      .values({ endpointId: ENDPOINT_ID, kind: 'runner', runnerId: 'run_schema_test', label: null, boundAt: 1 }) // M1：machine 已删
      .run()
    const row = db.select().from(networkEndpoints).where(eq(networkEndpoints.endpointId, ENDPOINT_ID)).get()!
    expect(row.revokedAt).toBeNull()
    db.update(networkEndpoints).set({ revokedAt: 123 }).where(eq(networkEndpoints.endpointId, ENDPOINT_ID)).run()
    const after = db.select().from(networkEndpoints).where(eq(networkEndpoints.endpointId, ENDPOINT_ID)).get()!
    expect(after.revokedAt).toBe(123)
  })
})

// 定稿 15 决策 A：devices 的 irohEndpoint 投影列已删除（project 不再拥有 Endpoint，Endpoint 属于
// machine/runner）。runner 的投影列（irohEndpointId/Addr/UpdatedAt）保留，见 runner-network 测试。

describe('network_challenges：challenge 结构与索引（13-02 §2.1）', () => {
  test('challenge 有 consumedAt 消费字段（可空）+ 实体索引', () => {
    // consumedAt 可空：未消费的 challenge 是 null，消费后写时间戳。
    db.insert(networkChallenges)
      .values({
        id: 'nch_test000001',
        entityKind: 'runner',
        entityId: 'run_1',
        nonce: 'AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8',
        expiresAt: 1000,
        createdAt: 0,
      })
      .run()
    const row = db
      .select()
      .from(networkChallenges)
      .where(eq(networkChallenges.id, 'nch_test000001'))
      .get()!
    expect(row.consumedAt).toBeNull()

    // 实体索引 network_challenges_entity_idx 存在（(entityKind, entityId, expiresAt)）。
    const indexes = sqlite.pragma(`index_list('network_challenges')`) as { name: string }[]
    expect(indexes.map((i) => i.name)).toContain('network_challenges_entity_idx')
  })

  test('challenge 消费后可写 consumedAt（幂等消费靠应用层事务，这里只验证字段可写）', () => {
    db.insert(networkChallenges)
      .values({
        id: 'nch_test000002',
        entityKind: 'runner',
        entityId: 'run_1',
        nonce: 'AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8',
        expiresAt: 1000,
        createdAt: 0,
      })
      .run()
    db.update(networkChallenges)
      .set({ consumedAt: 2000 })
      .where(eq(networkChallenges.id, 'nch_test000002'))
      .run()
    const row = db
      .select()
      .from(networkChallenges)
      .where(eq(networkChallenges.id, 'nch_test000002'))
      .get()!
    expect(row.consumedAt).toBe(2000)
  })
})
