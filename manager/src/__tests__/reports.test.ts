// manager/src/__tests__/reports.test.ts —— 客户端日志上传（2026-08-27）
//
// 【这份测试要钉住什么】不是"接口能通"，而是四件一旦静默失效就没人会发现的事：
//   ① 限额真的会拒（超过单份上限 → 413，且**半截文件不留在盘上**）；
//   ② 总容量到顶时的行为是"说得出来"的（先清最老的再收；清完仍装不下才 507，
//      并且这一份自己也不留下垃圾）——用户点名要求"不要静默丢弃新上传"；
//   ③ 保留期到点真的会清（行没了、文件也没了）；
//   ④ **project 隔离**：一个 project token 只能上传/读取自己 project 的 report。
//
// 【怎么造数据】限额的真值是 200MB/200GB（lib/constants.ts，用户拍板不可改），测试用
// `Config.reportMaxBytes/reportTotalCapBytes/reportRetentionMs` 注入小值——注入口存在的
// 唯一理由就是这个（见 lib/config.ts 那段注释）。真值本身另有一条测试直接断言常量，
// 防止"测试里改小了 → 生产也跟着被改小"这种最难发现的弱化。

import type Database from 'better-sqlite3'
import { eq } from 'drizzle-orm'
import type { Hono } from 'hono'
import { existsSync, mkdirSync, readFileSync, readdirSync, rmSync, symlinkSync, writeFileSync } from 'node:fs'
import { dirname } from 'node:path'
import { homedir } from 'node:os'
import { mkdtemp, rm } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { afterEach, beforeEach, describe, expect, test, vi } from 'vitest'
import { createApp } from '../app.ts'
import { closeDb, openDb, type Db } from '../db/client.ts'
import { jobReports, jobs as jobsTable, projects as projectsTable, tokens as tokensTable } from '../db/schema.ts'
import type { Config } from '../lib/config.ts'
import { REPORT_MAX_BYTES, REPORT_RETENTION_MS, REPORT_TOTAL_CAP_BYTES } from '../lib/constants.ts'
import { clearAllReports, describeReportsDiskCheck, readNetworkDiagnosis } from '../lib/report-store.ts'
import { gzipSync } from 'node:zlib'
import { hashToken } from '../lib/token.ts'
import { now } from '../lib/time.ts'

const BOOTSTRAP_KEY = 'test-bootstrap-key'

// 测试注入的小限额：单份 1 KiB、总量 3 KiB、保留 1 小时。
const TEST_MAX = 1024
const TEST_CAP = 3 * 1024
const TEST_RETENTION = 60 * 60 * 1000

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
    // 清空接口的 opt-in 开关（2026-08-29 复核加固）：默认 true 让本文件既有的清空用例
    // 照常跑；"不开 = 404"的专用用例单独 rebuild 关掉它。
    reportsAllowClear: true,
    reportMaxBytes: TEST_MAX,
    reportTotalCapBytes: TEST_CAP,
    reportRetentionMs: TEST_RETENTION,
    ...overrides,
  }
}

/** 换一份 config 重新装配 app（用于"未配置存储目录"这条分支）。 */
function rebuild(config: Config) {
  ;({ app } = createApp(db, config))
}

beforeEach(async () => {
  const opened = openDb(':memory:')
  sqlite = opened.sqlite
  db = opened.db
  reportsDir = await mkdtemp(join(tmpdir(), 'forge-reports-test-'))
  rebuild(makeConfig())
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

/** 直接插一行 job（提交主链路不是这份测试的对象，走 HTTP 提交只会引入无关的 runner 依赖）。 */
function makeJob(projectId: string, jobId: string, hostname = 'mbp-m5') {
  db.insert(jobsTable)
    .values({
      id: jobId,
      projectId,
      project: 'proj',
      submittedByHostname: hostname,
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

async function upload(token: string, bytes: Uint8Array, headers: Record<string, string> = {}) {
  const res = await app.request('/v1/reports', {
    method: 'POST',
    headers: { Authorization: `Bearer ${token}`, 'Content-Type': 'application/gzip', ...headers },
    body: bytes,
  })
  const text = await res.text()
  return { status: res.status, json: text.length > 0 ? JSON.parse(text) : null }
}

function payload(size: number, fill = 0x41): Uint8Array {
  return new Uint8Array(size).fill(fill)
}

/** 存储目录里现存的包体文件数——**递归**数（2026-08-30 起报告在 `objects/YYYY-MM-DD/` 下，
 * 不再一层就到底；递归数跟"布局层数"解耦，布局切换不会悄悄改这个计数口径）。 */
function storedFileCount(): number {
  let n = 0
  const walk = (dir: string) => {
    for (const e of readdirSync(dir, { withFileTypes: true })) {
      if (e.isDirectory()) walk(join(dir, e.name))
      else if (e.isFile()) n += 1
    }
  }
  if (existsSync(reportsDir)) walk(reportsDir)
  return n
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

describe('POST /v1/reports —— 上传与往返', () => {
  test('带 jobId 上传 → 201，GET 原样取回同一份字节', async () => {
    const proj = makeProject('a')
    const jobId = makeJob(proj.projectId, 'job_a1')

    const bytes = payload(300, 0x5a)
    const up = await upload(proj.token, bytes, { 'X-Forge-Job-Id': jobId, 'X-Forge-Client-Endpoint-Id': 'ep-abc' })
    expect(up.status).toBe(201)
    expect(up.json.reportId).toMatch(/^rpt_/)
    expect(up.json.jobId).toBe(jobId)
    expect(up.json.sizeBytes).toBe(300)
    expect(typeof up.json.createdAt).toBe('number')

    const res = await app.request(`/v1/reports/${up.json.reportId}`, { headers: { Authorization: `Bearer ${proj.token}` } })
    expect(res.status).toBe(200)
    expect(res.headers.get('content-type')).toBe('application/gzip')
    expect(new Uint8Array(await res.arrayBuffer())).toEqual(bytes)
  })

  test('🔴 X-Forge-Client-Endpoint-Id 真的会落库并出现在 /api/reports（生产上它全表 NULL）', async () => {
    // 【为什么专门钉这一条】2026-08-27 直连生产库查全表：`client_endpoint_id` **每一行都是
    // NULL**，而 `hostname` 都填上了。查下来 manager 侧并没有错——`routes/reports.ts` 一直
    // 读这个 header——**是客户端从来没发过它**（`crates/forge-client` 只发 X-Forge-Job-Id 和
    // X-Forge-Client-Hostname）。原来的测试虽然在请求里带了这个 header，却**只断言了 201**，
    // 没有断言它落到哪去了：于是"manager 这一侧到底通不通"这件事，在库里全是 NULL 的时候
    // 谁也说不清。这条把它变成可证伪的：header 给了就必须查得到。
    //
    // ⚠️ 信任级别：它和 hostname 一样是**客户端自报**的，可伪造。这条只保证"传了就存得下来"，
    // 不保证"它真的是那台机器"——后者要走 network_endpoints 的 challenge/bind，见 TODO.md。
    const proj = makeProject('a')
    const endpointId = 'a'.repeat(64)
    const up = await upload(proj.token, payload(64), { 'X-Forge-Client-Endpoint-Id': endpointId })
    expect(up.status).toBe(201)

    const row = db.select().from(jobReports).where(eq(jobReports.id, up.json.reportId)).get()!
    expect(row.clientEndpointId).toBe(endpointId)

    const cookie = await adminCookie()
    const list = (await (await app.request('/api/reports', { headers: { Cookie: cookie } })).json()) as {
      items: { reportId: string; clientEndpointId: string | null }[]
    }
    expect(list.items.find((i) => i.reportId === up.json.reportId)?.clientEndpointId).toBe(endpointId)
  })

  test('不发这个 header → 落库为 null（不是空串，也不编一个值出来）', async () => {
    // 这是生产上每一行的真实形态。留着它是为了让 NULL 成为一个**被测试覆盖的已知状态**，
    // 而不是一个没人解释得清的空值。
    const proj = makeProject('a')
    const up = await upload(proj.token, payload(64))
    const row = db.select().from(jobReports).where(eq(jobReports.id, up.json.reportId)).get()!
    expect(row.clientEndpointId).toBeNull()
  })

  test('没有 jobId 也能传（register 失败这类场景根本还没有 job）', async () => {
    const proj = makeProject('a')
    const up = await upload(proj.token, payload(50))
    expect(up.status).toBe(201)
    expect(up.json.jobId).toBeNull()
    expect(storedFileCount()).toBe(1)
  })

  test('空 body → 400 INVALID_BODY，且不在盘上留空文件', async () => {
    const proj = makeProject('a')
    const up = await upload(proj.token, payload(0))
    expect(up.status).toBe(400)
    expect(up.json.code).toBe('INVALID_BODY')
    expect(storedFileCount()).toBe(0)
  })

  test('GET /v1/jobs/:jobId/reports 列出该 job 的报告（含 hostname，缺省回落到 job 的提交主机名）', async () => {
    const proj = makeProject('a')
    const jobId = makeJob(proj.projectId, 'job_a1', 'mbp-m5')
    await upload(proj.token, payload(10), { 'X-Forge-Job-Id': jobId })
    await upload(proj.token, payload(20), { 'X-Forge-Job-Id': jobId, 'X-Forge-Client-Hostname': 'other-mac' })

    const res = await app.request(`/v1/jobs/${jobId}/reports`, { headers: { Authorization: `Bearer ${proj.token}` } })
    expect(res.status).toBe(200)
    const items = (await res.json()) as { reportId: string; sizeBytes: number; hostname: string | null }[]
    expect(items).toHaveLength(2)
    expect(items.map((i) => i.hostname).sort()).toEqual(['mbp-m5', 'other-mac'])
  })
})

describe('限额（用户拍板的三个数字）', () => {
  test('生产限额常量就是 200MB / 200GB / 7 天——测试注入的小值不得改变生产取值', () => {
    // 这条防的是"为了让测试好写，把生产常量也一起改小"这类静默弱化。
    expect(REPORT_MAX_BYTES).toBe(200 * 1024 * 1024)
    expect(REPORT_TOTAL_CAP_BYTES).toBe(200 * 1024 * 1024 * 1024)
    expect(REPORT_RETENTION_MS).toBe(7 * 24 * 60 * 60 * 1000)
  })

  test('超过单份上限 → 413 REPORT_TOO_LARGE，且半截文件不留在盘上、DB 无行', async () => {
    const proj = makeProject('a')
    const up = await upload(proj.token, payload(TEST_MAX + 1))
    expect(up.status).toBe(413)
    expect(up.json.code).toBe('REPORT_TOO_LARGE')
    expect(storedFileCount()).toBe(0)
    expect(db.select().from(jobReports).all()).toHaveLength(0)
  })

  test('恰好等于单份上限 → 收下（边界是 ≤ 不是 <）', async () => {
    const proj = makeProject('a')
    const up = await upload(proj.token, payload(TEST_MAX))
    expect(up.status).toBe(201)
    expect(up.json.sizeBytes).toBe(TEST_MAX)
  })

  test('总容量到顶 → 先清最老的再收新的（不静默丢弃新上传），被清掉的那份下载即 404', async () => {
    const proj = makeProject('a')
    // 三份 1 KiB 正好填满 3 KiB 的总容量上限。
    const first = await upload(proj.token, payload(TEST_MAX, 0x31))
    const second = await upload(proj.token, payload(TEST_MAX, 0x32))
    const third = await upload(proj.token, payload(TEST_MAX, 0x33))
    expect([first.status, second.status, third.status]).toEqual([201, 201, 201])
    expect(storedFileCount()).toBe(3)

    // 第四份进来：装不下 → 淘汰最老的那一份（first），新的照收。
    const fourth = await upload(proj.token, payload(TEST_MAX, 0x34))
    expect(fourth.status).toBe(201)

    const remaining = db.select().from(jobReports).all().map((r) => r.id)
    expect(remaining).not.toContain(first.json.reportId)
    expect(remaining).toContain(fourth.json.reportId)
    expect(storedFileCount()).toBe(3) // 总量始终不超上限：删一份、收一份

    const gone = await app.request(`/v1/reports/${first.json.reportId}`, { headers: { Authorization: `Bearer ${proj.token}` } })
    expect(gone.status).toBe(404)
  })

  test('清完最老的仍装不下 → 507 REPORT_STORAGE_FULL，且这一份自己也不留垃圾', async () => {
    const proj = makeProject('a')
    // 单份上限抬到 4 KiB、总容量仍是 3 KiB：一份 2 KiB 的包合法但永远装不进总容量。
    rebuild(makeConfig({ reportMaxBytes: 4 * 1024, reportTotalCapBytes: 1024 }))
    const up = await upload(proj.token, payload(2048))
    expect(up.status).toBe(507)
    expect(up.json.code).toBe('REPORT_STORAGE_FULL')
    expect(storedFileCount()).toBe(0)
    expect(db.select().from(jobReports).all()).toHaveLength(0)
  })
})

describe('保留期', () => {
  test('过期的报告在下一次上传时被清掉（行没了，文件也没了）', async () => {
    const proj = makeProject('a')
    const old = await upload(proj.token, payload(100))
    expect(old.status).toBe(201)
    const oldRow = db.select().from(jobReports).where(eq(jobReports.id, old.json.reportId)).get()!
    const oldAbs = join(reportsDir, oldRow.storagePath)
    expect(existsSync(oldAbs)).toBe(true)

    // 把这一份的过期时间改到过去（等价于"7 天过去了"，不需要真的等）。
    db.update(jobReports).set({ expiresAt: now() - 1 }).where(eq(jobReports.id, old.json.reportId)).run()

    const fresh = await upload(proj.token, payload(100))
    expect(fresh.status).toBe(201)
    expect(db.select().from(jobReports).where(eq(jobReports.id, old.json.reportId)).get()).toBeUndefined()
    expect(existsSync(oldAbs)).toBe(false)
  })

  test('未过期的报告不会被顺手清掉', async () => {
    const proj = makeProject('a')
    const keep = await upload(proj.token, payload(100))
    await upload(proj.token, payload(100))
    expect(db.select().from(jobReports).where(eq(jobReports.id, keep.json.reportId)).get()).toBeDefined()
  })

  test('expiresAt = createdAt + 保留期（注入值生效，不是写死 7 天）', async () => {
    const proj = makeProject('a')
    const up = await upload(proj.token, payload(10))
    const row = db.select().from(jobReports).where(eq(jobReports.id, up.json.reportId)).get()!
    expect(row.expiresAt - row.createdAt).toBe(TEST_RETENTION)
  })
})

describe('project 隔离（一个 project token 只能碰自己 project 的东西）', () => {
  test('拿别的 project 的 jobId 上传 → 404 JOB_NOT_FOUND，且什么都不落盘', async () => {
    const a = makeProject('a')
    const b = makeProject('b')
    const jobA = makeJob(a.projectId, 'job_a1')

    const up = await upload(b.token, payload(100), { 'X-Forge-Job-Id': jobA })
    expect(up.status).toBe(404)
    expect(up.json.code).toBe('JOB_NOT_FOUND')
    expect(storedFileCount()).toBe(0)
    expect(db.select().from(jobReports).all()).toHaveLength(0)
  })

  test('不存在的 jobId 上传 → 404 JOB_NOT_FOUND（不悄悄当成"没有 jobId"收下）', async () => {
    const a = makeProject('a')
    const up = await upload(a.token, payload(100), { 'X-Forge-Job-Id': 'job_nope' })
    expect(up.status).toBe(404)
    expect(up.json.code).toBe('JOB_NOT_FOUND')
  })

  test('下载别的 project 的 report → 404 NOT_FOUND（不是 403，不泄露存在性）', async () => {
    const a = makeProject('a')
    const b = makeProject('b')
    const up = await upload(a.token, payload(100))

    const res = await app.request(`/v1/reports/${up.json.reportId}`, { headers: { Authorization: `Bearer ${b.token}` } })
    expect(res.status).toBe(404)
    expect(((await res.json()) as { code: string }).code).toBe('NOT_FOUND')

    // 自己拿得到——证明上面那条 404 是隔离生效，不是这份报告本来就坏了（反证）。
    const mine = await app.request(`/v1/reports/${up.json.reportId}`, { headers: { Authorization: `Bearer ${a.token}` } })
    expect(mine.status).toBe(200)
  })

  test('列别的 project 的 job 的报告 → 404 JOB_NOT_FOUND', async () => {
    const a = makeProject('a')
    const b = makeProject('b')
    const jobA = makeJob(a.projectId, 'job_a1')
    await upload(a.token, payload(100), { 'X-Forge-Job-Id': jobA })

    const res = await app.request(`/v1/jobs/${jobA}/reports`, { headers: { Authorization: `Bearer ${b.token}` } })
    expect(res.status).toBe(404)
    expect(((await res.json()) as { code: string }).code).toBe('JOB_NOT_FOUND')
  })

  test('无 token / 错 token → 401 BAD_TOKEN', async () => {
    const noAuth = await app.request('/v1/reports', { method: 'POST', body: payload(10) })
    expect(noAuth.status).toBe(401)
    const bad = await upload('fgp_not_a_real_token', payload(10))
    expect(bad.status).toBe(401)
    expect(bad.json.code).toBe('BAD_TOKEN')
  })
})

describe('存储目录未配置', () => {
  test('POST /v1/reports → 503 REPORT_STORAGE_UNCONFIGURED（明确拒绝，不是静默丢弃）', async () => {
    const proj = makeProject('a')
    rebuild(makeConfig({ reportsDir: undefined }))
    const up = await upload(proj.token, payload(10))
    expect(up.status).toBe(503)
    expect(up.json.code).toBe('REPORT_STORAGE_UNCONFIGURED')
  })

  test('/api/reports 列表明确标出 configured=false（"一条都没有"不该被读成"大家都没传"）', async () => {
    rebuild(makeConfig({ reportsDir: undefined }))
    const cookie = await adminCookie()
    const res = await app.request('/api/reports', { headers: { Cookie: cookie } })
    expect(res.status).toBe(200)
    const json = (await res.json()) as { items: unknown[]; storage: { configured: boolean } }
    expect(json.storage.configured).toBe(false)
    expect(json.items).toHaveLength(0)
  })
})

describe('全局 5MiB body-limit 的豁免只开给 POST /v1/reports', () => {
  test('上传 6MiB 的报告不被全局 body-limit 打回（走自己的 200MB 上限）', async () => {
    const proj = makeProject('a')
    rebuild(makeConfig({ reportMaxBytes: 8 * 1024 * 1024, reportTotalCapBytes: 32 * 1024 * 1024 }))
    const up = await upload(proj.token, payload(6 * 1024 * 1024))
    expect(up.status).toBe(201)
    expect(up.json.sizeBytes).toBe(6 * 1024 * 1024)
  })

  test('别的路由仍然被全局 body-limit 拦住（豁免没有被开成"全局失效"）', async () => {
    const proj = makeProject('a')
    const huge = 'x'.repeat(6 * 1024 * 1024)
    const res = await app.request('/v1/builds', {
      method: 'POST',
      headers: { Authorization: `Bearer ${proj.token}`, 'Content-Type': 'application/json' },
      body: JSON.stringify({ project: 'proj', command: [huge], artifacts: [], imageTag: 't', config: {} }),
    })
    expect(res.status).toBe(413)
    expect(((await res.json()) as { code: string }).code).toBe('TOO_LARGE')
  })
})

describe('/api/reports（管理页，sessionAuth）', () => {
  test('列表 + 按 jobId 过滤 + 用量摘要', async () => {
    const a = makeProject('a')
    const b = makeProject('b')
    const jobA = makeJob(a.projectId, 'job_a1')
    makeJob(b.projectId, 'job_b1')
    await upload(a.token, payload(100), { 'X-Forge-Job-Id': jobA })
    await upload(b.token, payload(200), { 'X-Forge-Job-Id': 'job_b1' })

    const cookie = await adminCookie()
    const all = (await (await app.request('/api/reports', { headers: { Cookie: cookie } })).json()) as {
      items: { reportId: string; jobId: string | null; sizeBytes: number }[]
      storage: { configured: boolean; usedBytes: number; capBytes: number }
    }
    // admin 视角看得到所有 project 的报告（隔离边界在 /v1 那侧）。
    expect(all.items).toHaveLength(2)
    expect(all.storage).toMatchObject({ configured: true, usedBytes: 300, capBytes: TEST_CAP })

    const filtered = (await (await app.request(`/api/reports?jobId=${jobA}`, { headers: { Cookie: cookie } })).json()) as {
      items: { jobId: string | null }[]
    }
    expect(filtered.items).toHaveLength(1)
    expect(filtered.items[0]!.jobId).toBe(jobA)
  })

  test('下载拿到原样字节；删除后文件与行都消失', async () => {
    const a = makeProject('a')
    const bytes = payload(128, 0x7a)
    const up = await upload(a.token, bytes)
    const cookie = await adminCookie()

    const dl = await app.request(`/api/reports/${up.json.reportId}`, { headers: { Cookie: cookie } })
    expect(dl.status).toBe(200)
    expect(new Uint8Array(await dl.arrayBuffer())).toEqual(bytes)

    const del = await app.request(`/api/reports/${up.json.reportId}`, { method: 'DELETE', headers: { Cookie: cookie } })
    expect(del.status).toBe(200)
    expect(db.select().from(jobReports).all()).toHaveLength(0)
    expect(storedFileCount()).toBe(0)
  })

  test('readonly 会话不能删（403 ROLE_FORBIDDEN），但能看能下载', async () => {
    const a = makeProject('a')
    const up = await upload(a.token, payload(64))
    const cookie = await readonlyCookie()

    const list = await app.request('/api/reports', { headers: { Cookie: cookie } })
    expect(list.status).toBe(200)
    const dl = await app.request(`/api/reports/${up.json.reportId}`, { headers: { Cookie: cookie } })
    expect(dl.status).toBe(200)

    const del = await app.request(`/api/reports/${up.json.reportId}`, { method: 'DELETE', headers: { Cookie: cookie } })
    expect(del.status).toBe(403)
    expect(((await del.json()) as { code: string }).code).toBe('ROLE_FORBIDDEN')
    expect(db.select().from(jobReports).all()).toHaveLength(1)
  })

  test('未登录访问 /api/reports → 401（不能拿 project token 走管理页）', async () => {
    const a = makeProject('a')
    expect((await app.request('/api/reports')).status).toBe(401)
    const withProjectToken = await app.request('/api/reports', { headers: { Authorization: `Bearer ${a.token}` } })
    expect(withProjectToken.status).toBe(401)
  })
})

describe('启动时的盘容量自检（"磁盘写满时才被发现"的早期信号）', () => {
  // 总容量上限是**软上限**：只在 manager 自己的账本上生效。盘比上限小的时候，"清最老的"
  // 永远轮不到触发，先撑爆的是盘——而报告目录常与 SQLite 同卷，盘满会连带写不进库。
  // 判断抽成纯函数就是为了能测（造一个 300GB 的盘不现实）。
  test('盘比总容量上限小 → warn，并说出后果和下一步', () => {
    const r = describeReportsDiskCheck({ totalBytes: 100 * 2 ** 30, freeBytes: 80 * 2 ** 30, capBytes: 200 * 2 ** 30 })
    expect(r.level).toBe('warn')
    expect(r.message).toContain('FORGE_REPORTS_DIR')
  })

  test('盘足够大 → ok', () => {
    const r = describeReportsDiskCheck({ totalBytes: 500 * 2 ** 30, freeBytes: 400 * 2 ** 30, capBytes: 200 * 2 ** 30 })
    expect(r.level).toBe('ok')
  })

  test('读不到容量 → unknown，而不是假装没问题', () => {
    const r = describeReportsDiskCheck({ totalBytes: null, freeBytes: null, capBytes: 200 * 2 ** 30 })
    expect(r.level).toBe('unknown')
  })
})

describe('存储布局（2026-08-30 切换 objects/ 命名空间，旧行继续按旧 storagePath 读/删）', () => {
  test('新上传：storagePath 用 objects/YYYY-MM-DD/<id>.gz，文件真落在该路径，下载/删除都按它走', async () => {
    const proj = makeProject('layout-new')
    const up = await upload(proj.token, payload(64, 0x6e))
    expect(up.status).toBe(201)

    const row = db.select().from(jobReports).where(eq(jobReports.id, up.json.reportId)).get()!
    // ① 落库格式必须带 objects/ 前缀（同一值既写盘又落库，见 reportRelPath 注释）
    expect(row.storagePath).toMatch(/^objects\/\d{4}-\d{2}-\d{2}\/rpt_[A-Za-z0-9_-]+\.gz$/)
    // ② 物理文件确实在那个相对路径（绝对路径由 reportAbsPath 解析，这里并排打 DB 值 + 磁盘事实）
    const abs = join(reportsDir, row.storagePath)
    expect(existsSync(abs)).toBe(true)

    // ③ 下载走的是 storagePath（不是另拼一份路径）
    const cookie = await adminCookie()
    const dl = await app.request(`/api/reports/${up.json.reportId}`, { headers: { Cookie: cookie } })
    expect(dl.status).toBe(200)
    expect(new Uint8Array(await dl.arrayBuffer())).toEqual(payload(64, 0x6e))

    // ④ 删除也走 storagePath
    const del = await app.request(`/api/reports/${up.json.reportId}`, { method: 'DELETE', headers: { Cookie: cookie } })
    expect(del.status).toBe(200)
    expect(existsSync(abs)).toBe(false)
    expect(db.select().from(jobReports).where(eq(jobReports.id, up.json.reportId)).get()).toBeUndefined()
  })

  test('旧布局行（storagePath 无 objects/ 前缀）：下载/删除仍按库里的旧值走，不需要数据迁移', async () => {
    const proj = makeProject('layout-old')
    // 手工造一条"升级前"的行：storagePath 是旧格式 YYYY-MM-DD/<id>.gz
    const oldPath = '2020-01-01/rpt_oldlayout.gz'
    const oldId = 'rpt_oldlayout'
    const absOld = join(reportsDir, oldPath)
    mkdirSync(dirname(absOld), { recursive: true })
    writeFileSync(absOld, 'legacy-bytes')
    db.insert(jobReports)
      .values({ id: oldId, projectId: proj.projectId, jobId: null, sizeBytes: 12, storagePath: oldPath, createdAt: now(), expiresAt: now() + 86_400_000 })
      .run()

    const cookie = await adminCookie()
    const dl = await app.request(`/api/reports/${oldId}`, { headers: { Cookie: cookie } })
    expect(dl.status).toBe(200)
    expect(await dl.text()).toBe('legacy-bytes')

    const del = await app.request(`/api/reports/${oldId}`, { method: 'DELETE', headers: { Cookie: cookie } })
    expect(del.status).toBe(200)
    expect(existsSync(absOld)).toBe(false)
    expect(db.select().from(jobReports).where(eq(jobReports.id, oldId)).get()).toBeUndefined()
  })
})

describe('DELETE /api/reports —— 一键清空（2026-08-29，管理页「清空全部」按钮）', () => {
  test('DB 行与受管文件都清空，未知条目（孤儿/哨兵）逐字节保留，存储目录本身保留', async () => {
    const proj = makeProject('clear-all')
    makeJob(proj.projectId, 'job_ca1')
    await upload(proj.token, payload(64))
    await upload(proj.token, payload(64))
    // 一个"未知条目"：磁盘上有、DB 里没有（历史漂移/写一半崩溃的残留，或压根不属于 reports
    // 的东西）。2026-08-30 docs/design/19 起，清空是**目标驱动**（只删 DB 行指向的文件），
    // 不再 readdir+rm(root/*)——这个未知条目必须**逐字节保留**，否则就是 C6 描述的"删除范围
    // 由目录宽度决定，不由受管清单决定"。它的处置走独立的孤儿盘点机制（§6.2，阶段 1 步骤 5，
    // 不在本次改动范围）。
    const orphanDay = new Date().toISOString().slice(0, 10)
    mkdirSync(join(reportsDir, orphanDay), { recursive: true })
    const orphanAbs = join(reportsDir, orphanDay, 'rpt_orphan.gz')
    writeFileSync(orphanAbs, 'orphan-bytes')
    expect(db.select().from(jobReports).all()).toHaveLength(2)
    expect(storedFileCount()).toBe(3)

    const res = await app.request('/api/reports', {
      method: 'DELETE',
      headers: { Cookie: await adminCookie() },
    })
    expect(res.status).toBe(200)
    const json = (await res.json()) as { deleted: number; freedBytes: number; failed: number }
    expect(json.deleted).toBe(2)
    expect(json.freedBytes).toBe(128)
    expect(json.failed).toBe(0)

    // DB 清空、受管文件消失，但未知条目逐字节仍在（反证 C6：不是 rm(root/*)）。
    expect(db.select().from(jobReports).all()).toHaveLength(0)
    expect(storedFileCount()).toBe(1)
    expect(readFileSync(orphanAbs, 'utf8')).toBe('orphan-bytes')
    expect(existsSync(reportsDir)).toBe(true) // 根目录本身保留（可能是挂载点）
  })

  test('清空后还能正常上传（根目录还在，上传路径不需要重新创建根）', async () => {
    const proj = makeProject('clear-then-upload')
    makeJob(proj.projectId, 'job_ca2')
    await upload(proj.token, payload(32))
    await app.request('/api/reports', { method: 'DELETE', headers: { Cookie: await adminCookie() } })

    const again = await upload(proj.token, payload(48))
    expect(again.status).toBe(201)
    expect(storedFileCount()).toBe(1)
  })

  test('readonly 会话 403；未登录 401——清空前后数据都未被触碰（失败必须是无副作用）', async () => {
    const proj = makeProject('clear-guard')
    makeJob(proj.projectId, 'job_ca3')
    await upload(proj.token, payload(64))

    const anon = await app.request('/api/reports', { method: 'DELETE' })
    expect(anon.status).toBe(401)

    const ro = await app.request('/api/reports', {
      method: 'DELETE',
      headers: { Cookie: await readonlyCookie() },
    })
    expect(ro.status).toBe(403)
    expect((await ro.json() as { code: string }).code).toBe('ROLE_FORBIDDEN')

    // 两道闸都没碰数据
    expect(db.select().from(jobReports).all()).toHaveLength(1)
    expect(storedFileCount()).toBe(1)
  })

  test('不开 FORGE_REPORTS_ALLOW_CLEAR 时端点不存在（404 而非 403），数据原封未动', async () => {
    const proj = makeProject('clear-flag-off')
    makeJob(proj.projectId, 'job_ca4')
    await upload(proj.token, payload(64))
    rebuild(makeConfig({ reportsAllowClear: false }))

    const res = await app.request('/api/reports', {
      method: 'DELETE',
      headers: { Cookie: await adminCookie() },
    })
    expect(res.status).toBe(404) // 路由没注册——404，不是 403（403 会暗示"换个有权限的人就行"）

    // 数据原封未动
    expect(db.select().from(jobReports).all()).toHaveLength(1)
    expect(storedFileCount()).toBe(1)
  })

  test('开关开了也拒绝明显误配的根目录（/ 、$HOME、顶级目录）——拒绝信息说清原因', async () => {
    const proj = makeProject('clear-bad-root')
    makeJob(proj.projectId, 'job_ca5')
    await upload(proj.token, payload(64))

    for (const badRoot of ['/', homedir(), '/data']) {
      rebuild(makeConfig({ reportsDir: badRoot }))
      const res = await app.request('/api/reports', {
        method: 'DELETE',
        headers: { Cookie: await adminCookie() },
      })
      // 路由层前置检查把拒绝原因翻译进 ApiError（REPORT_STORAGE_UNCONFIGURED 的消息通道）
      expect(res.status).toBe(503)
      const text = await res.text()
      expect(text).toContain('拒绝清空')
      expect(text).toContain('报告目录')
    }

    // 正常形态的目录（两级深度，如 mkdtemp 出来的 /var/folders/.../forge-reports-test-xxx）
    // 不被误伤——前面的用例已经证明它能正常清空，这里不重复。
  })

  test('空库清空：0 条也是 200（幂等，不是错误）', async () => {
    const res = await app.request('/api/reports', {
      method: 'DELETE',
      headers: { Cookie: await adminCookie() },
    })
    expect(res.status).toBe(200)
    const json = (await res.json()) as { deleted: number; freedBytes: number }
    expect(json.deleted).toBe(0)
  })

  // 🔴 2026-08-29 reviewer 复核补（软链绕过，实跑复现非推理推演）：assertClearableRoot
  // 此前用 path.resolve 做字面判断，而 readdir/rm 走文件系统语义——目录软链被透明穿透。
  // 修法是 realpath 解引用后再跑三条判据。测试构造：link 的**字面路径**是安全的多级形态
  // （fakeapp/reports），**软链指向**的是 $HOME（会被第二条判据拦的目标）——只有解引用
  // 才看得到真实目标，字面判断会放行。
  test('软链绕过：link 字面安全但指向 $HOME → 解引用后按真实目标拒绝，不是按字面放行', async () => {
    const homeTarget = homedir()
    const linkParent = join(tmpdir(), `forge-symlink-test-${Date.now()}/fakeapp`)
    mkdirSync(linkParent, { recursive: true })
    const linkPath = join(linkParent, 'reports-link') // 字面上：/tmp/…/fakeapp/reports-link——多级"安全"形态
    symlinkSync(homeTarget, linkPath)

    try {
      const proj = makeProject('symlink-bypass')
      makeJob(proj.projectId, 'job_ca6')
      await upload(proj.token, payload(64))
      rebuild(makeConfig({ reportsDir: linkPath }))

      const res = await app.request('/api/reports', {
        method: 'DELETE',
        headers: { Cookie: await adminCookie() },
      })
      // realresolve 字面 → 放行（多级路径三条全过）；realpath 解引用 → $HOME → 拒绝
      expect(res.status).toBe(503)
      const text = await res.text()
      expect(text).toContain('拒绝清空')
      expect(text).toContain('用户主目录')
    } finally {
      rmSync(linkParent, { recursive: true, force: true })
    }
  })

  // 同机制的第二变体：软链指向顶级目录（深度 ≤1）→ 解引用后按深度拒绝。
  // 跨平台做法：直接在临时区域造一个一级子目录（不依赖 /tmp 在 macOS 是 /private/tmp 的
  // 软链这个实现细节），软链指向它。
  test('软链指向顶级目录 → 解引用后按深度 ≤1 拒绝', async () => {
    // 造一个字面深度为 1 的目录：直接用 tmpdir() 的父级（如 /var/folders 的爷爷 /private
    // 或 Linux 的 /tmp 的父 /）。不同平台形态不同，改为用 $HOME 的父目录——在 macOS 上
    // 是 /Users（深度 1），在 Linux 上是 /home（深度 1）。
    const topLevel = dirname(homedir()) // e.g., /Users 或 /home——深度 1
    const linkParent2 = join(tmpdir(), `forge-symlink-top-${Date.now()}/fakeapp`)
    mkdirSync(linkParent2, { recursive: true })
    const linkPath2 = join(linkParent2, 'reports-link')
    symlinkSync(topLevel, linkPath2)

    try {
      const proj = makeProject('symlink-top')
      makeJob(proj.projectId, 'job_ca7')
      await upload(proj.token, payload(64))
      rebuild(makeConfig({ reportsDir: linkPath2 }))

      const res = await app.request('/api/reports', {
        method: 'DELETE',
        headers: { Cookie: await adminCookie() },
      })
      expect(res.status).toBe(503)
      const text = await res.text()
      expect(text).toContain('拒绝清空')
      expect(text).toContain('顶级目录')
    } finally {
      rmSync(linkParent2, { recursive: true, force: true })
    }
  })

  // 🔴 纵深防御的直调测试（2026-08-29 reviewer 发现 00ec394 的 await 漏掉后要求补）：
  // clearAllReports 内部也调 assertClearableRoot，但此前**没有任何测试直接调用过这条
  // 路径**（两条 HTTP 测试都走路由层的前置检查，路由先拒绝了就到不了 store 内部）。
  // 后果：async 化后 store 内部漏了 await，纵深防御变成死代码——两条软链测试全绿、
  // 诱饵照样被删（reviewer 真实复现）。这条测试绕过 HTTP 路由直调 clearAllReports，
  // 构造 reviewer 同款诱饵，断言纵深防御真的拦得住。
  test('纵深防御直调：绕过 HTTP 路由直接调 clearAllReports，软链指向 $HOME → 诱饵不被删', async () => {
    // 构造诱饵：$HOME 下一个看起来重要的文件（不是真的放 $HOME，放一个软链指向
    // $HOME 的路径——clearAllReports 的 realpath 会解引用到 $HOME → 拒绝）
    const homeTarget = homedir()
    const linkParent = join(tmpdir(), `forge-defense-test-${Date.now()}/fakeapp`)
    mkdirSync(linkParent, { recursive: true })
    const linkPath = join(linkParent, 'reports-link')
    symlinkSync(homeTarget, linkPath)

    try {
      // 直调 clearAllReports（不经过 HTTP 路由——路由层的前置检查是第一道闸，
      // 这里测的是 store 内部那道第二道闸）
      await expect(clearAllReports(db, linkPath)).rejects.toThrow('拒绝清空')
    } finally {
      rmSync(linkParent, { recursive: true, force: true })
    }
  })
})

// ─────────────────────────────────────────────────────────────────────────────
// 包内 meta.json.network_diagnosis（T5，2026-09-14）
//
// 【这份测试要钉住什么】不是"字段能读出来"，而是三件一旦静默失效就没人会发现的事：
//   ① **旧版本客户端的包**（meta.json 里没有这个字段）落库是 NULL，不是空串——页面上要把
//      "旧版本没这项记录"与"有记录"分开说，落成空串就再也分不开了；
//   ② **读不懂的包不能让上传失败**：包不是 gzip、没有 meta.json、meta.json 不是 JSON——
//      三种都要落 NULL 且上传照常 201（解析只是附加信息，报告本体早已落盘成功）；
//   ③ 扫不完时有预算上限（损坏/异常构造的 gzip 不能让单实例 manager 无限解压）。
//
// 【怎么造数据】按客户端同形的格式**真造**一个 tar + gzip（`crates/forge-client/src/report/
// bundle.rs` 打的就是这个：条目顺序 client.log → meta.json，GNU 头、512 字节对齐、两个全零
// 块收尾）。不用"随便一段 JSON 加个 gzip 壳"冒充——那会让解析器的 tar 走法永远不被真正跑到，
// 而它恰恰是最容易写错的一段（§74：实验输入必须来自生产同形，不能自己编一个更简单的）。

/** 造一个 ustar 头 + 按 512 对齐的数据块。 */
function tarEntry(name: string, content: Buffer): Buffer {
  const header = Buffer.alloc(512)
  header.write(name, 0, 'utf8')
  header.write('0000644\0', 100, 'ascii')
  header.write('0000000\0', 108, 'ascii')
  header.write('0000000\0', 116, 'ascii')
  header.write(`${content.length.toString(8).padStart(11, '0')}\0`, 124, 'ascii')
  header.write('00000000000\0', 136, 'ascii')
  header.write('        ', 148, 'ascii') // 校验和先填空格，算完再写回
  header.write('0', 156, 'ascii')
  header.write('ustar\0', 257, 'ascii')
  header.write('00', 263, 'ascii')
  let sum = 0
  for (const b of header) sum += b
  header.write(`${sum.toString(8).padStart(6, '0')}\0 `, 148, 'ascii')
  const padded = Buffer.alloc(Math.ceil(content.length / 512) * 512)
  content.copy(padded)
  return Buffer.concat([header, padded])
}

/** tar + gzip。`metaNetworkDiagnosis === undefined` = 模拟"更早版本的 CLI"（meta.json 里没这个字段）。 */
function makeReportBundle(opts: { metaNetworkDiagnosis?: string | null; includeMeta?: boolean } = {}): Buffer {
  const meta: Record<string, unknown> = {
    invocations: [],
    in_progress: false,
    generated_at_ms: 1_700_000_000_000,
    client_log_caveat: '测试用说明',
  }
  if (opts.metaNetworkDiagnosis !== undefined) meta.network_diagnosis = opts.metaNetworkDiagnosis
  const entries = [tarEntry('client.log', Buffer.from('构建开始\n', 'utf8'))]
  if (opts.includeMeta !== false) entries.push(tarEntry('meta.json', Buffer.from(JSON.stringify(meta), 'utf8')))
  entries.push(Buffer.alloc(1024)) // 归档结束：两个全零块
  return gzipSync(Buffer.concat(entries))
}

describe('包内 meta.json.network_diagnosis（T5，2026-09-14）', () => {
  test('🔴 有字段 → 落库 + /api/reports 列表里直接能读到（页面不必下载整包）', async () => {
    const proj = makeProject('a')
    const diagnosis = 'LNP 自诊断：全部 2 个 relay 目标启动时 TCP 连接均被内核以 EHOSTUNREACH 拒绝'
    const up = await upload(proj.token, makeReportBundle({ metaNetworkDiagnosis: diagnosis }))
    expect(up.status).toBe(201)

    const row = db.select().from(jobReports).where(eq(jobReports.id, up.json.reportId)).get()!
    expect(row.networkDiagnosis).toBe(diagnosis)

    const cookie = await adminCookie()
    const list = (await (await app.request('/api/reports', { headers: { Cookie: cookie } })).json()) as {
      items: { reportId: string; networkDiagnosis: string | null }[]
    }
    expect(list.items.find((i) => i.reportId === up.json.reportId)?.networkDiagnosis).toBe(diagnosis)
  })

  test('🔴 更早版本的 CLI（meta.json 里没有这个字段）→ NULL，不是空串', async () => {
    // 【为什么这条最要紧】页面上"没有诊断记录"和"有诊断记录"必须能分开说。落成 '' 的话
    // 这两种情况在库里就再也分不开了（NULL 才携带"这个字段当时不存在"这个事实）。
    const proj = makeProject('a')
    const up = await upload(proj.token, makeReportBundle())
    expect(up.status).toBe(201)

    const row = db.select().from(jobReports).where(eq(jobReports.id, up.json.reportId)).get()!
    expect(row.networkDiagnosis).toBeNull()

    const cookie = await adminCookie()
    const list = (await (await app.request('/api/reports', { headers: { Cookie: cookie } })).json()) as {
      items: { reportId: string; networkDiagnosis: string | null }[]
    }
    expect(list.items.find((i) => i.reportId === up.json.reportId)?.networkDiagnosis).toBeNull()
  })

  test('字段是空串 → 也落 NULL（人工改过的包不该冒充"有结论"）', async () => {
    const proj = makeProject('a')
    const up = await upload(proj.token, makeReportBundle({ metaNetworkDiagnosis: '   ' }))
    expect(up.status).toBe(201)
    const row = db.select().from(jobReports).where(eq(jobReports.id, up.json.reportId)).get()!
    expect(row.networkDiagnosis).toBeNull()
  })

  test('🔴 包根本不是 gzip → 上传照样 201，字段落 NULL（解析失败不能影响上传）', async () => {
    // 这条是"诊断只是附加信息"这条边界的判据：解析器任何失败都不许把一次成功的上传变成失败。
    const proj = makeProject('a')
    const up = await upload(proj.token, payload(300, 0x7f))
    expect(up.status).toBe(201)

    const row = db.select().from(jobReports).where(eq(jobReports.id, up.json.reportId)).get()!
    expect(row.networkDiagnosis).toBeNull()
    // 报告本体照常在盘上、照常可下载——这才是"上传成功"的真正含义。
    const res = await app.request(`/v1/reports/${up.json.reportId}`, { headers: { Authorization: `Bearer ${proj.token}` } })
    expect(res.status).toBe(200)
    expect(new Uint8Array(await res.arrayBuffer())).toHaveLength(300)
  })

  test('gzip 合法但包里没有 meta.json → NULL（不是抛错）', async () => {
    const proj = makeProject('a')
    const up = await upload(proj.token, makeReportBundle({ includeMeta: false }))
    expect(up.status).toBe(201)
    const row = db.select().from(jobReports).where(eq(jobReports.id, up.json.reportId)).get()!
    expect(row.networkDiagnosis).toBeNull()
  })

  test('meta.json 不是合法 JSON → NULL', async () => {
    const proj = makeProject('a')
    const entries = [tarEntry('client.log', Buffer.from('x\n')), tarEntry('meta.json', Buffer.from('{不是 JSON')), Buffer.alloc(1024)]
    const up = await upload(proj.token, gzipSync(Buffer.concat(entries)))
    expect(up.status).toBe(201)
    const row = db.select().from(jobReports).where(eq(jobReports.id, up.json.reportId)).get()!
    expect(row.networkDiagnosis).toBeNull()
  })

  test('🔴 扫描预算用尽 → 放弃而不是无限解压（单实例 manager 不能被一个坏包拖住）', async () => {
    // 直调 store：真造一份包，然后给一个 1 字节的预算。判据是"返回 null 且不挂住"。
    const relPath = 'objects/2026-09-14/rpt_budget.gz'
    mkdirSync(join(reportsDir, 'objects/2026-09-14'), { recursive: true })
    writeFileSync(join(reportsDir, relPath), makeReportBundle({ metaNetworkDiagnosis: '结论' }))
    expect(await readNetworkDiagnosis(reportsDir, relPath, 1)).toBeNull()
    // 正对照：同样的文件、正常预算 → 读得出来（证明上面那个 null 是预算造成的，不是路径写错）
    expect(await readNetworkDiagnosis(reportsDir, relPath)).toBe('结论')
  })

  test('🔴 读不出来的包必须留 warn；而"旧版本 CLI 缺字段"必须静默（两种 NULL 不能都闷着）', async () => {
    // 【reviewer 2026-09-14 的 major】NULL 有 7 种成因，其中"缺字段"是正常历史数据（静默对），
    // 而"这份包读不出来"是真实可达的失败——最典型的是日志很大、解压后超过扫描预算那一份
    // （客户端只按压缩后 200MB 截断）。两者在页面上都显示"没有可展示的记录"，但运维必须能
    // 从日志里把后者查出来，否则连"我放弃读这份包了"都看不见。
    const proj = makeProject('a')
    const warn = vi.spyOn(console, 'warn').mockImplementation(() => {})
    const unreadableWarns = () =>
      warn.mock.calls.map(([msg]) => String(msg)).filter((msg) => msg.includes('连通性自诊断读不出来'))
    try {
      // ① 不是 gzip ⇒ 读不出来 ⇒ 留痕，且**日志里能定位到是哪一份包**（否则查不出该找谁）
      const broken = await upload(proj.token, payload(300, 0x7f))
      expect(unreadableWarns().length).toBeGreaterThan(0)
      expect(unreadableWarns().some((msg) => msg.includes(broken.json.reportId))).toBe(true)

      // ② 预算用尽（直调，1 字节预算）⇒ 留痕，且说清是预算那一档
      const relPath = 'objects/2026-09-14/rpt_budget_warn.gz'
      mkdirSync(join(reportsDir, 'objects/2026-09-14'), { recursive: true })
      writeFileSync(join(reportsDir, relPath), makeReportBundle({ metaNetworkDiagnosis: '结论' }))
      warn.mockClear()
      expect(await readNetworkDiagnosis(reportsDir, relPath, 1)).toBeNull()
      expect(unreadableWarns().some((msg) => msg.includes('预算'))).toBe(true)

      // ③ 对照：更早版本的 CLI（meta.json 里没有这个字段）⇒ **一条都不留**。
      // 这条是"静默"那一半的判据——缺了它，"每份旧报告都刷一条 warn"也会全绿。
      warn.mockClear()
      const up = await upload(proj.token, makeReportBundle())
      expect(up.status).toBe(201)
      expect(unreadableWarns()).toEqual([])
    } finally {
      warn.mockRestore()
    }
  })

  test('🔴 文件不在（行还在、文件被手工删了）→ 立刻返回 NULL，不挂住', async () => {
    // 源流的错误不会自动传到 pipe 目标——不接那一手，这次调用会永远等不到数据。
    // 这条测试本身就是判据：真挂住的话它会撞 vitest 超时并红。
    expect(await readNetworkDiagnosis(reportsDir, 'objects/2026-09-14/rpt_missing.gz')).toBeNull()
  })
})
