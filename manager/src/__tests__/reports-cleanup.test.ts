// manager/src/__tests__/reports-cleanup.test.ts —— Reports 同步清理（docs/design/19 阶段 1，2026-08-30）
//
// 【这份测试要钉住什么】不是"接口能通"，是 preview→confirm 两阶段的三条核心不变式 + 反证：
//   C1 确认集合 = 执行集合：confirm 只删 preview 冻结的那 N 条，确认之后新上传的报告不在范围；
//   C5 结果数字来自原始事实：freedBytes 来自 lstat 的实际文件大小，失败 target 的字节不计入；
//   C6 删除范围由受管清单决定：根目录里的未知哨兵逐字节保留，不被 rm(root/*) 顺带扫掉。
//
// 【§㊸ 反证】三条"更笨实现"各有一条测试能拦住（team-lead 要求三者都有测试分开）：
//   ① "confirm 时重新 DELETE all"（把确认后才上传的新数据一起删）→ 拦在「快照后再上传一份」；
//   ② "删行后统一返回 200，账面释放 N 字节"（文件删不掉还报成功）→ 拦在「单 target 非 ENOENT 失败」；
//   ③ "继续 rm(root/*)"（只是去掉 feature flag，危险动作保留）→ 拦在「未知哨兵逐字节保留」。
// 三条缺一不可，只覆盖一两条等于没挡住剩下的那条。

import type Database from 'better-sqlite3'
import { eq } from 'drizzle-orm'
import type { Hono } from 'hono'
import { existsSync, mkdirSync, readFileSync, readdirSync, rmSync, writeFileSync } from 'node:fs'
import { mkdtemp, rm } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { afterEach, beforeEach, describe, expect, test } from 'vitest'
import { createApp } from '../app.ts'
import { closeDb, openDb, type Db } from '../db/client.ts'
import { jobReports, jobs as jobsTable, projects as projectsTable, reportCleanupPreviews, reportCleanupRuns, reportCleanupTargets, tokens as tokensTable } from '../db/schema.ts'
import type { Config } from '../lib/config.ts'
import { hashToken } from '../lib/token.ts'
import { now } from '../lib/time.ts'

const BOOTSTRAP_KEY = 'test-bootstrap-key'

let sqlite: Database.Database
let db: Db
let app: Hono
let reportsDir: string

function makeConfig(overrides: Partial<Config> = {}): Config {
  return {
    port: 0,
    dbPath: ':memory:',
    bootstrapKey: BOOTSTRAP_KEY,
    protocolCompatibility: 'observe',
    reportsDir,
    reportsAllowClear: true,
    reportMaxBytes: 1024 * 1024,
    reportTotalCapBytes: 64 * 1024 * 1024,
    reportRetentionMs: 24 * 60 * 60 * 1000,
    ...overrides,
  }
}

beforeEach(async () => {
  const opened = openDb(':memory:')
  sqlite = opened.sqlite
  db = opened.db
  reportsDir = await mkdtemp(join(tmpdir(), 'forge-cleanup-test-'))
  ;({ app } = createApp(db, makeConfig()))
})

afterEach(async () => {
  closeDb(sqlite)
  await rm(reportsDir, { recursive: true, force: true })
})

function makeProject(name: string) {
  const projectId = `prj_${name}`
  const token = `fgp_${name}`
  db.insert(projectsTable).values({ id: projectId, name, state: 'active', createdAt: now() }).run()
  db.insert(tokensTable)
    .values({ id: `tok_${name}`, kind: 'project', role: 'admin', hash: hashToken(token), projectId, createdAt: now() })
    .run()
  return { projectId, token }
}

function makeJob(projectId: string, jobId: string) {
  db.insert(jobsTable)
    .values({
      id: jobId,
      projectId,
      project: 'proj',
      submittedByHostname: 'mbp-m5',
      command: ['gradle', 'build'],
      artifacts: [],
      imageTag: 'img:tag',
      config: { mounts: [], dockerArgs: {}, env: {}, sync: { exclude: [] }, image: { source: 'registry', image: 'img:latest' } } as never,
      syncRulesHash: 'h',
      status: 'succeeded',
      jobSecret: 'js_x',
      cancelFenced: false,
      createdAt: now(),
    })
    .run()
  return jobId
}

async function upload(token: string, bytes: Uint8Array, jobId?: string) {
  const res = await app.request('/v1/reports', {
    method: 'POST',
    headers: {
      Authorization: `Bearer ${token}`,
      'Content-Type': 'application/gzip',
      ...(jobId ? { 'X-Forge-Job-Id': jobId } : {}),
    },
    body: bytes,
  })
  const text = await res.text()
  return { status: res.status, json: text.length > 0 ? JSON.parse(text) : null }
}

function payload(size: number, fill = 0x41): Uint8Array {
  return new Uint8Array(size).fill(fill)
}

function cookieFrom(headers: Headers): string {
  return (headers.get('set-cookie') ?? '').split(';')[0] ?? ''
}

async function adminCookie(): Promise<string> {
  const res = await app.request('/api/session', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ token: BOOTSTRAP_KEY }),
  })
  return cookieFrom(res.headers)
}

async function readonlyCookie(): Promise<string> {
  const token = 'fgv_readonly'
  db.insert(tokensTable)
    .values({ id: 'tok_ro', kind: 'page', role: 'readonly', hash: hashToken(token), name: '只读', createdAt: now() })
    .run()
  const res = await app.request('/api/session', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ token }),
  })
  return cookieFrom(res.headers)
}

/** 存储目录里现存的包体文件数（递归）。 */
function storedFileCount(): number {
  let n = 0
  const walk = (dir: string) => {
    for (const e of readdirSync(dir, { withFileTypes: true })) {
      const p = join(dir, e.name)
      if (e.isDirectory()) walk(p)
      else if (e.isFile()) n += 1
    }
  }
  if (existsSync(reportsDir)) walk(reportsDir)
  return n
}

async function preview(cookie: string) {
  const res = await app.request('/api/reports/clear-preview', { method: 'POST', headers: { Cookie: cookie } })
  const text = await res.text()
  return { status: res.status, json: text.length > 0 ? JSON.parse(text) : null }
}

async function confirm(cookie: string, previewId: string, phrase: string) {
  const res = await app.request('/api/reports/clear-confirm', {
    method: 'POST',
    headers: { Cookie: cookie, 'Content-Type': 'application/json' },
    body: JSON.stringify({ previewId, confirmationPhrase: phrase }),
  })
  const text = await res.text()
  return { status: res.status, json: text.length > 0 ? JSON.parse(text) : null }
}

describe('preview：冻结快照（C1 的前半）', () => {
  test('冻结当前全部报告：数量/预估字节/短语/5 分钟过期，report 行与磁盘文件原封未动', async () => {
    const proj = makeProject('pv')
    await upload(proj.token, payload(100))
    await upload(proj.token, payload(200))

    const pv = await preview(await adminCookie())
    expect(pv.status).toBe(200)
    expect(pv.json.targetCount).toBe(2)
    expect(pv.json.estimatedBytes).toBe(300)
    expect(pv.json.confirmationPhrase).toBe('DELETE 2 REPORTS')
    expect(pv.json.expiresAt - now()).toBeGreaterThan(4 * 60 * 1000)
    expect(pv.json.expiresAt - now()).toBeLessThanOrEqual(5 * 60 * 1000)

    // 快照落库：preview 1 行 + target 2 行，每条 target 的 storagePathSnapshot 与 job_reports 一致
    expect(db.select().from(reportCleanupPreviews).all()).toHaveLength(1)
    const targets = db.select().from(reportCleanupTargets).all()
    expect(targets).toHaveLength(2)
    const rows = db.select().from(jobReports).all()
    for (const t of targets) {
      expect(rows.find((r) => r.id === t.reportId)?.storagePath).toBe(t.storagePathSnapshot)
      expect(t.expectedBytes).toBe(rows.find((r) => r.id === t.reportId)?.sizeBytes)
    }

    // preview 是纯快照：report 行与磁盘文件都没被动
    expect(db.select().from(jobReports).all()).toHaveLength(2)
    expect(storedFileCount()).toBe(2)
  })

  test('readonly 会话 preview → 403，不落任何行', async () => {
    const proj = makeProject('pv-ro')
    await upload(proj.token, payload(64))
    const pv = await preview(await readonlyCookie())
    expect(pv.status).toBe(403)
    expect(pv.json.code).toBe('ROLE_FORBIDDEN')
    expect(db.select().from(reportCleanupPreviews).all()).toHaveLength(0)
    expect(db.select().from(reportCleanupTargets).all()).toHaveLength(0)
  })

  test('未配置存储目录 → 503 REPORT_STORAGE_UNCONFIGURED', async () => {
    const proj = makeProject('pv-noconf')
    await upload(proj.token, payload(64))
    ;({ app } = createApp(db, makeConfig({ reportsDir: undefined })))
    const pv = await preview(await adminCookie())
    expect(pv.status).toBe(503)
    expect(pv.json.code).toBe('REPORT_STORAGE_UNCONFIGURED')
  })
})

describe('confirm：按快照逐条删（C1 的后半 + C5）', () => {
  test('🔴 §㊸① 快照后再上传一份：confirm 只删冻结的 N 条，新报告行与文件都保留且可下载', async () => {
    const proj = makeProject('cf-late')
    const a = await upload(proj.token, payload(100, 0x31))
    const b = await upload(proj.token, payload(100, 0x32))
    const cookie = await adminCookie()
    const pv = await preview(cookie)
    expect(pv.json.targetCount).toBe(2)

    // 快照之后才上传第三份——它不属于本次清理（C1）。
    const c = await upload(proj.token, payload(100, 0x33))

    const cf = await confirm(cookie, pv.json.previewId, pv.json.confirmationPhrase)
    expect(cf.status).toBe(200)
    expect(cf.json.result).toBe('succeeded')
    expect(cf.json.targetCount).toBe(2)
    expect(cf.json.succeededCount).toBe(2)
    expect(cf.json.failedCount).toBe(0)
    // 响应里的 target 只含冻结的那 2 条，不含新上传的 c
    expect(cf.json.targets.map((t: { reportId: string }) => t.reportId).sort()).toEqual([a.json.reportId, b.json.reportId].sort())

    // a/b 的 DB 行与文件消失，c 的 DB 行与文件仍在、且能原样下载（反证"confirm 时重新 DELETE all"）
    expect(db.select().from(jobReports).all().map((r) => r.id)).toEqual([c.json.reportId])
    expect(storedFileCount()).toBe(1)
    const dl = await app.request(`/v1/reports/${c.json.reportId}`, { headers: { Authorization: `Bearer ${proj.token}` } })
    expect(dl.status).toBe(200)
    expect(new Uint8Array(await dl.arrayBuffer())).toEqual(payload(100, 0x33))
  })

  test('🔴 §㊸② 单 target 非 ENOENT 失败：confirm 返回 partial_failed + OS 错误，失败行保留，freedBytes 不含它', async () => {
    const proj = makeProject('cf-fail')
    const good = await upload(proj.token, payload(100, 0x41))
    const bad = await upload(proj.token, payload(100, 0x42))
    const cookie = await adminCookie()
    const pv = await preview(cookie)

    // 让 bad 的 unlink 报**非 ENOENT** 失败：把它的文件位置替换成一个目录——POSIX 下 unlink
    // 目录会报 EISDIR（Linux）/ EPERM（macOS），恰好落进 deleteReport 的 failed 分支。两个
    // 报告同一个 UTC day 目录里，所以不能用 chmod 父目录（会把 good 也一起弄失败）；用
    // "目录顶替文件"是逐 target 的确定性非 ENOENT 失败。机制不重要，重要的是失败类别：
    // 非 ENOENT ⇒ 行保留可重试、字节不计入释放（C5）。
    const badRow = db.select().from(jobReports).where(eq(jobReports.id, bad.json.reportId)).get()!
    const badAbs = join(reportsDir, badRow.storagePath)
    rmSync(badAbs, { force: true })
    mkdirSync(badAbs)

    const cf = await confirm(cookie, pv.json.previewId, pv.json.confirmationPhrase)
    expect(cf.status).toBe(200)
    expect(cf.json.result).toBe('partial_failed')
    expect(cf.json.succeededCount).toBe(1)
    expect(cf.json.failedCount).toBe(1)
    expect(cf.json.freedBytes).toBe(100) // 只有 good 那 100 字节，失败的不计入（C5）
    const badTarget = cf.json.targets.find((t: { reportId: string }) => t.reportId === bad.json.reportId)
    expect(badTarget.result).toBe('failed')
    expect(badTarget.error).toBeTruthy()

    // 失败 report 行保留（可重试），成功项行删除——反证"删行后统一返回 200，账面释放 N 字节"
    expect(db.select().from(jobReports).all().map((r) => r.id)).toEqual([bad.json.reportId])
    // bad 的位置现在是一个目录（storedFileCount 只数文件，这里直接断言目录还在）
    expect(existsSync(badAbs)).toBe(true)
  })

  test('🔴 §㊸③ 根目录未知哨兵：confirm 只删受管文件，哨兵逐字节保留', async () => {
    const proj = makeProject('cf-sentinel')
    await upload(proj.token, payload(64, 0x51))
    await upload(proj.token, payload(64, 0x52))
    const cookie = await adminCookie()
    const pv = await preview(cookie)

    // 根目录放一个与 reports 无关的未知条目（同目录的 SQLite DB、别的服务数据这一类）
    const sentinelAbs = join(reportsDir, 'unrelated-service.db')
    writeFileSync(sentinelAbs, 'do-not-touch')
    expect(storedFileCount()).toBe(3)

    const cf = await confirm(cookie, pv.json.previewId, pv.json.confirmationPhrase)
    expect(cf.status).toBe(200)
    expect(cf.json.result).toBe('succeeded')
    expect(cf.json.targetCount).toBe(2)
    // 响应不含哨兵、freedBytes 只计报告（128）
    expect(cf.json.targets).toHaveLength(2)
    expect(cf.json.freedBytes).toBe(128)

    expect(db.select().from(jobReports).all()).toHaveLength(0)
    expect(storedFileCount()).toBe(1) // 只剩哨兵——反证"继续 rm(root/*)"
    expect(readFileSync(sentinelAbs, 'utf8')).toBe('do-not-touch')
  })

  test('already_absent：文件已不在盘上 → 记 already_absent、行删除、释放 0', async () => {
    const proj = makeProject('cf-absent')
    const a = await upload(proj.token, payload(64))
    const cookie = await adminCookie()
    const pv = await preview(cookie)

    // 手工删掉 a 的文件（模拟存储漂移：行还在文件没了）
    const row = db.select().from(jobReports).where(eq(jobReports.id, a.json.reportId)).get()!
    rmSync(join(reportsDir, row.storagePath), { force: true })

    const cf = await confirm(cookie, pv.json.previewId, pv.json.confirmationPhrase)
    expect(cf.status).toBe(200)
    expect(cf.json.result).toBe('succeeded')
    expect(cf.json.alreadyAbsentCount).toBe(1)
    expect(cf.json.succeededCount).toBe(0)
    expect(cf.json.freedBytes).toBe(0)
    expect(db.select().from(jobReports).all()).toHaveLength(0)
  })

  test('释放字节来自 lstat 的实际文件大小，不是 DB 账面 sizeBytes（C5）', async () => {
    const proj = makeProject('cf-actual')
    // DB 账面 64 字节，但实际文件比它大（手工塞大文件）——freedBytes 必须取实际值。
    const a = await upload(proj.token, payload(64))
    const row = db.select().from(jobReports).where(eq(jobReports.id, a.json.reportId)).get()!
    writeFileSync(join(reportsDir, row.storagePath), 'x'.repeat(4096))
    const cookie = await adminCookie()
    const pv = await preview(cookie)

    const cf = await confirm(cookie, pv.json.previewId, pv.json.confirmationPhrase)
    expect(cf.status).toBe(200)
    expect(cf.json.freedBytes).toBe(4096) // 实际文件大小，不是 DB 的 64
    expect(db.select().from(jobReports).all()).toHaveLength(0)
  })
})

describe('confirm：校验失败路径（§㉞ 各失败原因指向不同下一步）', () => {
  test('预览过期 → 410 CLEANUP_PREVIEW_EXPIRED，什么都没删', async () => {
    const proj = makeProject('v-expired')
    await upload(proj.token, payload(64))
    const cookie = await adminCookie()
    const pv = await preview(cookie)

    // 把预览的过期时间改到过去，等价于"5 分钟过去了"
    db.update(reportCleanupPreviews).set({ expiresAt: now() - 1 }).where(eq(reportCleanupPreviews.id, pv.json.previewId)).run()

    const cf = await confirm(cookie, pv.json.previewId, pv.json.confirmationPhrase)
    expect(cf.status).toBe(410)
    expect(cf.json.code).toBe('CLEANUP_PREVIEW_EXPIRED')
    expect(db.select().from(jobReports).all()).toHaveLength(1)
    expect(storedFileCount()).toBe(1)
  })

  test('重复确认 → 409 CLEANUP_PREVIEW_CONSUMED，不二次删', async () => {
    const proj = makeProject('v-consumed')
    await upload(proj.token, payload(64))
    const cookie = await adminCookie()
    const pv = await preview(cookie)

    const first = await confirm(cookie, pv.json.previewId, pv.json.confirmationPhrase)
    expect(first.status).toBe(200)

    const second = await confirm(cookie, pv.json.previewId, pv.json.confirmationPhrase)
    expect(second.status).toBe(409)
    expect(second.json.code).toBe('CLEANUP_PREVIEW_CONSUMED')
    // 只有一条 run，没有二次执行的痕迹
    expect(db.select().from(reportCleanupRuns).all()).toHaveLength(1)
  })

  test('短语不匹配 → 400 CLEANUP_PHRASE_MISMATCH，什么都没删', async () => {
    const proj = makeProject('v-phrase')
    await upload(proj.token, payload(64))
    const cookie = await adminCookie()
    const pv = await preview(cookie)

    const cf = await confirm(cookie, pv.json.previewId, 'WRONG PHRASE')
    expect(cf.status).toBe(400)
    expect(cf.json.code).toBe('CLEANUP_PHRASE_MISMATCH')
    expect(db.select().from(jobReports).all()).toHaveLength(1)
    expect(storedFileCount()).toBe(1)
  })

  test('previewId 不存在 → 404 NOT_FOUND', async () => {
    const cf = await confirm(await adminCookie(), 'rcp_does_not_exist', 'DELETE 1 REPORTS')
    expect(cf.status).toBe(404)
    expect(cf.json.code).toBe('NOT_FOUND')
  })

  test('readonly 会话 confirm → 403，数据原封未动', async () => {
    const proj = makeProject('v-ro')
    await upload(proj.token, payload(64))
    const cookie = await adminCookie()
    const pv = await preview(cookie)

    const cf = await confirm(await readonlyCookie(), pv.json.previewId, pv.json.confirmationPhrase)
    expect(cf.status).toBe(403)
    expect(cf.json.code).toBe('ROLE_FORBIDDEN')
    expect(db.select().from(jobReports).all()).toHaveLength(1)
    expect(storedFileCount()).toBe(1)
  })
})

describe('审计查询（§8.1 readonly 也能看）', () => {
  test('confirm 后能查到 run 汇总与逐 target 明细；readonly 可读', async () => {
    const proj = makeProject('audit')
    await upload(proj.token, payload(100))
    await upload(proj.token, payload(200))
    const cookie = await adminCookie()
    const pv = await preview(cookie)
    const cf = await confirm(cookie, pv.json.previewId, pv.json.confirmationPhrase)
    expect(cf.status).toBe(200)

    const roCookie = await readonlyCookie()
    const list = (await (await app.request('/api/reports/cleanup-runs', { headers: { Cookie: roCookie } })).json()) as {
      items: { runId: string; targetCount: number; succeededCount: number; freedBytes: number }[]
    }
    expect(list.items).toHaveLength(1)
    expect(list.items[0]!.runId).toBe(cf.json.runId)
    expect(list.items[0]!.targetCount).toBe(2)
    expect(list.items[0]!.succeededCount).toBe(2)
    expect(list.items[0]!.freedBytes).toBe(300)

    const detail = (await (await app.request(`/api/reports/cleanup-runs/${cf.json.runId}`, { headers: { Cookie: roCookie } })).json()) as {
      targets: { reportId: string; result: string; actualFreedBytes: number }[]
    }
    expect(detail.targets).toHaveLength(2)
    expect(detail.targets.every((t) => t.result === 'succeeded')).toBe(true)
    expect(detail.targets.map((t) => t.actualFreedBytes).sort((a, b) => a - b)).toEqual([100, 200])
  })

  test('不存在的 run → 404', async () => {
    const res = await app.request('/api/reports/cleanup-runs/rcr_nope', { headers: { Cookie: await adminCookie() } })
    expect(res.status).toBe(404)
  })
})
