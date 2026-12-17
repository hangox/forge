// manager/src/__tests__/perf-optimizations.test.ts
//
// 本轮性能优化（0039 索引迁移、byProjectForSubmit 裁剪加载、protocol 观测节流、
// SQL 聚合与去 N+1、TelemetrySampleStore 有界淘汰、JobEventBus 即时 SSE、失联超时维护）
// 的等价性与“能把实现弄坏”的反证测试集。

import BetterSqlite3 from 'better-sqlite3'
import type Database from 'better-sqlite3'
import { drizzle } from 'drizzle-orm/better-sqlite3'
import { migrate } from 'drizzle-orm/better-sqlite3/migrator'
import { cpSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { eq } from 'drizzle-orm'
import { afterEach, beforeEach, describe, expect, test, vi } from 'vitest'
import { createApp } from '../app.ts'
import { createReducer } from '../core/model/reducer.ts'
import { defaultPickRunner } from '../core/model/picker.ts'
import { closeDb, MIGRATIONS_FOLDER, openDb, type Db } from '../db/client.ts'
import { loadModelSlice, persistTransition } from '../db/model-bridge.ts'
import * as schema from '../db/schema.ts'
import { jobs as jobsTable, nativeJobs as nativeJobsTable, projects as projectsTable, runners as runnersTable, tokens as tokensTable, workspaces as workspacesTable } from '../db/schema.ts'
import type { Config } from '../lib/config.ts'
import { pickLruWorkspaces } from '../lib/heartbeat.ts'
import { WORKSPACE_MIN_AGE_MS } from '../lib/constants.ts'
import { observeRunnerProtocol } from '../lib/protocol.ts'
import { TelemetrySampleStore } from '../lib/telemetry-sample-store.ts'
import { hashToken } from '../lib/token.ts'
import { now } from '../lib/time.ts'
import type { JobConfig } from '../../schema/entities.ts'
import type { TelemetrySample } from '../../schema/telemetry.ts'

const BOOTSTRAP_KEY = 'test-bootstrap-key'
const BASE_NOW = 1_800_000_000_000

const SAMPLE_CONFIG: JobConfig = {
  mounts: [],
  dockerArgs: {},
  env: {},
  sync: { exclude: [] },
  image: { source: 'registry', image: 'img:latest' },
  relay: { enabled: false, role: 'client' },
  tags: ['linux'],
}

let sqlite: Database.Database
let db: Db
let tmpDirs: string[] = []

function makeTmpDir(prefix: string): string {
  const dir = mkdtempSync(join(tmpdir(), prefix))
  tmpDirs.push(dir)
  return dir
}

beforeEach(() => {
  const opened = openDb(':memory:')
  sqlite = opened.sqlite
  db = opened.db
})

afterEach(() => {
  closeDb(sqlite)
  vi.useRealTimers()
  for (const dir of tmpDirs) {
    rmSync(dir, { recursive: true, force: true })
  }
  tmpDirs = []
})

describe('0039 索引迁移：when 递增 A/B 反证与 EXPLAIN QUERY PLAN', () => {
  test('A/B 对照：when > 1796720400000 正常建出 3 个索引，when < 1796720400000 被 Drizzle 静默跳过', () => {
    // 准备一个仅迁移到 0038 的基础库目录
    const preDir = makeTmpDir('mig-pre-')
    cpSync(MIGRATIONS_FOLDER, preDir, { recursive: true })
    const preJournalPath = join(preDir, 'meta', '_journal.json')
    const preJournal = JSON.parse(readFileSync(preJournalPath, 'utf8')) as { entries: Array<{ idx: number; when: number; tag: string }> }
    preJournal.entries = preJournal.entries.filter((e) => e.idx <= 38)
    writeFileSync(preJournalPath, JSON.stringify(preJournal, null, 2))

    // A 组：从 0038 升级到真实 MIGRATIONS_FOLDER（when = 1796720500000 > 1796720400000）
    const dbA = new BetterSqlite3(':memory:')
    migrate(drizzle(dbA, { schema }), { migrationsFolder: preDir })
    migrate(drizzle(dbA, { schema }), { migrationsFolder: MIGRATIONS_FOLDER })
    const idxA = (dbA.prepare(`PRAGMA index_list('jobs')`).all() as Array<{ name: string }>).map((r) => r.name)
    expect(idxA).toContain('jobs_finished_status_idx')
    expect(idxA).toContain('jobs_runner_proj_tag_idx')
    expect(idxA).toContain('jobs_status_created_idx')
    dbA.close()

    // B 组（反证）：把 0039 的 when 改成小于 0038 的 1796720400000，模拟时间戳冲突导致迁移被静默跳过
    const badDir = makeTmpDir('mig-bad-')
    cpSync(MIGRATIONS_FOLDER, badDir, { recursive: true })
    const badJournalPath = join(badDir, 'meta', '_journal.json')
    const badJournal = JSON.parse(readFileSync(badJournalPath, 'utf8')) as { entries: Array<{ idx: number; when: number; tag: string }> }
    const entry39 = badJournal.entries.find((e) => e.idx === 39)!
    entry39.when = 1796720300000
    writeFileSync(badJournalPath, JSON.stringify(badJournal, null, 2))

    const dbB = new BetterSqlite3(':memory:')
    migrate(drizzle(dbB, { schema }), { migrationsFolder: preDir })
    migrate(drizzle(dbB, { schema }), { migrationsFolder: badDir })
    const idxB = (dbB.prepare(`PRAGMA index_list('jobs')`).all() as Array<{ name: string }>).map((r) => r.name)
    expect(idxB).not.toContain('jobs_finished_status_idx')
    expect(idxB).not.toContain('jobs_runner_proj_tag_idx')
    expect(idxB).not.toContain('jobs_status_created_idx')
    dbB.close()
  })

  test('SQLite PRAGMA 与 EXPLAIN QUERY PLAN：确认文件库 WAL+NORMAL 与新索引生效', () => {
    const dir = makeTmpDir('sqlite-pragma-')
    const fileDb = openDb(join(dir, 'forge.db'))
    try {
      expect(fileDb.sqlite.pragma('journal_mode', { simple: true })).toBe('wal')
      expect(fileDb.sqlite.pragma('synchronous', { simple: true })).toBe(1) // NORMAL
      expect(fileDb.sqlite.pragma('temp_store', { simple: true })).toBe(2) // MEMORY
      expect(fileDb.sqlite.pragma('cache_size', { simple: true })).toBe(-65536)

      const planDash = fileDb.sqlite
        .prepare(
          `EXPLAIN QUERY PLAN SELECT count(*) FROM jobs WHERE status IN ('succeeded', 'failed') AND finished_at >= 1000 AND hidden_at IS NULL`,
        )
        .all() as Array<{ detail: string }>
      expect(planDash.map((r) => r.detail).join(' ')).toContain('jobs_finished_status_idx')

      const planAlert = fileDb.sqlite
        .prepare(
          `EXPLAIN QUERY PLAN SELECT id FROM jobs WHERE runner_id = 'r1' AND project = 'p' AND workspace_tag = 'wt' AND hidden_at IS NULL AND status IN ('succeeded', 'failed', 'canceled', 'expired') ORDER BY finished_at DESC LIMIT 2`,
        )
        .all() as Array<{ detail: string }>
      const alertText = planAlert.map((r) => r.detail).join(' ')
      expect(alertText).toContain('jobs_runner_proj_tag_idx')
      expect(alertText).not.toContain('USE TEMP B-TREE FOR ORDER BY')
    } finally {
      closeDb(fileDb.sqlite)
    }
  })
})

describe('byProjectForSubmit 裁剪加载等价性与数量界限', () => {
  test('在大量历史 + 连续无改动失败 + 机器侧失败 + hiddenAt + replaceJobId 下，与全量 byProject 选机结果完全一致', () => {
    db.insert(projectsTable).values({ id: 'prj_eq', name: 'app', state: 'active', createdAt: BASE_NOW }).run()
    for (const rId of ['run_1', 'run_2', 'run_3']) {
      db.insert(runnersTable)
        .values({
          id: rId,
          name: rId,
          hostname: rId,
          httpUrl: `http://127.0.0.1/${rId}`,
          workspaceRoot: '/srv/ws',
          tags: ['linux'],
          state: 'active',
          epoch: 1,
          maxConcurrent: 1,
          lastHeartbeatAt: BASE_NOW,
          controlProtocolRevision: 1,
          controlProtocolMinPeerRevision: 1,
          createdAt: BASE_NOW,
        })
        .run()
    }

    // 写入 500 条旧历史终态到 run_1（确保海量历史不进入 Submit 裁剪集）
    const insertStmt = sqlite.prepare(
      `INSERT INTO jobs (id, project_id, project, workspace_tag, runner_id, command, artifacts, image_tag, config, sync_rules_hash, status, job_secret, created_at, finished_at, sync_stats)
       VALUES (?, 'prj_eq', 'app', ?, ?, '[]', '[]', 'img:latest', ?, 'sha', ?, 'sec', ?, ?, ?)`,
    )
    const cfg = JSON.stringify(SAMPLE_CONFIG)
    sqlite.transaction(() => {
      for (let i = 0; i < 500; i++) {
        insertStmt.run(`job_hist_${i}`, 'wt_other', 'run_1', cfg, 'succeeded', BASE_NOW - 1_000_000 + i, BASE_NOW - 999_000 + i, null)
      }
      // run_2 上 wt_target 连续两次 mode='none' 失败（且其中一条被隐藏，仍必须被调度看见）
      insertStmt.run(
        'job_fail_1',
        'wt_target',
        'run_2',
        cfg,
        'failed',
        BASE_NOW - 20_000,
        BASE_NOW - 19_000,
        JSON.stringify({ mode: 'none', bytes: 0, files: 0 }),
      )
      insertStmt.run(
        'job_fail_2',
        'wt_target',
        'run_2',
        cfg,
        'failed',
        BASE_NOW - 10_000,
        BASE_NOW - 9_000,
        JSON.stringify({ mode: 'none', bytes: 0, files: 0 }),
      )
      db.update(jobsTable).set({ hiddenAt: BASE_NOW - 5_000 }).where(eq(jobsTable.id, 'job_fail_2')).run()
      // 1 条 waiting 排队待替换目标
      insertStmt.run('job_waiting_replace', 'wt_target', null, cfg, 'waiting', BASE_NOW - 1_000, null, null)
    })()

    const reduce = createReducer({ pickRunner: defaultPickRunner })
    const fullBefore = loadModelSlice(db, { kind: 'byProject', projectId: 'prj_eq', project: 'app' }, BASE_NOW, undefined)
    const prunedBefore = loadModelSlice(
      db,
      {
        kind: 'byProjectForSubmit',
        projectId: 'prj_eq',
        project: 'app',
        replaceJobId: 'job_waiting_replace',
        workspaceTag: 'wt_target',
      },
      BASE_NOW,
      undefined,
    )

    // 裁剪加载条数必须远小于全量 503 条
    expect(fullBefore.jobs.size).toBe(503)
    expect(prunedBefore.jobs.size).toBeLessThan(15)

    const event = {
      type: 'Submit' as const,
      jobId: 'job_new_sub',
      projectId: 'prj_eq',
      project: 'app',
      workspaceTag: 'wt_target',
      replaceJobId: 'job_waiting_replace',
      tags: ['linux'],
    }
    const fullRes = reduce(fullBefore, event)
    const prunedRes = reduce(prunedBefore, event)

    expect(prunedRes.accepted).toBe(true)
    expect(prunedRes.model.jobs.get('job_new_sub')).toEqual(fullRes.model.jobs.get('job_new_sub'))
    // 确认 run_2 因连续两次 mode='none' 失败被软降级，没有被粘性选中
    expect(prunedRes.model.jobs.get('job_new_sub')?.runnerId).not.toBe('run_2')
    expect(prunedRes.model.jobs.get('job_waiting_replace')?.status).toBe('canceled')
  })
})

describe('protocol 观测节流与变更穿透', () => {
  test('相同协议与能力在 60s 内跳过写库；一旦变化立即穿透更新', () => {
    vi.useFakeTimers()
    vi.setSystemTime(BASE_NOW)
    db.insert(runnersTable)
      .values({
        id: 'run_proto',
        name: 'run_proto',
        hostname: 'h',
        httpUrl: 'http://127.0.0.1:7979',
        workspaceRoot: '/srv',
        createdAt: BASE_NOW,
      })
      .run()

    const rep = { digest: 'd1', revision: 1, minPeerRevision: 1 }
    observeRunnerProtocol(db, 'run_proto', rep, 1, { names: ['cap.a'], digests: {} })
    const t1 = db.select({ observedAt: runnersTable.protocolObservedAt }).from(runnersTable).where(eq(runnersTable.id, 'run_proto')).get()!.observedAt
    expect(t1).toBe(BASE_NOW)

    // 10s 后相同签名：应被节流跳过，protocolObservedAt 不变
    vi.setSystemTime(BASE_NOW + 10_000)
    observeRunnerProtocol(db, 'run_proto', rep, 1, { names: ['cap.a'], digests: {} })
    const t2 = db.select({ observedAt: runnersTable.protocolObservedAt }).from(runnersTable).where(eq(runnersTable.id, 'run_proto')).get()!.observedAt
    expect(t2).toBe(BASE_NOW)

    // 1ms 后能力集合发生变化：必须立即穿透落库
    vi.setSystemTime(BASE_NOW + 10_001)
    observeRunnerProtocol(db, 'run_proto', rep, 1, { names: ['cap.a', 'cap.b'], digests: {} })
    const row3 = db
      .select({ observedAt: runnersTable.protocolObservedAt, caps: runnersTable.runnerCapabilities })
      .from(runnersTable)
      .where(eq(runnersTable.id, 'run_proto'))
      .get()!
    expect(row3.observedAt).toBe(BASE_NOW + 10_001)
    expect(row3.caps).toEqual(['cap.a', 'cap.b'])
  })
})

describe('失联超时不误杀长耗时 running 任务 + 过期 leased 兜底回收', () => {
  test('在线超长 running 任务永不被误杀；失联 leased 租约自动过期释放；失联 running 仅标 uncertain', () => {
    vi.useFakeTimers()
    vi.setSystemTime(BASE_NOW)
    const config: Config = { port: 0, dbPath: ':memory:', bootstrapKey: BOOTSTRAP_KEY, protocolCompatibility: 'observe' }
    const { deps } = createApp(db, config)
    try {
      db.insert(projectsTable).values({ id: 'prj_t', name: 'p', state: 'active', createdAt: BASE_NOW }).run()
      db.insert(runnersTable)
        .values([
          {
            id: 'run_healthy',
            name: 'run_healthy',
            hostname: 'h1',
            httpUrl: 'http://127.0.0.1:7901',
            workspaceRoot: '/srv',
            state: 'active',
            epoch: 1,
            maxConcurrent: 1,
            lastHeartbeatAt: BASE_NOW,
            createdAt: BASE_NOW,
          },
          {
            id: 'run_dead',
            name: 'run_dead',
            hostname: 'h2',
            httpUrl: 'http://127.0.0.1:7902',
            workspaceRoot: '/srv',
            state: 'active',
            epoch: 1,
            maxConcurrent: 1,
            lastHeartbeatAt: BASE_NOW,
            createdAt: BASE_NOW,
          },
        ])
        .run()

      // 1. run_healthy 上正在跑一个持续 1 小时的长任务（心跳新鲜）
      db.insert(jobsTable)
        .values({
          id: 'job_long_running',
          projectId: 'prj_t',
          project: 'p',
          runnerId: 'run_healthy',
          command: ['./gradlew', 'build'],
          artifacts: [],
          imageTag: 'img:latest',
          config: SAMPLE_CONFIG,
          syncRulesHash: 'sha',
          status: 'running',
          jobSecret: 's1',
          reservationId: 'res_1',
          reservedVersion: 1,
          runnerEpoch: 1,
          executionId: 'exe_1',
          startedAt: BASE_NOW,
          createdAt: BASE_NOW,
        })
        .run()

      // 2. run_dead 上有一个已过租约期的 leased 任务（且 runner 自己也已离线），以及一个同 project 的 waiting 排队任务
      db.insert(jobsTable)
        .values([
          {
            id: 'job_dead_leased',
            projectId: 'prj_t',
            project: 'p',
            runnerId: 'run_dead',
            command: ['./gradlew', 'build'],
            artifacts: [],
            imageTag: 'img:latest',
            config: SAMPLE_CONFIG,
            syncRulesHash: 'sha',
            status: 'leased',
            jobSecret: 's2',
            leaseExpiresAt: BASE_NOW + 60_000,
            createdAt: BASE_NOW,
          },
          {
            id: 'job_waiting_peer',
            projectId: 'prj_t',
            project: 'p',
            runnerId: null,
            command: ['./gradlew', 'build'],
            artifacts: [],
            imageTag: 'img:latest',
            config: SAMPLE_CONFIG,
            syncRulesHash: 'sha',
            status: 'waiting',
            jobSecret: 's3',
            createdAt: BASE_NOW + 1000,
          },
        ])
        .run()

      // 时间前进 1 小时：run_healthy 一直维持心跳，run_dead 完全无心跳
      const T_LATER = BASE_NOW + 3_600_000
      vi.setSystemTime(T_LATER)
      db.update(runnersTable).set({ lastHeartbeatAt: T_LATER - 5_000 }).where(eq(runnersTable.id, 'run_healthy')).run()

      deps.alertWatcher.tick(T_LATER)

      const longJob = db.select().from(jobsTable).where(eq(jobsTable.id, 'job_long_running')).get()!
      expect(longJob.status).toBe('running')
      expect(longJob.uncertainSince).toBeNull()

      const deadLeased = db.select().from(jobsTable).where(eq(jobsTable.id, 'job_dead_leased')).get()!
      expect(deadLeased.status).toBe('expired')
      expect(deadLeased.errorCode).toBe('LEASE_EXPIRED')

      // run_dead 失联被唤醒提升时不会选中 run_dead（已离线），且 run_healthy 正跑同 project，waiting 保持 waiting 或改派健康空闲机
      // 若此时 run_healthy 恢复失联（心跳断了 >30s），tick 只标 uncertainSince 而不自动 failed
      const T_HEALTHY_LOST = T_LATER + 40_000
      vi.setSystemTime(T_HEALTHY_LOST)
      deps.alertWatcher.tick(T_HEALTHY_LOST)
      const longJobUncertain = db.select().from(jobsTable).where(eq(jobsTable.id, 'job_long_running')).get()!
      expect(longJobUncertain.status).toBe('running')
      expect(longJobUncertain.uncertainSince).toBe(T_HEALTHY_LOST)
    } finally {
      deps.alertWatcher.close()
      deps.debugSessionRegistry.close()
    }
  })
})

describe('聚合查询一致性、TelemetrySampleStore 有界容量与 JobEventBus 即时 SSE', () => {
  test('TelemetrySampleStore 超限淘汰最老 key 但保留 latestByInstance', () => {
    const store = new TelemetrySampleStore(2)
    const sample = (seq: number): TelemetrySample => ({
      instanceId: 'host-cpu',
      definitionId: 'cpu.busy_ratio',
      definitionRevision: 1,
      collectorEpoch: 'ep1',
      sampleSeq: seq,
      ageMs: 0,
      windowMs: 10_000,
      aggregation: 'delta-ratio',
      scope: 'execution-host',
      status: 'ok',
      value: seq * 0.1,
    })

    expect(store.ingest('r1', sample(1), { status: 'ok', value: 0.1 }, 1000).outcome).toBe('accepted')
    expect(store.ingest('r1', sample(2), { status: 'ok', value: 0.2 }, 2000).outcome).toBe('accepted')
    expect(store.ingest('r1', sample(3), { status: 'ok', value: 0.3 }, 3000).outcome).toBe('accepted')

    expect(store.size()).toBe(2)
    expect(store.latestFor('r1', 'host-cpu')?.observation).toEqual({ status: 'ok', value: 0.3 })
    // seq 2 仍在窗口内应判 duplicate；seq 1 已被逐出
    expect(store.ingest('r1', sample(2), { status: 'ok', value: 0.2 }, 4000).outcome).toBe('duplicate')
    expect(store.ingest('r1', sample(1), { status: 'ok', value: 0.1 }, 5000).outcome).toBe('accepted')
  })

  test('SQL 聚合接口（dashboard / projects / runners / filter-options）与 pickLruWorkspaces 正确性', async () => {
    const t = now()
    const config: Config = { port: 0, dbPath: ':memory:', bootstrapKey: BOOTSTRAP_KEY, protocolCompatibility: 'observe' }
    const { app, deps } = createApp(db, config)
    try {
      db.insert(projectsTable).values({ id: 'prj_agg', name: 'agg-proj', state: 'active', createdAt: t - 1000 }).run()
      db.insert(runnersTable)
        .values([
          { id: 'r1', name: 'r1', hostname: 'h1', httpUrl: 'http://127.0.0.1:1', workspaceRoot: '/srv', lastHeartbeatAt: t, createdAt: t },
          { id: 'r2', name: 'r2', hostname: 'h2', httpUrl: 'http://127.0.0.1:2', workspaceRoot: '/srv', lastHeartbeatAt: t, createdAt: t },
        ])
        .run()
      db.insert(tokensTable)
        .values({ id: 'tok_n', kind: 'project', role: 'admin', hash: hashToken('fgp_agg'), projectId: 'prj_agg', createdAt: t })
        .run()
      db.insert(workspacesTable)
        .values([
          {
            runnerId: 'r1',
            projectId: 'prj_agg',
            project: 'agg-proj',
            workspaceTag: 'wt_old',
            bytes: 100,
            lastBuildAt: t - WORKSPACE_MIN_AGE_MS - 10_000,
          },
          {
            runnerId: 'r1',
            projectId: 'prj_agg',
            project: 'agg-proj',
            workspaceTag: 'wt_busy',
            bytes: 100,
            lastBuildAt: t - WORKSPACE_MIN_AGE_MS - 10_000,
          },
        ])
        .run()
      db.insert(jobsTable)
        .values([
          {
            id: 'j_ok',
            projectId: 'prj_agg',
            project: 'agg-proj',
            runnerId: 'r1',
            clientEndpointId: 'ep_1',
            submittedByHostname: 'mbp-1',
            command: ['echo'],
            artifacts: [],
            imageTag: 'i',
            config: SAMPLE_CONFIG,
            syncRulesHash: 's',
            status: 'succeeded',
            jobSecret: 's',
            createdAt: t - 5000,
            finishedAt: t - 1000,
          },
          {
            id: 'j_hidden',
            projectId: 'prj_agg',
            project: 'agg-proj',
            runnerId: 'r1',
            command: ['echo'],
            artifacts: [],
            imageTag: 'i',
            config: SAMPLE_CONFIG,
            syncRulesHash: 's',
            status: 'failed',
            jobSecret: 's',
            createdAt: t - 4000,
            finishedAt: t - 500,
            hiddenAt: t - 100,
          },
          {
            id: 'j_run',
            projectId: 'prj_agg',
            project: 'agg-proj',
            runnerId: 'r2',
            command: ['echo'],
            artifacts: [],
            imageTag: 'i',
            config: SAMPLE_CONFIG,
            syncRulesHash: 's',
            status: 'running',
            jobSecret: 's',
            startedAt: t - 200,
            createdAt: t - 300,
          },
        ])
        .run()
      db.insert(nativeJobsTable)
        .values({
          id: 'nj_1',
          projectId: 'prj_agg',
          project: 'agg-proj',
          submitTokenId: 'tok_n',
          target: 'ios.preflight',
          status: 'succeeded',
          jobSecret: 'ns',
          createdAt: t - 100,
        })
        .run()

      // agg-proj 当前有活跃 j_run，pickLruWorkspaces 必须判忙不回收
      expect(pickLruWorkspaces(db, 'r1', t)).toEqual([])

      const loginRes = await app.request('/api/session', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ token: BOOTSTRAP_KEY }),
      })
      const cookie = loginRes.headers.get('set-cookie')!.split(';')[0]!

      const dashRes = await app.request('/api/dashboard', { headers: { Cookie: cookie } })
      const dash = (await dashRes.json()) as { metrics: { builds7d: number; successRate7d: number }; runningJobs: unknown[] }
      expect(dash.metrics.builds7d).toBe(2) // 不含 hidden
      expect(dash.metrics.successRate7d).toBe(1) // j_ok=1, j_hidden 被排除
      expect(dash.runningJobs).toHaveLength(1)

      const projRes = await app.request('/api/projects', { headers: { Cookie: cookie } })
      const projs = (await projRes.json()) as { items: Array<{ id: string; buildCount: number; lastBuildAt: number }> }
      const p = projs.items.find((i) => i.id === 'prj_agg')!
      expect(p.buildCount).toBe(3) // j_ok + j_run + nj_1（不含 hidden）
      expect(p.lastBuildAt).toBe(t - 100)

      const runnersRes = await app.request('/api/runners', { headers: { Cookie: cookie } })
      const runnersJson = (await runnersRes.json()) as { items: Array<{ id: string; currentJob: { jobId: string } | null }> }
      expect(runnersJson.items.find((r) => r.id === 'r1')?.currentJob).toBeNull()
      expect(runnersJson.items.find((r) => r.id === 'r2')?.currentJob?.jobId).toBe('j_run')

      const filterRes = await app.request('/api/jobs/filter-options', { headers: { Cookie: cookie } })
      expect(filterRes.status).toBe(200)
      const filterJson = (await filterRes.json()) as {
        projects: string[]
        endpoints: Array<{ id: string; hostname: string | null }>
        runners: Array<{ id: string; name: string }>
      }
      expect(filterJson.projects).toEqual(['agg-proj'])
      expect(filterJson.endpoints).toEqual([{ id: 'ep_1', hostname: 'mbp-1' }])
      expect(filterJson.runners.map((r) => r.id)).toEqual(['r1', 'r2'])
    } finally {
      deps.alertWatcher.close()
      deps.debugSessionRegistry.close()
    }
  })

  test('JobEventBus SSE：状态变更在 <300ms 内实时唤醒推送（不依赖 1s 轮询）', async () => {
    const t = now()
    const config: Config = { port: 0, dbPath: ':memory:', bootstrapKey: BOOTSTRAP_KEY, protocolCompatibility: 'observe' }
    const { app, deps } = createApp(db, config)
    try {
      db.insert(projectsTable).values({ id: 'prj_sse', name: 'sse-proj', state: 'active', createdAt: t }).run()
      db.insert(jobsTable)
        .values({
          id: 'job_sse_1',
          projectId: 'prj_sse',
          project: 'sse-proj',
          command: ['echo'],
          artifacts: [],
          imageTag: 'i',
          config: SAMPLE_CONFIG,
          syncRulesHash: 's',
          status: 'waiting',
          jobSecret: 's',
          createdAt: t,
        })
        .run()

      const loginRes = await app.request('/api/session', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ token: BOOTSTRAP_KEY }),
      })
      const cookie = loginRes.headers.get('set-cookie')!.split(';')[0]!

      const controller = new AbortController()
      const sseRes = await app.request('/api/jobs/job_sse_1/events', {
        headers: { Cookie: cookie },
        signal: controller.signal,
      })
      const reader = sseRes.body!.getReader()
      const decoder = new TextDecoder()

      // 读出首帧 snapshot
      const firstChunk = await reader.read()
      expect(decoder.decode(firstChunk.value)).toContain('event: snapshot')

      // 30ms 后触发 Cancel 迁移到终态 canceled，并测量 SSE 推送响应时间
      const tTrigger = performance.now()
      setTimeout(() => {
        const before = loadModelSlice(db, { kind: 'byJobId', jobId: 'job_sse_1' }, now(), deps.telemetrySampleStore)
        const res = deps.reduce(before, {
          type: 'Cancel',
          jobId: 'job_sse_1',
          actor: { kind: 'admin-session', id: 'admin' },
        })
        persistTransition(db, before, res)
      }, 30)

      let accumulated = ''
      while (!accumulated.includes('event: done')) {
        const chunk = await Promise.race([
          reader.read(),
          new Promise<never>((_, reject) => setTimeout(() => reject(new Error('SSE 推送超时 (>400ms)')), 400)),
        ])
        if (chunk.done) break
        accumulated += decoder.decode(chunk.value)
      }
      const elapsed = performance.now() - tTrigger
      expect(accumulated).toContain('event: status')
      expect(accumulated).toContain('event: done')
      expect(elapsed).toBeLessThan(300)
      controller.abort()
    } finally {
      deps.alertWatcher.close()
      deps.debugSessionRegistry.close()
    }
  })
})
