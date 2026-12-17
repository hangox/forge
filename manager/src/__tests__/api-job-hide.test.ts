// manager/src/__tests__/api-job-hide.test.ts
//
// `POST /api/jobs/hide` · `POST /api/jobs/unhide`（docs/design/38 §5.2）的 HTTP 层测试：
// 三条件可组合、三计数、终态护栏、幂等、空条件被拒、readonly 403、详情不受影响。
// 手法同 api-main-path.test.ts（`createApp()` + `app.request()`，`:memory:` db）。
//
// 🔴 **为什么幂等那条必须用假时钟**：要证的是"不刷新 `hidden_at`"。拿真时钟连调两次、
//    断言值相等——**两次落在同一毫秒时，刷新过的实现也会通过**（§㊸ 的"更笨的实现也能过"）。
//    所以把两次调用钉在不同的毫秒上，再断言值还是**第一次**那个。
//
// 🔴 **为什么空条件那条断言在【报错文案】上**："至少给一个条件"有两道独立防线——
//    route 的 zod `.refine`（→ 400 INVALID_BODY）与 `lib/job-hide.ts` 的 `criteriaWhere()` throw。
//    只断言 400 的话，**删掉任何一道、另一道都会顶上**，红灯根本不会出现（§107：功能重叠的
//    邻居把防线架空）。两道的文案不同，断言各自的那一句才能分辨这次是谁答的。
import type Database from 'better-sqlite3'
import type { Hono } from 'hono'
import { afterEach, beforeEach, expect, test, vi } from 'vitest'
import { eq } from 'drizzle-orm'
import { createApp } from '../app.ts'
import { closeDb, openDb, type Db } from '../db/client.ts'
import { loadModelSlice } from '../db/model-bridge.ts'
import { jobs as jobsTable, projects as projectsTable } from '../db/schema.ts'
import type { Config } from '../lib/config.ts'
import { newJobId } from '../lib/id.ts'
import { performJobHide, performJobUnhide } from '../lib/job-hide.ts'
import { now } from '../lib/time.ts'

const BOOTSTRAP_KEY = 'test-bootstrap-key'
const PROJECT_ID = 'prj_win_test'
/** 一个固定的毫秒时间戳，配合 `vi.setSystemTime` 用——见文件头"为什么要假时钟"。 */
const T1 = 1_700_000_000_000
const T2 = 1_700_000_009_999

let sqlite: Database.Database
let db: Db
let app: Hono

beforeEach(() => {
  const opened = openDb(':memory:')
  sqlite = opened.sqlite
  db = opened.db
  const config: Config = { port: 0, dbPath: ':memory:', bootstrapKey: BOOTSTRAP_KEY, protocolCompatibility: 'observe' }
  ;({ app } = createApp(db, config))
  // jobs.project_id 有外键（openDb 开了 `PRAGMA foreign_keys=ON`），先建工程。
  db.insert(projectsTable).values({ id: PROJECT_ID, name: 'winTestHost', state: 'active', createdAt: now() }).run()
})

afterEach(() => {
  closeDb(sqlite)
  vi.useRealTimers()
})

async function call(
  method: string,
  path: string,
  opts: { cookie?: string; body?: unknown } = {},
): Promise<{ status: number; json: any; headers: Headers }> {
  const headers: Record<string, string> = {}
  if (opts.cookie) headers.Cookie = opts.cookie
  if (opts.body !== undefined) headers['Content-Type'] = 'application/json'
  const res = await app.request(path, {
    method,
    headers,
    body: opts.body !== undefined ? JSON.stringify(opts.body) : undefined,
  })
  const text = await res.text()
  return { status: res.status, json: text.length > 0 ? JSON.parse(text) : null, headers: res.headers }
}

function cookieFrom(headers: Headers): string {
  const raw = headers.get('set-cookie')
  if (!raw) throw new Error('响应没有 Set-Cookie 头')
  return raw.split(';')[0]!
}

async function loginAdmin(): Promise<string> {
  const res = await call('POST', '/api/session', { body: { token: BOOTSTRAP_KEY } })
  expect(res.status, JSON.stringify(res.json)).toBe(200)
  return cookieFrom(res.headers)
}

/** 绕过 HTTP 直接插一条 job（同 api-projects-endpoints.test.ts 的手法）：这些用例关心的是
 *  hide/unhide 本身，不需要为造 fixture 拉起真实的提交/分配链路。 */
function insertJob(fix: { status?: string; hostname?: string; endpointId?: string | null; project?: string } = {}): string {
  const id = newJobId()
  db.insert(jobsTable)
    .values({
      id,
      projectId: PROJECT_ID,
      project: fix.project ?? 'winTestHost',
      submittedByHostname: fix.hostname ?? 'winTestHost',
      clientEndpointId: fix.endpointId ?? null,
      command: ['echo', 'hi'],
      artifacts: [],
      imageTag: 'test:latest',
      // eslint-disable-next-line @typescript-eslint/no-explicit-any
      config: {} as any,
      syncRulesHash: 'sha256:test',
      status: (fix.status ?? 'succeeded') as never,
      jobSecret: 'js_test',
      createdAt: now(),
    })
    .run()
  return id
}

function hiddenAtOf(id: string): number | null | undefined {
  return db.select({ h: jobsTable.hiddenAt }).from(jobsTable).where(eq(jobsTable.id, id)).get()?.h
}

test('hide：只隐藏终态行；非终态被跳过并计入 skippedNonTerminal；三计数满足恒等式', async () => {
  vi.useFakeTimers()
  vi.setSystemTime(T1)
  const ok = insertJob()
  const failed = insertJob({ status: 'failed' })
  const canceled = insertJob({ status: 'canceled' })
  const running = insertJob({ status: 'running' })
  const cookie = await loginAdmin()

  const res = await call('POST', '/api/jobs/hide', { cookie, body: { hostname: 'winTestHost' } })
  expect(res.status, JSON.stringify(res.json)).toBe(200)
  expect(res.json).toEqual({ matched: 4, hidden: 3, skippedNonTerminal: 1 })

  for (const id of [ok, failed, canceled]) expect(hiddenAtOf(id)).toBe(T1)
  // 🔴 终态护栏承重：在跑的那条一个字节都没动——这正是不做护栏时最容易被忽略的那一半。
  expect(hiddenAtOf(running)).toBeNull()

  // 🔴 38 号 §7.3 的 G5 后半句："该 job 仍在列表里"。这是**跨两个功能的接缝**断言：
  //    hide 的护栏（上面那条）与列表的过滤（默认 `hidden_at IS NULL`）各自都对，
  //    但合起来仍然可能错——比如过滤写成 `hidden_at = <本次时间戳>`、或误按 status 过滤。
  //    只有把"在跑的那条一个都没被隐藏 ⇒ 列表里照常看得见"端到端走一遍，
  //    这个接缝才有东西扛着（§115/§136：验收粒度要覆盖接缝，不能只看单步）。
  const list = await call('GET', '/api/jobs', { cookie })
  const ids = list.json.items.map((j: { jobId: string }) => j.jobId)
  expect(ids).toContain(running)
  for (const id of [ok, failed, canceled]) expect(ids).not.toContain(id)
})

test('hide：幂等——第二次 hidden=0，且【不刷新】hidden_at（假时钟把两次调用分开）', async () => {
  const id = insertJob()
  const cookie = await loginAdmin()

  vi.useFakeTimers()
  vi.setSystemTime(T1)
  const first = await call('POST', '/api/jobs/hide', { cookie, body: { hostname: 'winTestHost' } })
  expect(first.json).toEqual({ matched: 1, hidden: 1, skippedNonTerminal: 0 })

  vi.setSystemTime(T2)
  const second = await call('POST', '/api/jobs/hide', { cookie, body: { hostname: 'winTestHost' } })
  // 条件仍然命中（matched 不变），但没有任何行被改：差值正是"本来就已隐藏"的那部分。
  expect(second.json).toEqual({ matched: 1, hidden: 0, skippedNonTerminal: 0 })
  // 🔴 承重断言：值仍是第一次那个。被刷新过的话这里是 T2。
  expect(hiddenAtOf(id)).toBe(T1)
})

test('hide：三个条件是【可组合的筛选器】——hostname + project 只命中同时满足的行', async () => {
  const both = insertJob({ hostname: 'winTestHost', project: 'winTestHost' })
  const otherHost = insertJob({ hostname: 'laptop', project: 'winTestHost' })
  const otherProject = insertJob({ hostname: 'winTestHost', project: 'acme_android' })
  const cookie = await loginAdmin()

  const res = await call('POST', '/api/jobs/hide', { cookie, body: { hostname: 'winTestHost', project: 'winTestHost' } })
  expect(res.json).toEqual({ matched: 1, hidden: 1, skippedNonTerminal: 0 })
  expect(hiddenAtOf(both)).not.toBeNull()
  expect(hiddenAtOf(otherHost)).toBeNull()
  expect(hiddenAtOf(otherProject)).toBeNull()
})

test('hide：clientEndpointId 这个条件也能用（粒度比 hostname 细，但它是合法的第三个筛选器）', async () => {
  const ep1 = insertJob({ endpointId: 'a'.repeat(64) })
  const ep2 = insertJob({ endpointId: 'b'.repeat(64) })
  const cookie = await loginAdmin()

  const res = await call('POST', '/api/jobs/hide', { cookie, body: { clientEndpointId: 'a'.repeat(64) } })
  expect(res.json).toEqual({ matched: 1, hidden: 1, skippedNonTerminal: 0 })
  expect(hiddenAtOf(ep1)).not.toBeNull()
  expect(hiddenAtOf(ep2)).toBeNull()
})

test('hide / unhide：空条件被拒——两道防线各自会被断言到（见文件头"为什么断言文案"）', async () => {
  insertJob()
  const cookie = await loginAdmin()

  const res = await call('POST', '/api/jobs/hide', { cookie, body: {} })
  expect(res.status).toBe(400)
  expect(res.json.code).toBe('INVALID_BODY')
  // 🔴 这两条**合起来**才钉得住 route 那道 refine，缺一条就不是证据：
  //   正向单独不够——zod refine 与 lib 的文案都含「空条件等于对整张表生效」这半句，
  //   删掉 refine（让请求落到 lib）时正向照样通过。反向那条才是承重的：它断言的是
  //   **"答话的不是 lib"**，也就是"refine 真的挡在前面"。
  expect(String(res.json.error)).toContain('至少要给一个筛选条件')
  expect(String(res.json.error)).not.toContain('不是"全部隐藏"的意思')

  // 第二道：直接调用 lib（脚本 / 未来的调用方走的就是这条）。正向断言它的文案，
  // 删掉那个 throw 时这里会红（调用会静默地对整张表生效）。
  expect(() => performJobHide(db, {}, T1)).toThrow(/不是"全部隐藏"的意思/)
  expect(() => performJobUnhide(db, {})).toThrow(/不是"全部隐藏"的意思/)

  // 两道都拒了 ⇒ 一条都不该被隐藏（拒绝必须是无副作用的）
  expect(db.select().from(jobsTable).all().every((row) => row.hiddenAt === null)).toBe(true)
})

test('unhide：恢复可见、报同一形状的三计数；再 unhide 是 no-op', async () => {
  const ok = insertJob()
  const failed = insertJob({ status: 'failed' })
  const running = insertJob({ status: 'running' })
  const cookie = await loginAdmin()

  const hideRes = await call('POST', '/api/jobs/hide', { cookie, body: { hostname: 'winTestHost' } })
  expect(hideRes.json).toEqual({ matched: 3, hidden: 2, skippedNonTerminal: 1 })

  const unhideRes = await call('POST', '/api/jobs/unhide', { cookie, body: { hostname: 'winTestHost' } })
  expect(unhideRes.json).toEqual({ matched: 3, hidden: 2, skippedNonTerminal: 1 })
  expect(hiddenAtOf(ok)).toBeNull()
  expect(hiddenAtOf(failed)).toBeNull()
  expect(hiddenAtOf(running)).toBeNull()

  const again = await call('POST', '/api/jobs/unhide', { cookie, body: { hostname: 'winTestHost' } })
  expect(again.json).toEqual({ matched: 3, hidden: 0, skippedNonTerminal: 1 })
})

test('unhide：只恢复"当前被隐藏"的行——未隐藏过的行不被碰（结构性，不靠终态护栏）', async () => {
  const hidden = insertJob()
  // 换个 project，好让下面那条 hide（hostname + project）只命中 hidden 这一条——
  // 否则"前提"那句断言就成了在测夹具而不是在测实现。
  const visible = insertJob({ status: 'failed', project: 'acme_android' })
  const cookie = await loginAdmin()

  await call('POST', '/api/jobs/hide', { cookie, body: { hostname: 'winTestHost', project: 'winTestHost' } })
  // 先确认前提成立：只有一条被隐藏，另一条从没被碰过
  expect(hiddenAtOf(hidden)).not.toBeNull()
  expect(hiddenAtOf(visible)).toBeNull()

  // unhide 按 hostname（两条都命中）：只该恢复那一条被隐藏的
  const res = await call('POST', '/api/jobs/unhide', { cookie, body: { hostname: 'winTestHost' } })
  expect(res.json).toEqual({ matched: 2, hidden: 1, skippedNonTerminal: 0 })
  expect(hiddenAtOf(hidden)).toBeNull()
  expect(hiddenAtOf(visible)).toBeNull()
})

test('hide / unhide：readonly 会话 403 ROLE_FORBIDDEN，且不产生任何副作用', async () => {
  const id = insertJob()
  const adminCookie = await loginAdmin()
  const tokenRes = await call('POST', '/api/tokens', {
    cookie: adminCookie,
    body: { role: 'readonly', name: '只读同事' },
  })
  expect(tokenRes.status, JSON.stringify(tokenRes.json)).toBe(200)
  const readonlyLogin = await call('POST', '/api/session', { body: { token: tokenRes.json.token } })
  expect(readonlyLogin.json.role).toBe('readonly')
  const readonlyCookie = cookieFrom(readonlyLogin.headers)

  const forbidden = await call('POST', '/api/jobs/hide', { cookie: readonlyCookie, body: { hostname: 'winTestHost' } })
  expect(forbidden.status).toBe(403)
  expect(forbidden.json.code).toBe('ROLE_FORBIDDEN')
  const forbiddenUnhide = await call('POST', '/api/jobs/unhide', { cookie: readonlyCookie, body: { hostname: 'winTestHost' } })
  expect(forbiddenUnhide.status).toBe(403)
  // 403 必须是"什么都没发生"——否则它只是一个不诚实的响码。
  expect(hiddenAtOf(id)).toBeNull()
})

test('被隐藏的 job：【详情】照常打得开（hidden 是纯展示层概念，详情与 pull 不认它）', async () => {
  const id = insertJob()
  const cookie = await loginAdmin()

  const hideRes = await call('POST', '/api/jobs/hide', { cookie, body: { hostname: 'winTestHost' } })
  expect(hideRes.json.hidden).toBe(1)

  // 🔴 这条是**不变式**：T3 会给列表与统计加过滤，但详情必须一直不过滤
  // （`forge pull <jobId>` 与排障要能拿到被隐藏 job 的详情与产物，38 号 §5.4）。
  const detail = await call('GET', `/api/jobs/${id}`, { cookie })
  expect(detail.status, JSON.stringify(detail.json)).toBe(200)
  expect(detail.json.jobId).toBe(id)
})

// ─────────────────────────────────────────────────────────────────────────────
// T3 + (a)：过滤点。全仓只有三处读 `hidden_at`（`api-jobs` 列表 + `api-dashboard` 统计 +
// `api-projects` 的工程维度构建计数），下面四条分别钉住"这三处确实各过滤了"、
// "调度侧确实**没**过滤"。
// ⚠️ 第三条（工程列表）是 team-lead 2026-09-16 裁决补的 **(a)** 方案——T3 的搜索审计发现
// 原文漏了它。**当时它没有测试表达**，所以先有实现、再补这条用例；写它的时候刻意让
// **被隐藏那条的 `createdAt` 更晚**，否则 `lastBuildAt` 那条断言在"不过滤"的实现下
// 也会通过（§㊸：先问"有没有一个更笨的实现也能过我这关"）。
// ─────────────────────────────────────────────────────────────────────────────

test('列表：默认不显示被隐藏的 job；?includeHidden=true 才显示（机器下拉用的就是这个 query）', async () => {
  const a = insertJob({ hostname: 'winTestHost' })
  const b = insertJob({ hostname: 'winTestHost' })
  const c = insertJob({ hostname: 'laptop' })
  const cookie = await loginAdmin()

  const hideRes = await call('POST', '/api/jobs/hide', { cookie, body: { hostname: 'winTestHost' } })
  expect(hideRes.json.hidden).toBe(2)

  const list = await call('GET', '/api/jobs', { cookie })
  expect(list.status).toBe(200)
  expect(list.json.total).toBe(1)
  expect(list.json.items.map((j: { jobId: string }) => j.jobId)).toEqual([c])

  const withHidden = await call('GET', '/api/jobs?includeHidden=true', { cookie })
  expect(withHidden.json.total).toBe(3)
  expect(withHidden.json.items.map((j: { jobId: string }) => j.jobId).sort()).toEqual([a, b, c].sort())

  // 非法值走"安全方向"的默认值（仍然不显示被隐藏的）——`includeHidden=1` 这种写法很容易被
  // 顺手写出来，而它**不能**被读成 true：那等于把合成构建静默放回列表。行为写在
  // `resolveIncludeHidden` 的注释里，这里把那个约定钉住。
  const illegal = await call('GET', '/api/jobs?includeHidden=1', { cookie })
  expect(illegal.json.total).toBe(1)
})

test('dashboard 统计：被隐藏的 job 不进成功率样本、也不进「最近构建」列表', async () => {
  // 刻意构造：**成功的那条被隐藏、失败的那条可见** ⇒ 过滤生效时成功率 0，不生效时 0.5。
  // （成功率是这次要修的读数里被污染最重的一处：合成测试里有 38% 是故意失败的。）
  const hiddenSucceeded = insertJob({ hostname: 'winTestHost' })
  const visibleFailed = insertJob({ hostname: 'laptop', status: 'failed' })
  // 第三条专门覆盖 `submitted7d` 那道过滤（7 天提交数 builds7d / queuedBuilds7d 的数据源）。
  // 🔴 它是在变异验证里补上的：最初只有前两条时，把 `submitted7d` 的过滤删掉**测试全绿**
  // ——那说明这道过滤当时**没有任何测试表达它**（防线只有注释宽）。有 promotedAt 才会被
  // 计进 queuedBuilds7d，所以这里给它一个合法的 promotedAt（>= createdAt、<= asOf）。
  const hiddenQueued = insertJob({ hostname: 'winTestHost' })
  const t = now()
  db.update(jobsTable)
    .set({ createdAt: t - 5000, promotedAt: t - 4000 })
    .where(eq(jobsTable.id, hiddenQueued))
    .run()
  // dashboard 的成功率按 finishedAt 取 7 天样本（见 api-dashboard.ts 文件头），补上这个字段。
  for (const id of [hiddenSucceeded, visibleFailed]) {
    db.update(jobsTable).set({ finishedAt: t }).where(eq(jobsTable.id, id)).run()
  }
  const cookie = await loginAdmin()
  await call('POST', '/api/jobs/hide', { cookie, body: { hostname: 'winTestHost' } })

  const res = await call('GET', '/api/dashboard', { cookie })
  expect(res.status, JSON.stringify(res.json)).toBe(200)
  // 分子里的成功构建被隐藏 ⇒ 0/1；不过滤则是 1/2=0.5。
  expect(res.json.metrics.successRate7d).toBe(0)
  // 7 天提交数：只有 visibleFailed 该被算进去（两条 hidden 被排除）；不过滤则是 3。
  expect(res.json.metrics.builds7d).toBe(1)
  // 排队数：hiddenQueued 有合法 promotedAt ⇒ 不过滤时会是 1。
  expect(res.json.metrics.queuedBuilds7d).toBe(0)
  const recent = res.json.recentJobs.map((j: { jobId: string }) => j.jobId)
  expect(recent).toContain(visibleFailed)
  expect(recent).not.toContain(hiddenSucceeded)
  expect(recent).not.toContain(hiddenQueued)
})

test('工程列表：buildCount / lastBuildAt 不计被隐藏的 job（第三处展示点，team-lead 裁决的 (a)）', async () => {
  // 刻意构造：**被隐藏的那条 `createdAt` 更晚** ⇒ 过滤生效时两个断言都要拿"可见那条"的值。
  // 少了这个安排，`lastBuildAt` 在"不过滤"的实现下**也会通过**（那正是本仓库最怕的
  // "更笨的实现也能过我这关"，§㊸）。
  const visibleRunning = insertJob({ hostname: 'winTestHost', status: 'running' })
  const hiddenLater = insertJob({ hostname: 'winTestHost' })
  const t = now()
  db.update(jobsTable).set({ createdAt: t - 5000 }).where(eq(jobsTable.id, visibleRunning)).run()
  db.update(jobsTable).set({ createdAt: t - 1000 }).where(eq(jobsTable.id, hiddenLater)).run()

  const cookie = await loginAdmin()
  // 前提：真隐藏了一条（不是两条都可见），且非终态那条被护栏跳过——顺手复验三计数。
  const hideRes = await call('POST', '/api/jobs/hide', { cookie, body: { hostname: 'winTestHost' } })
  expect(hideRes.json).toEqual({ matched: 2, hidden: 1, skippedNonTerminal: 1 })

  const res = await call('GET', '/api/projects', { cookie })
  expect(res.status, JSON.stringify(res.json)).toBe(200)
  const winTestHost = res.json.items.find((p: { id: string }) => p.id === PROJECT_ID)
  expect(winTestHost, '工程列表里应当有 prj_win_test').toBeDefined()
  // 不过滤时是 2（两条都算）；`lastBuildAt` 不过滤时是 t-1000（被隐藏那条更晚）。
  expect(winTestHost.buildCount).toBe(1)
  expect(winTestHost.lastBuildAt).toBe(t - 5000)
})

test('🔴 调度侧【看得见】被隐藏的 job——`model-bridge` 的两个装载器都不过滤 hidden（MUT-3 的落点）', async () => {
  const hidden = insertJob()
  const waiting = insertJob({ status: 'waiting' })
  const cookie = await loginAdmin()
  await call('POST', '/api/jobs/hide', { cookie, body: { hostname: 'winTestHost' } })
  expect(hiddenAtOf(hidden)).not.toBeNull() // 前提：它真的被隐藏了（否则下面两条什么都没测）

  // ① 全表扫（`selector.kind === 'all'`）——38 号 §七 MUT-3 点名的那处。
  const all = loadModelSlice(db, { kind: 'all' }, now(), undefined)
  expect(all.jobs.has(hidden)).toBe(true)
  expect(all.jobs.has(waiting)).toBe(true)

  // ② 🔴 **`byProject` 装载器**（`loadDeviceProjectJobsAndForeignSlotHolders`）——
  //    2026-09-16 独立审查补的那处，**理由比 ① 更硬**：①覆盖的这个入口
  //    **没有生产调用者**（`Selector` 里它自己的注释就写着"冷启动重建 / 测试用"），
  //    而真正被 `POST /v1/builds` 走的是这一支。
  //    审查把它拆成四个入口**分别实测**：往 ① 加过滤 ⇒ CAUGHT（1 红）；
  //    往 ② 加过滤 ⇒ **NOT_CAUGHT（0 红）**，而且**不是等价重写**——同一 fixture 下
  //    picker 的选择会从 `run_probe2` 翻成 `run_probe1`（该工程的活跃 job 看不见了
  //    ⇒ 粘性/亲和性丢失）。**⇒ 少了下面这三行，这道防线只盖住一条在生产里不存在的路。**
  const byProject = loadModelSlice(db, { kind: 'byProject', projectId: PROJECT_ID, project: 'winTestHost' }, now(), undefined)
  expect(byProject.jobs.has(hidden)).toBe(true)
  expect(byProject.jobs.has(waiting)).toBe(true)

  // ⚠️ 还有三支**刻意不在这里钉**，别读成"已经全覆盖了"：
  //   - `byRunnerId`（`loadRunnerJobsAndTheirWaitingPeers` / `loadGlobalSlotHolders`）只按
  //     `SLOT_OCCUPYING_STATUSES` 查，那六个状态全是非终态、而 `hidden_at` 只可能出现在终态行上
  //     ⇒ 加过滤**必然是 no-op**。那是**正确的绿**，补断言只会造一条永不红的用例。
  //   - 🔴 `lib/queue.ts` 的 ETA 样本：这一支**读的正是终态行**（`sampleDurations` 按
  //     `status='succeeded'` 取样本）⇒ 加过滤**不是** no-op，中位数会变、样本不足 `MIN_SAMPLES`
  //     时 ETA 还会直接变 `null`。审查实测"给它加过滤"⇒ **NOT_CAUGHT（0 红）** ⇒
  //     它**曾经是一个真实的覆盖缺口**。**2026-09-16 F10 已关掉**，落点在
  //     `src/lib/__tests__/queue-project-key.test.ts` 的**两条**用例（**缺一条都只盖一半**）：
  //       · 「ETA 样本必须把被隐藏的终态行算进去」——**窄档**（按 `(runnerId, projectId, project)`）；
  //       · 「wide 退化档的 ETA 样本同样必须把被隐藏的终态行算进去」——**wide**（窄档不足
  //         `MIN_SAMPLES` ⇒ 退到只按 `runnerId`，**刻意不带 project 维度**）。⚠️ wide 不是凑数：
  //         **新工程头几次构建没有历史样本是常态**，那时 wide 是唯一的 ETA 来源，被过滤就
  //         **静默变 `null`**、界面不再显示 ETA。
  //     两条的夹具都是 3 条被隐藏的 60s + 3 条可见的 10s ⇒ 不过滤 35000 / 过滤成 10000
  //     ——**值变了，不是变 `null`**，所以它比"变 `null`"那种断言更严（同时挡住"永远返回 null"
  //     这个笨实现，§㊸）。
  //     ⚠️ **我上一版在这里写的是"那两处没有等价的单测入口"，那是错的**：`queue.ts` 的三个函数
  //     与 `heartbeat.ts` 的 `pickLruWorkspaces` 在 `queue-project-key.test.ts` 里早就有 import
  //     和用例。一句"没有入口"会让下一个人读成"**补不了**"——而它十行就关掉了。
  //   - `lib/heartbeat.ts`（`pendingCancels` / `activeReservationsFor` / `pickLruWorkspaces`）：
  //     三处**全部只取非终态**（`assigned`/`running` 与两处 `ACTIVE_JOB_STATUSES`）⇒ 加过滤是
  //     **等价重写**——§107 的第 ③ 种假绿：**绿是对的，因为没有东西需要被治**。
  //     它和上面的 `byRunnerId` 是**同一类"正确的绿"，不是缺口**：任何由 hide/unhide 产生的
  //     可达状态都改不了这三个查询的结果。⚠️ 上一版把它和 queue 的 ETA 并称成"两处都缺"，
  //     **那半不成立**。⇒ 这一支的不变式（"调度层的过滤集合里不许出现 `hidden_at`"）只由
  //     `lib/heartbeat.ts` 文件头那句话守着，**结构性上没有可红的用例**（不去造 API 造不出来的
  //     行的话——那会变成在钉一种写法，而不是在钉一个会发生的错误，§110）。
})
