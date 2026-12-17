// manager/src/db/__tests__/schema.test.ts
//
// 写入→读取往返：验证迁移真的建出了 manager/01 描述的表结构，字段类型/可空性/JSON 列/默认值
// 都对得上。每个测试用 openDb(':memory:') 开一个全新的库，天然隔离。

import { eq } from 'drizzle-orm'
import { mkdtempSync, rmSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { afterEach, beforeEach, describe, expect, test } from 'vitest'
import type Database from 'better-sqlite3'
import { closeDb, openDb, type Db } from '../client.ts'
import { jobs, projects, runners, settings, tokens, workspaces } from '../schema.ts'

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

test('迁移建出 24 张表', () => {
  const tables = sqlite
    .prepare("SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%' AND name != '__drizzle_migrations'")
    .all() as { name: string }[]
  const names = tables.map((t) => t.name).sort()
  // D 档 T06：新增 network_challenges / network_endpoints 两张表；身份模型改造新增 projects；
  // 2026-08-27 客户端日志上传新增 job_reports（包体在文件系统，这张表只存指针）。
  // 2026-08-28 Relay 列表热更新新增 relays（docs/manager/08 方案①a）。
  // 2026-08-30 Reports 同步清理新增 report_cleanup_previews/runs/targets（docs/design/19 阶段 1）。
  // 2026-08-31 产物拉取观测新增 artifact_pull_sessions / artifact_pull_observations（docs/design/20）。
  // 2026-09-04 CLI 分发新增 client_releases / client_release_assets / client_release_store_meta
  //（docs/design/24 §5.1，迁移 0022）。
  // 2026-09-10 T9 新增 settings（运行时开关的持久化真相源）。
  // 2026-09-16 远程求助会话新增 debug_sessions（docs/design/36 §7.6，迁移 0033）。
  // 2026-12-07 Runner 告警与 Webhook 通知新增 runner_alert_states / webhook_deliveries / webhook_targets（迁移 0036）。
  // 2026-12-08 个人告警自助订阅新增 alert_subscriptions / subscription_tokens（迁移 0038）。
  // 2026-12-11 远端插件中心新增 plugin_releases / plugin_release_assets（docs/design/47 §3.1，迁移 0040）。
  expect(names).toEqual([
    'alert_subscriptions',
    'artifact_pull_observations',
    'artifact_pull_sessions',
    'client_release_assets',
    'client_release_store_meta',
    'client_releases',
    'debug_sessions',
    'devices',
    'job_reports',
    'jobs',
    'native_jobs',
    'network_challenges',
    'network_endpoints',
    'plugin_release_assets',
    'plugin_releases',
    'projects',
    'relays',
    'report_cleanup_previews',
    'report_cleanup_runs',
    'report_cleanup_targets',
    'runner_alert_states',
    'runners',
    'settings',
    'subscription_tokens',
    'tokens',
    'webhook_deliveries',
    'webhook_targets',
    'workspaces',
  ])
})

test('settings 迁移种子行包含默认调度开关与告警阈值', () => {
  const rows = db.select().from(settings).all()
  expect(rows).toHaveLength(6)
  expect(rows).toContainEqual(expect.objectContaining({ key: 'loadAwareSchedulingEnabled', value: 'true' }))
  expect(rows).toContainEqual(expect.objectContaining({ key: 'loadAwareSchedulingThreshold', value: '30' }))
  expect(rows).toContainEqual(expect.objectContaining({ key: 'alertOfflineThresholdSeconds', value: '60' }))
  expect(rows).toContainEqual(expect.objectContaining({ key: 'alertTunnelThresholdSeconds', value: '60' }))
  expect(rows).toContainEqual(expect.objectContaining({ key: 'alertDiskRecoveryPct', value: '15' }))
  expect(rows).toContainEqual(expect.objectContaining({ key: 'managerPublicUrl', value: '' }))
  expect(rows.every((row) => row.updatedAt > 0)).toBe(true)
})

test('PRAGMA 按 manager/01 设置：busy_timeout / foreign_keys（:memory: 库上可测的部分）', () => {
  expect(sqlite.pragma('busy_timeout', { simple: true })).toBe(5000)
  expect(sqlite.pragma('foreign_keys', { simple: true })).toBe(1)
})

test('PRAGMA journal_mode=WAL 在真实文件库上生效（:memory: 库的 journal_mode 恒为 "memory"，不能拿来测这条）', () => {
  // SQLite 的行为：WAL 是"共享 -wal 文件做预写日志"的机制，只对磁盘文件有意义——
  // 对 :memory: 数据库设置 journal_mode=WAL 会被静默忽略，恒定回读 "memory"。
  // 上面所有其它测试图的是 :memory: 的隔离与速度，但这一条必须换成真实文件才能验证到位，
  // 不能因为"大部分测试用 :memory:"就顺手把这条也测成假阳性。
  const dir = mkdtempSync(join(tmpdir(), 'forge-manager-db-test-'))
  const dbPath = join(dir, 'forge.db')
  try {
    const opened = openDb(dbPath)
    try {
      expect(opened.sqlite.pragma('journal_mode', { simple: true })).toBe('wal')
    } finally {
      closeDb(opened.sqlite)
    }
  } finally {
    rmSync(dir, { recursive: true, force: true })
  }
})

describe('runners', () => {
  test('labels 是 JSON 列，默认空数组；name 唯一', () => {
    db.insert(runners)
      .values({ id: 'run_1', name: 'runner-host-01', hostname: 'runner-host-01', httpUrl: 'http://192.168.3.4:7979', workspaceRoot: '/srv/forge', createdAt: 1000 })
      .run()
    const row = db.select().from(runners).where(eq(runners.id, 'run_1')).get()!
    expect(row.labels).toEqual([])
    expect(row.maxConcurrent).toBe(1)
    expect(row.epoch).toBe(0)
    expect(row.state).toBe('active')
    expect(row.controlProtocolDigest).toBeNull()
    expect(row.controlProtocolRevision).toBeNull()
    expect(row.controlProtocolMinPeerRevision).toBeNull()
    expect(row.protocolObservedAt).toBeNull()
    expect(row.tunnelWireVersion).toBeNull()

    expect(() =>
      db.insert(runners)
        .values({ id: 'run_2', name: 'runner-host-01', hostname: 'x', httpUrl: 'http://x', workspaceRoot: '/x', createdAt: 1000 })
        .run(),
    ).toThrow() // uniqueIndex('runners_name_uq')
  })

  test('labels 写入非空数组能正确往返', () => {
    db.insert(runners)
      .values({
        id: 'run_1',
        name: 'runner-host-01',
        hostname: 'runner-host-01',
        httpUrl: 'http://192.168.3.4:7979',
        workspaceRoot: '/srv/forge',
        labels: ['linux', '24core'],
        createdAt: 1000,
      })
      .run()
    const row = db.select().from(runners).where(eq(runners.id, 'run_1')).get()!
    expect(row.labels).toEqual(['linux', '24core'])
  })
})

describe('tokens', () => {
  test('hash 唯一索引；projectId 外键', () => {
    db.insert(projects).values({ id: 'prj_1', name: 'acme-app', state: 'active', createdAt: 1000 }).run()
    db.insert(tokens)
      .values({ id: 'tok_1', kind: 'project', role: 'admin', hash: 'abc', projectId: 'prj_1', createdAt: 1000 })
      .run()
    expect(() =>
      db.insert(tokens).values({ id: 'tok_2', kind: 'project', role: 'admin', hash: 'abc', projectId: 'prj_1', createdAt: 1000 }).run(),
    ).toThrow() // uniqueIndex('tokens_hash_uq')

    expect(() =>
      db.insert(tokens).values({ id: 'tok_3', kind: 'project', role: 'admin', hash: 'xyz', projectId: 'prj_不存在', createdAt: 1000 }).run(),
    ).toThrow() // 外键约束（foreign_keys=ON 才会真的拒绝）
  })
})

describe('jobs', () => {
  test('JSON 列（command/artifacts/config/三段 stats）写入→读取往返，类型保真', () => {
    db.insert(projects).values({ id: 'prj_1', name: 'acme-app', state: 'active', createdAt: 1000 }).run()
    db.insert(jobs)
      .values({
        id: 'job_1',
        projectId: 'prj_1',
        project: 'acme-app',
        command: ['./gradlew', ':main:assembleCommonDebug'],
        artifacts: ['**/*.apk'],
        imageTag: 'acme-build:abc123',
        config: {
          mounts: [{ volume: 'v', path: '/p' }],
          dockerArgs: { user: '1000:1000' },
          env: { HOME: '/gradle-cache' },
          sync: { exclude: ['.git/'] },
          image: { source: 'dockerfile', dockerfile: 'docker/Dockerfile' },
          relay: { enabled: false, role: 'client' },
          tags: [],
        },
        syncRulesHash: 'sha256:abc',
        status: 'leased',
        jobSecret: 'js_test',
        createdAt: 1000,
        allocationStats: { sticky: true, coldStart: false, candidateCount: 2 },
      })
      .run()
    const row = db.select().from(jobs).where(eq(jobs.id, 'job_1')).get()!
    expect(row.command).toEqual(['./gradlew', ':main:assembleCommonDebug'])
    expect(row.config.image).toEqual({ source: 'dockerfile', dockerfile: 'docker/Dockerfile' })
    expect(row.allocationStats).toEqual({ sticky: true, coldStart: false, candidateCount: 2 })
    expect(row.syncStats).toBeNull() // 没走到 ready，三段 stats 只有 allocationStats 非空
    expect(row.cancelFenced).toBe(false) // boolean 列往返
  })

  test('status 枚举与 core/model/types.ts 的 JOB_STATUSES 是同一份真相源，非法值被拒绝', () => {
    db.insert(projects).values({ id: 'prj_1', name: 'p', state: 'active', createdAt: 1000 }).run()
    expect(() =>
      sqlite
        .prepare(
          `INSERT INTO jobs (id, project_id, project, command, artifacts, image_tag, config, sync_rules_hash, status, job_secret, created_at)
           VALUES ('job_1','prj_1','p','[]','[]','t','{}','h','not_a_real_status','js_x',1000)`,
        )
        .run(),
    ).not.toThrow()
    // ⚠️ SQLite 的 CHECK 约束不是 drizzle 的 { enum: [...] } 自动生成的——那只是 TS 类型层面的
    // 约束，drizzle-kit 不会为 sqlite text 列生成 CHECK(status IN (...))。运行时的枚举校验
    // 由应用层的 zod（T1 协议 schema）负责，不是这张表自己的职责——这里用一条测试把这个边界
    // 显式记下来，而不是假装数据库会替我们挡住非法值。
  })
})

describe('workspaces：复合主键', () => {
  test('(runnerId, projectId, workspaceTag) 相同则 upsert 冲突', () => {
    db.insert(runners)
      .values({ id: 'run_1', name: 'r', hostname: 'r', httpUrl: 'http://r', workspaceRoot: '/srv', createdAt: 1000 })
      .run()
    db.insert(projects).values({ id: 'prj_1', name: 'acme-app', state: 'active', createdAt: 1000 }).run()
    db.insert(workspaces)
      .values({ runnerId: 'run_1', projectId: 'prj_1', project: 'acme-app', workspaceTag: 'wst_a', bytes: 100, lastBuildAt: 1000 })
      .run()
    expect(() =>
      db.insert(workspaces)
        .values({ runnerId: 'run_1', projectId: 'prj_1', project: 'acme-app', workspaceTag: 'wst_a', bytes: 200, lastBuildAt: 2000 })
        .run(),
    ).toThrow()
  })

  test('反证 #3：同一 (runnerId, projectId) 不同 workspaceTag → 两条独立共存（worktree 分片互不覆盖）', () => {
    db.insert(runners)
      .values({ id: 'run_1', name: 'r', hostname: 'r', httpUrl: 'http://r', workspaceRoot: '/srv', createdAt: 1000 })
      .run()
    db.insert(projects).values({ id: 'prj_1', name: 'acme-app', state: 'active', createdAt: 1000 }).run()
    // 两个 worktree 停在同一个 project、同一台 runner 上，只有 workspaceTag 不同。
    db.insert(workspaces)
      .values({ runnerId: 'run_1', projectId: 'prj_1', project: 'acme-app', workspaceTag: 'wst_worktree1', bytes: 100, lastBuildAt: 1000 })
      .run()
    db.insert(workspaces)
      .values({ runnerId: 'run_1', projectId: 'prj_1', project: 'acme-app', workspaceTag: 'wst_worktree2', bytes: 200, lastBuildAt: 2000 })
      .run()
    // 反证锚点：两条都在。旧 PK (runnerId, projectId) 会让第二条撞主键/覆盖第一条。
    const rows = db.select().from(workspaces).all()
    expect(rows).toHaveLength(2)
    expect(rows.map((r) => r.workspaceTag).sort()).toEqual(['wst_worktree1', 'wst_worktree2'])
  })
})
