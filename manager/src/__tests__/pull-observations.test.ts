// manager/src/__tests__/pull-observations.test.ts —— 产物拉取观测（docs/design/20 阶段 2，2026-08-31）
//
// 【这份测试要钉住什么】不是"接口能通"，是落库路径上的三条核心不变式 + 反证（§9.1）：
//   ① canonical 校验：item 的 name/sha/size 由 manager 从 job.artifactsResult 派生，伪造
//     artifactIndex 必须被拒且不落脏行（"新行由客户端声明产物大小"那条反证）；
//   ② 幂等 vs 冲突：同一 pullId 重放同一份 JSON → 200 幂等、不重复落库；同一 pullId 内容不同
//     → 409 OBSERVATION_CONFLICT（"最后一次覆盖前一次"那条反证的同构：内容不同绝不能静默覆盖）；
//   ③ 归属：job 不属于当前 project → JOB_NOT_FOUND，DB 无行（"有 jobId 就能上报"那条反证）。
//
// 【§㊸ 反证】三条"更笨实现"各有一条测试能拦住：
//   "信任客户端自报 name/sha/size" → 拦在「伪造 artifactIndex 被拒」；
//   "重复 POST 就重复落库" → 拦在「幂等重放 receivedCount=0 且行数不变」；
//   "冲突时静默覆盖旧行" → 拦在「内容不同 → OBSERVATION_CONFLICT 且旧行不变」。
// 三条缺一不可。

import type Database from 'better-sqlite3'
import { eq } from 'drizzle-orm'
import { afterEach, beforeEach, describe, expect, test } from 'vitest'
import { closeDb, openDb, type Db } from '../db/client.ts'
import { artifactPullObservations, artifactPullSessions, jobs as jobsTable, projects as projectsTable } from '../db/schema.ts'
import { ApiError } from '../lib/errors.ts'
import { listPullObservations, recordPullObservation, type PullObservationInput } from '../lib/pull-observations.ts'
import type { ArtifactPullItem, ArtifactPullSession } from '../../schema/api.ts'
import type { PullNetworkPathSummary } from '../../schema/common.ts'

let sqlite: Database.Database
let db: Db

// item id 的进程内自增计数——见 itemInput 注释（apo_ 是全局唯一主键，测试跨 session 不能复用）。
let itemIdCounter = 0

beforeEach(() => {
  const opened = openDb(':memory:')
  sqlite = opened.sqlite
  db = opened.db
})

afterEach(() => {
  closeDb(sqlite)
})

function seedProjectAndJob(projectId = 'prj_a', jobId = 'job_x'): void {
  db.insert(projectsTable).values({ id: projectId, name: 'acme-app', state: 'active', createdAt: 1 }).run()
  db.insert(jobsTable)
    .values({
      id: jobId,
      projectId,
      project: 'acme-app',
      command: ['gradle'],
      artifacts: ['**/*.apk'],
      imageTag: 'img:tag',
      config: { mounts: [], dockerArgs: {}, env: {}, sync: { exclude: [] }, image: { source: 'registry', image: 'img:tag' }, relay: { enabled: false, role: 'client' }, tags: [] },
      syncRulesHash: 'sha256:abc',
      status: 'succeeded',
      jobSecret: 'js_x',
      createdAt: 1,
      artifactsResult: [
        { index: 0, name: 'app-debug.apk', relativePath: 'app-debug.apk', size: 1000, sha256: 'a'.repeat(64) },
        { index: 1, name: 'symbols.zip', relativePath: 'symbols.zip', size: 2000, sha256: 'b'.repeat(64) },
      ],
    })
    .run()
}

function sessionInput(overrides: Partial<ArtifactPullSession> = {}): ArtifactPullSession {
  return {
    pullId: 'pll_test1',
    clientInvocationId: 'sess_1_100',
    trigger: 'manual',
    status: 'partial-failed',
    expectedCount: 2,
    attemptedCount: 2,
    succeededCount: 1,
    failedCount: 1,
    unattemptedCount: 0,
    durationMs: 5000,
    transportSetupMs: 300,
    failureStage: null,
    failureCode: null,
    lostObservationCount: 0,
    clientStartedAt: 1000,
    clientEndpointId: 'ep_1',
    hostname: 'mbp-a',
    clientVersion: 'v0.7.11',
    ...overrides,
  }
}

function itemInput(index: number, ordinal: number, overrides: Partial<ArtifactPullItem> = {}): ArtifactPullItem {
  // apo_ id 是全局唯一主键（client 生成），测试里跨 session 也不能复用——用一个进程内自增
  // 计数器保证每个 item id 只出现一次，逼出真实的 UNIQUE 约束行为而不是测试自己撞库。
  const id = `apo_${itemIdCounter++}`
  return {
    id,
    artifactIndex: index,
    ordinal,
    mode: ordinal === 0 ? 'delta' : 'full',
    outcome: ordinal === 0 ? 'succeeded' : 'failed',
    transferredBytes: ordinal === 0 ? 200 : 1500,
    durationMs: ordinal === 0 ? 2000 : 3000,
    fallbackReason: null,
    failureStage: ordinal === 0 ? null : 'network',
    failureCode: ordinal === 0 ? null : 'stream_failed',
    entriesChanged: ordinal === 0 ? 100 : null,
    entriesTotal: ordinal === 0 ? 12000 : null,
    ...overrides,
  }
}

/** 一个合法的 networkPath 摘要（§4.5）：ZeroTier DIRECT 形态，selected=true 的唯一 IP 路径，
 *  无切换历史（⑨：selectedHistory 是纯切换日志，单条路径没有切换）。 */
function networkPath(overrides: Partial<PullNetworkPathSummary> = {}): PullNetworkPathSummary {
  return {
    transportKind: 'iroh',
    finalPaths: [
      { kind: 'ip', localIp: '192.168.183.243', remoteIp: '192.168.183.46', relayUrl: null, interfaceName: 'zt7nnjodol', selected: true, rttMs: 57 },
    ],
    selectedHistory: [],
    selectedChangeCount: 0,
    missedEventCount: 0,
    truncated: false,
    ...overrides,
  }
}

function input(session: ArtifactPullSession, items: ArtifactPullItem[]): PullObservationInput {
  return { session, items }
}

describe('recordPullObservation', () => {
  test('落库 + 派生 name/sha/size + 幂等重放 receivedCount=0 且行数不变', () => {
    seedProjectAndJob()
    const inp = input(sessionInput(), [itemInput(0, 0), itemInput(1, 1)])

    const first = recordPullObservation(db, 'job_x', 'prj_a', inp)
    expect(first.receivedCount).toBe(2)

    const sessionRow = db.select().from(artifactPullSessions).where(eq(artifactPullSessions.pullId, 'pll_test1')).get()!
    expect(sessionRow.status).toBe('partial-failed')
    expect(sessionRow.transportSetupMs).toBe(300)

    const itemRows = db.select().from(artifactPullObservations).where(eq(artifactPullObservations.pullId, 'pll_test1')).all()
    expect(itemRows).toHaveLength(2)
    // ① canonical 派生：manager 从 artifactsResult 填 name/sha/size，不信客户端自报（POST body 里没有这三个字段）。
    expect(itemRows[0]!.artifactName).toBe('app-debug.apk')
    expect(itemRows[0]!.artifactSha256).toBe('a'.repeat(64))
    expect(itemRows[0]!.originalBytes).toBe(1000)

    // ② 幂等：同一份 JSON 重放 → 200 幂等，不重复落库。
    const replay = recordPullObservation(db, 'job_x', 'prj_a', inp)
    expect(replay.receivedCount).toBe(0)
    expect(db.select().from(artifactPullObservations).all()).toHaveLength(2)
    expect(db.select().from(artifactPullSessions).all()).toHaveLength(1)
  })

  test('③ 冲突：同一 pullId 内容不同 → OBSERVATION_CONFLICT，旧行不变', () => {
    seedProjectAndJob()
    const inp = input(sessionInput(), [itemInput(0, 0)])
    recordPullObservation(db, 'job_x', 'prj_a', inp)

    const conflicting = input(sessionInput({ durationMs: 9999 }), [itemInput(0, 0)])
    expect(() => recordPullObservation(db, 'job_x', 'prj_a', conflicting)).toThrowError(ApiError)

    // 旧行原封不动，没有静默覆盖。
    const sessionRow = db.select().from(artifactPullSessions).where(eq(artifactPullSessions.pullId, 'pll_test1')).get()!
    expect(sessionRow.durationMs).toBe(5000)
  })

  test('canonical 校验：伪造 artifactIndex → INVALID_BODY，DB 无脏行', () => {
    seedProjectAndJob()
    const inp = input(sessionInput({ pullId: 'pll_forged' }), [itemInput(0, 0, { artifactIndex: 99 })])
    expect(() => recordPullObservation(db, 'job_x', 'prj_a', inp)).toThrowError(ApiError)
    expect(db.select().from(artifactPullSessions).all()).toHaveLength(0)
    expect(db.select().from(artifactPullObservations).all()).toHaveLength(0)
  })

  test('归属：job 不属于当前 project → JOB_NOT_FOUND，DB 无行', () => {
    seedProjectAndJob('prj_a', 'job_x')
    // 另一个 project 的 token 尝试给 job_x 上报。
    const inp = input(sessionInput({ pullId: 'pll_other' }), [itemInput(0, 0)])
    expect(() => recordPullObservation(db, 'job_x', 'prj_b', inp)).toThrowError(ApiError)
    expect(db.select().from(artifactPullSessions).all()).toHaveLength(0)
  })

  test('networkPath 落库往返 + 幂等重放不冲突（JSON 对象走 `?? null` 归一化比较）', () => {
    seedProjectAndJob()
    const inp = input(sessionInput({ networkPath: networkPath() }), [itemInput(0, 0)])
    recordPullObservation(db, 'job_x', 'prj_a', inp)

    const sessionRow = db.select().from(artifactPullSessions).where(eq(artifactPullSessions.pullId, 'pll_test1')).get()!
    expect(sessionRow.networkPath).toEqual(networkPath())
    expect(sessionRow.networkPath!.transportKind).toBe('iroh')

    // view 往返：GET 视图必须把 networkPath 原样带回（§7.4 #7）。
    const listed = listPullObservations(db, 'job_x', undefined, 10)
    expect(listed.items[0]!.networkPath).toEqual(networkPath())

    // 幂等重放：同一份 JSON 再报一次，networkPath 逐字节一致 → receivedCount=0，不冲突。
    const replay = recordPullObservation(db, 'job_x', 'prj_a', inp)
    expect(replay.receivedCount).toBe(0)
    expect(db.select().from(artifactPullSessions).all()).toHaveLength(1)
  })

  test('旧 client（不发 networkPath 字段）→ 200 落库 network_path=null（required-nullable 会在此 400）', () => {
    seedProjectAndJob()
    // 旧 client 的 body 没有 networkPath 键——sessionInput 默认不含该字段，显式 omit 后更贴近真实旧 payload。
    const oldClientSession = { ...sessionInput() }
    delete (oldClientSession as Record<string, unknown>).networkPath
    const inp = input(oldClientSession, [itemInput(0, 0)])
    recordPullObservation(db, 'job_x', 'prj_a', inp)

    const sessionRow = db.select().from(artifactPullSessions).where(eq(artifactPullSessions.pullId, 'pll_test1')).get()!
    expect(sessionRow.networkPath).toBeNull()

    // 显式 null 与缺字段同为 null：两种旧形态落库一致，不得在 DB 里分裂成两个值（§6.4）。
    const explicitNull = input(sessionInput({ pullId: 'pll_explicit_null', networkPath: null }), [itemInput(0, 0)])
    recordPullObservation(db, 'job_x', 'prj_a', explicitNull)
    const nullRow = db.select().from(artifactPullSessions).where(eq(artifactPullSessions.pullId, 'pll_explicit_null')).get()!
    expect(nullRow.networkPath).toBeNull()
  })

  test('networkPath 内容不同 → OBSERVATION_CONFLICT，旧行不变', () => {
    seedProjectAndJob()
    const inp = input(sessionInput({ networkPath: networkPath() }), [itemInput(0, 0)])
    recordPullObservation(db, 'job_x', 'prj_a', inp)

    // 同 pullId、不同 networkPath（切了一条路）：必须 409，不能静默覆盖旧路径事实。
    const ts = { kind: 'ip', localIp: '100.96.64.57', remoteIp: '10.211.219.45', relayUrl: null, interfaceName: 'tailscale0', selected: true, rttMs: 40 } as const
    const conflicting = input(
      sessionInput({ networkPath: networkPath({ finalPaths: [ts], selectedHistory: [{ observedAtMs: 0, path: ts }], selectedChangeCount: 1 }) }),
      [itemInput(0, 0)],
    )
    expect(() => recordPullObservation(db, 'job_x', 'prj_a', conflicting)).toThrowError(ApiError)

    const sessionRow = db.select().from(artifactPullSessions).where(eq(artifactPullSessions.pullId, 'pll_test1')).get()!
    expect(sessionRow.networkPath).toEqual(networkPath())
  })
})

describe('listPullObservations', () => {
  test('按 receivedAt 倒序 + 游标分页，items 按 ordinal 展开', () => {
    seedProjectAndJob()
    // 三条 session，receivedAt 由落库时间决定（不同时间落库，单调递增）。
    recordPullObservation(db, 'job_x', 'prj_a', input(sessionInput({ pullId: 'pll_1' }), [itemInput(0, 0)]))
    recordPullObservation(db, 'job_x', 'prj_a', input(sessionInput({ pullId: 'pll_2' }), [itemInput(0, 0), itemInput(1, 1)]))
    recordPullObservation(db, 'job_x', 'prj_a', input(sessionInput({ pullId: 'pll_3', status: 'succeeded', attemptedCount: 1, succeededCount: 1, failedCount: 0 }), [itemInput(0, 0, { outcome: 'succeeded', failureStage: null, failureCode: null })]))

    const page1 = listPullObservations(db, 'job_x', undefined, 2)
    expect(page1.items).toHaveLength(2)
    // ✅ **保持 `.not.toBeNull()`，别"统一形态"改成 `toBeDefined()`**：`nextCursor` 的类型是
    // `string | null`（lib/pull-observations.ts 的返回类型），**不含 `undefined`** ⇒ 这里本来就对。
    // 判据：`not.toBeNull()` 只在静态类型含 `undefined` 时才失效。改错方向 = 拿一个真洞换一次无谓改动。
    expect(page1.nextCursor).not.toBeNull()
    // 最新在前：pll_3 是最后落库的。
    expect(page1.items[0]!.pullId).toBe('pll_3')
    expect(page1.items[1]!.pullId).toBe('pll_2')
    expect(page1.items[1]!.items).toHaveLength(2)
    expect(page1.items[1]!.items.map((i) => i.ordinal)).toEqual([0, 1])

    const page2 = listPullObservations(db, 'job_x', page1.nextCursor ?? undefined, 2)
    expect(page2.items).toHaveLength(1)
    expect(page2.items[0]!.pullId).toBe('pll_1')
    expect(page2.nextCursor).toBeNull()
  })
})
