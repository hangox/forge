// manager/src/__tests__/api-projects-endpoints.test.ts
//
// 步骤 5 管理端点（docs/design/15 §五 决策 D / §六 D1）的完整挂载路径测试：
// POST /api/projects（建 project + 签 project token，明文只此一次）、GET /api/endpoints
// （机器注册表）、POST /api/endpoints/:id/revoke（显式吊销）。

import type Database from 'better-sqlite3'
import type { Hono } from 'hono'
import { afterEach, beforeEach, describe, expect, test } from 'vitest'
import { createApp } from '../app.ts'
import { closeDb, openDb, type Db } from '../db/client.ts'
import { jobs as jobsTable, nativeJobs as nativeJobsTable } from '../db/schema.ts'
import type { Config } from '../lib/config.ts'
import { newJobId } from '../lib/id.ts'
import { now } from '../lib/time.ts'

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

afterEach(() => closeDb(sqlite))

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

describe('步骤 5 管理端点', () => {
  test('POST /api/projects 建 project + 签 project token（明文返回）', async () => {
    const cookie = await adminCookie()
    const res = await app.request('/api/projects', {
      method: 'POST',
      headers: { Cookie: cookie, 'Content-Type': 'application/json' },
      body: JSON.stringify({ name: 'acme_android' }),
    })
    expect(res.status).toBe(200)
    const json = (await res.json()) as { id: string; name: string; token: string }
    expect(json.id).toMatch(/^prj_/)
    expect(json.name).toBe('acme_android')
    expect(json.token).toMatch(/^fgp_/)
  })

  test('POST /api/projects 重名 → 409 NAME_TAKEN', async () => {
    const cookie = await adminCookie()
    const body = { name: 'dup' }
    const h = { Cookie: cookie, 'Content-Type': 'application/json' }
    await app.request('/api/projects', { method: 'POST', headers: h, body: JSON.stringify(body) })
    const res = await app.request('/api/projects', { method: 'POST', headers: h, body: JSON.stringify(body) })
    expect(res.status).toBe(409)
    const json = (await res.json()) as { code: string }
    expect(json.code).toBe('NAME_TAKEN')
  })


})

// ─────────────────────────────────────────────
// GET /api/projects + POST /api/projects/:id/tokens/:tokenId/revoke（2026-08-29）
// 页面要"能看到创建过多少个、能删掉不要的"——列表 + 软删撤销。
// ─────────────────────────────────────────────
describe('项目列表与 token 撤销', () => {
  async function createProject(name: string): Promise<{ id: string; token: string }> {
    const res = await app.request('/api/projects', {
      method: 'POST',
      headers: { Cookie: await adminCookie(), 'Content-Type': 'application/json' },
      body: JSON.stringify({ name }),
    })
    return (await res.json()) as { id: string; token: string }
  }

  test('GET：返回 project + token 元信息，**不含 hash**，撤销状态如实', async () => {
    const a = await createProject('alpha')
    await createProject('beta')

    const res = await app.request('/api/projects', { headers: { Cookie: await adminCookie() } })
    expect(res.status).toBe(200)
    const text = await res.text()
    // 🔴 安全红线：hash 不得出现在任何响应里（明文从来没存过，hash 也不该外泄）。
    // 三层断言，一层比一层严（复核强化的原因：单纯 not.toContain('hash') 抓不到
    // ① 驼峰键名 tokenHash——本仓 JSON 惯例恰恰是 camelCase；② hash 值本身——64 位
    // 十六进制串永远不含 'hash' 字样，换任何键名都能漏过去）：
    const json = JSON.parse(text) as {
      items: { id: string; name: string; tokens: { name: string | null; lastUsedAt: number | null; revokedAt: number | null }[] }[]
    }
    // ① 原始文本层：任何大小写形态的 hash 字样都不出现
    expect(text).not.toMatch(/hash/i)
    // ② 键名层：解析后对全部键名做 /hash/i 扫描（tokenHash/HASH/…全抓）
    expect(collectKeys(json).filter((k) => /hash/i.test(k))).toEqual([])
    // ③ 值层：任何字符串值都不得是 64 位十六进制串（sha256 的形态——键名改得再干净，
    // 值泄露也在这里被抓）
    expect(collectStringValues(json).filter((v) => /^[0-9a-f]{64}$/.test(v))).toEqual([])
    expect(json.items.map((i) => i.name)).toEqual(['alpha', 'beta'])
    const alpha = json.items.find((i) => i.id === a.id)!
    expect(alpha.tokens).toHaveLength(1)
    expect(alpha.tokens[0]?.name).toBe('alpha')
    expect(alpha.tokens[0]?.revokedAt).toBeNull()
    expect(alpha.tokens[0]?.lastUsedAt).toBeNull() // 还没用过
  })

  test('GET：readonly 会话也能看列表（看不是危险操作，撤销才是）', async () => {
    await createProject('ro-view')
    const res = await app.request('/api/projects', { headers: { Cookie: await readonlyCookie() } })
    expect(res.status).toBe(200)
  })

  // 🔴 端到端核心断言：撤销不只是 DB 字段被置位——这个 token 必须真的不能再用来鉴权。
  // 用 POST /v1/builds（projectAuth 消费方）做真实验证：撤销前能到达业务层（被 policy
  // 拒不说明鉴权失败），撤销后必须 401 BAD_TOKEN。
  test('撤销后 token 端到端失效：projectAuth 拒绝、再撤销幂等、跨 project 404', async () => {
    const a = await createProject('revoke-e2e')
    const b = await createProject('revoke-other')

    // 先证明这个 token 撤销前是能通过鉴权的：提交一个 body 非法的构建请求——若鉴权失败
    // 会得到 401，若鉴权通过会因 body 问题得到别的错（400 INVALID_BODY）。两者可区分。
    const badBody = await app.request('/v1/builds', {
      method: 'POST',
      headers: { Authorization: `Bearer ${a.token}`, 'Content-Type': 'application/json' },
      body: '{}',
    })
    expect(badBody.status).not.toBe(401) // 鉴权通过了（死在 body 校验，与鉴权无关）

    const list = (await (
      await app.request('/api/projects', { headers: { Cookie: await adminCookie() } })
    ).json()) as { items: { id: string; tokens: { id: string }[] }[] }
    const tokenA = list.items.find((i) => i.id === a.id)!.tokens[0]!.id
    const tokenB = list.items.find((i) => i.id === b.id)!.tokens[0]!.id

    // 跨 project 撤销 → 404（不泄露别的 project 的 token 存在性）
    const wrongProject = await app.request(`/api/projects/${b.id}/tokens/${tokenA}/revoke`, {
      method: 'POST',
      headers: { Cookie: await adminCookie() },
    })
    expect(wrongProject.status).toBe(404)

    // 正确撤销
    const revoke = await app.request(`/api/projects/${a.id}/tokens/${tokenA}/revoke`, {
      method: 'POST',
      headers: { Cookie: await adminCookie() },
    })
    expect(revoke.status).toBe(200)
    const revokedAt = ((await revoke.json()) as { revokedAt: number }).revokedAt
    expect(revokedAt).toBeGreaterThan(0)

    // 🔴 端到端：同一个 token 再打 /v1/builds → 401 BAD_TOKEN（不是 body 错误）
    const after = await app.request('/v1/builds', {
      method: 'POST',
      headers: { Authorization: `Bearer ${a.token}`, 'Content-Type': 'application/json' },
      body: '{}',
    })
    expect(after.status).toBe(401)
    expect(((await after.json()) as { code: string }).code).toBe('BAD_TOKEN')

    // 幂等：再撤销一次返回原 revokedAt，不报错
    const again = await app.request(`/api/projects/${a.id}/tokens/${tokenA}/revoke`, {
      method: 'POST',
      headers: { Cookie: await adminCookie() },
    })
    expect(again.status).toBe(200)
    expect(((await again.json()) as { revokedAt: number }).revokedAt).toBe(revokedAt)

    // 撤销状态在列表里如实呈现
    const list2 = (await (
      await app.request('/api/projects', { headers: { Cookie: await adminCookie() } })
    ).json()) as { items: { id: string; tokens: { id: string; revokedAt: number | null }[] }[] }
    expect(list2.items.find((i) => i.id === a.id)!.tokens[0]?.revokedAt).toBe(revokedAt)
    expect(list2.items.find((i) => i.id === b.id)!.tokens[0]?.revokedAt).toBeNull()
    void tokenB
  })

  test('撤销需要 admin：readonly 403，未登录 401，DB 未被触碰', async () => {
    const p = await createProject('revoke-guard')
    const list = (await (
      await app.request('/api/projects', { headers: { Cookie: await adminCookie() } })
    ).json()) as { items: { id: string; tokens: { id: string }[] }[] }
    const tokenId = list.items.find((i) => i.id === p.id)!.tokens[0]!.id

    const anon = await app.request(`/api/projects/${p.id}/tokens/${tokenId}/revoke`, { method: 'POST' })
    expect(anon.status).toBe(401)

    const ro = await app.request(`/api/projects/${p.id}/tokens/${tokenId}/revoke`, {
      method: 'POST',
      headers: { Cookie: await readonlyCookie() },
    })
    expect(ro.status).toBe(403)

    // 两道闸都没碰数据
    const list2 = (await (
      await app.request('/api/projects', { headers: { Cookie: await adminCookie() } })
    ).json()) as { items: { id: string; tokens: { revokedAt: number | null }[] }[] }
    expect(list2.items.find((i) => i.id === p.id)!.tokens[0]?.revokedAt).toBeNull()
  })
})

// ─────────────────────────────────────────────
// PATCH /api/projects/:id —— 归档 / 恢复（docs/design/23 §五 A，2026-09-04）
// ─────────────────────────────────────────────
describe('项目归档 / 恢复', () => {
  async function createProject(name: string): Promise<{ id: string; token: string }> {
    const res = await app.request('/api/projects', {
      method: 'POST',
      headers: { Cookie: await adminCookie(), 'Content-Type': 'application/json' },
      body: JSON.stringify({ name }),
    })
    return (await res.json()) as { id: string; token: string }
  }

  async function projectTokenId(projectId: string): Promise<string> {
    const list = (await (
      await app.request('/api/projects', { headers: { Cookie: await adminCookie() } })
    ).json()) as { items: { id: string; tokens: { id: string; revokedAt: number | null }[] }[] }
    return list.items.find((i) => i.id === projectId)!.tokens[0]!.id
  }

  async function patch(projectId: string, body: { state: 'archived' | 'active' }, cookie?: string) {
    return app.request(`/api/projects/${projectId}`, {
      method: 'PATCH',
      headers: { ...(cookie ? { Cookie: cookie } : {}), 'Content-Type': 'application/json' },
      body: JSON.stringify(body),
    })
  }

  // JobConfig 的具体内容跟这条路径完全无关（PATCH 端点只查 status 列），这里直接绕过 zod
  // 构造一条最小合法行——同 db 的 openDb 是同一个 better-sqlite3 连接，写法参照
  // db/schema.ts 的字段定义，不通过任何 HTTP 提交路径（避免为了造一条 fixture 数据而拉起
  // 真实的 runner 分配/租约整条链路）。
  function insertJob(projectId: string, project: string, status: string): string {
    const id = newJobId()
    db.insert(jobsTable)
      .values({
        id,
        projectId,
        project,
        command: ['echo', 'hi'],
        artifacts: [],
        imageTag: 'test:latest',
        // eslint-disable-next-line @typescript-eslint/no-explicit-any
        config: {} as any,
        syncRulesHash: 'sha256:test',
        status: status as never,
        jobSecret: 'js_test',
        createdAt: now(),
      })
      .run()
    return id
  }

  function insertNativeJob(projectId: string, project: string, submitTokenId: string, status: string): string {
    const id = `njb_${newJobId().slice(4)}`
    db.insert(nativeJobsTable)
      .values({
        id,
        projectId,
        project,
        submitTokenId,
        target: 'ios.preflight',
        status: status as never,
        jobSecret: 'js_test',
        createdAt: now(),
      })
      .run()
    return id
  }

  test('归档：撤销全部 token + state 变 archived，GET 如实反映', async () => {
    const p = await createProject('archive-happy')
    const tokenId = await projectTokenId(p.id)

    const res = await patch(p.id, { state: 'archived' }, await adminCookie())
    expect(res.status).toBe(200)

    const list = (await (
      await app.request('/api/projects', { headers: { Cookie: await adminCookie() } })
    ).json()) as { items: { id: string; state: string; tokens: { id: string; revokedAt: number | null }[] }[] }
    const row = list.items.find((i) => i.id === p.id)!
    expect(row.state).toBe('archived')
    // 🔴 存在性在前、值在后。原来写成 `expect(row.tokens.find((t) => t.id === tokenId)?.revokedAt)
    // .not.toBeNull()`：`find` 找不到就返回 `undefined` ⇒ `.not.toBeNull()` **会通过** ⇒
    // "这个 token 从列表里消失了"和"这个 token 被撤销了"**同形**，而后者才是本用例要验的。
    // ⚠️ 判据：`not.toBeNull()` 只在静态类型不含 `undefined` 时才成立；带 `?.` 的链式访问一律用 `toBeDefined()`。
    const revoked = row.tokens.find((t) => t.id === tokenId)
    expect(revoked, '被撤销的 token 应当仍在列表里（撤销 ≠ 从列表消失）').toBeDefined()
    expect(revoked!.revokedAt, '归档应当把这个 token 标记为已撤销').not.toBeNull()

    // 端到端：撤销后的 token 立刻不能再用来鉴权（复用既有撤销那条测试同一断言方式）。
    const after = await app.request('/v1/builds', {
      method: 'POST',
      headers: { Authorization: `Bearer ${p.token}`, 'Content-Type': 'application/json' },
      body: '{}',
    })
    expect(after.status).toBe(401)
    expect(((await after.json()) as { code: string }).code).toBe('BAD_TOKEN')
  })

  test('幂等：已归档的项目再次归档不报错、不重复撤销（revokedAt 不变）', async () => {
    const p = await createProject('archive-idempotent')
    await patch(p.id, { state: 'archived' }, await adminCookie())
    const firstRevokedAt = (
      (await (await app.request('/api/projects', { headers: { Cookie: await adminCookie() } })).json()) as {
        items: { id: string; tokens: { revokedAt: number | null }[] }[]
      }
    ).items.find((i) => i.id === p.id)!.tokens[0]!.revokedAt

    const again = await patch(p.id, { state: 'archived' }, await adminCookie())
    expect(again.status).toBe(200)

    const secondRevokedAt = (
      (await (await app.request('/api/projects', { headers: { Cookie: await adminCookie() } })).json()) as {
        items: { id: string; tokens: { revokedAt: number | null }[] }[]
      }
    ).items.find((i) => i.id === p.id)!.tokens[0]!.revokedAt
    expect(secondRevokedAt).toBe(firstRevokedAt)
  })

  test('有非终态 job 时拒绝归档：409 PROJECT_HAS_ACTIVE_JOBS，消息带 jobId', async () => {
    const p = await createProject('archive-blocked-job')
    const jobId = insertJob(p.id, 'archive-blocked-job', 'syncing') // §53：syncing 阶段机器上零痕迹，最容易被漏查的状态

    const res = await patch(p.id, { state: 'archived' }, await adminCookie())
    expect(res.status).toBe(409)
    const json = (await res.json()) as { code: string; error: string }
    expect(json.code).toBe('PROJECT_HAS_ACTIVE_JOBS')
    expect(json.error).toContain(jobId)

    // 拒绝时不产生副作用：state 仍是 active，token 未被撤销。
    const list = (await (
      await app.request('/api/projects', { headers: { Cookie: await adminCookie() } })
    ).json()) as { items: { id: string; state: string; tokens: { revokedAt: number | null }[] }[] }
    const row = list.items.find((i) => i.id === p.id)!
    expect(row.state).toBe('active')
    expect(row.tokens[0]?.revokedAt).toBeNull()
  })

  test('终态 job（如 succeeded）不阻挡归档', async () => {
    const p = await createProject('archive-terminal-job-ok')
    insertJob(p.id, 'archive-terminal-job-ok', 'succeeded')

    const res = await patch(p.id, { state: 'archived' }, await adminCookie())
    expect(res.status).toBe(200)
  })

  test('有非终态 native_job 时拒绝归档（词表跟 jobs 不同，独立查）', async () => {
    const p = await createProject('archive-blocked-native')
    const tokenId = await projectTokenId(p.id)
    const nativeJobId = insertNativeJob(p.id, 'archive-blocked-native', tokenId, 'running')

    const res = await patch(p.id, { state: 'archived' }, await adminCookie())
    expect(res.status).toBe(409)
    const json = (await res.json()) as { code: string; error: string }
    expect(json.code).toBe('PROJECT_HAS_ACTIVE_JOBS')
    expect(json.error).toContain(nativeJobId)
  })

  test('恢复：state 变回 active，但已撤销的 token 不会自动复活', async () => {
    const p = await createProject('archive-then-restore')
    const tokenId = await projectTokenId(p.id)
    await patch(p.id, { state: 'archived' }, await adminCookie())

    const res = await patch(p.id, { state: 'active' }, await adminCookie())
    expect(res.status).toBe(200)

    const list = (await (
      await app.request('/api/projects', { headers: { Cookie: await adminCookie() } })
    ).json()) as { items: { id: string; state: string; tokens: { id: string; revokedAt: number | null }[] }[] }
    const row = list.items.find((i) => i.id === p.id)!
    expect(row.state).toBe('active')
    // 同归档那条的判据：先验"token 还在列表里"，再验"它没被复活"。少了前一句时，
    // `find(...)?.revokedAt` 收到 undefined，`.not.toBeNull()` 会把"token 不见了"放行。
    const stillRevoked = row.tokens.find((t) => t.id === tokenId)
    expect(stillRevoked, '恢复项目不该把 token 从列表里弄消失').toBeDefined()
    expect(stillRevoked!.revokedAt, '已撤销的 token 不该被恢复操作复活').not.toBeNull() // 没有复活
  })

  test('需要 admin：readonly 403，未登录 401，都不产生副作用', async () => {
    const p = await createProject('archive-guard')

    const anon = await patch(p.id, { state: 'archived' })
    expect(anon.status).toBe(401)

    const ro = await patch(p.id, { state: 'archived' }, await readonlyCookie())
    expect(ro.status).toBe(403)

    const list = (await (
      await app.request('/api/projects', { headers: { Cookie: await adminCookie() } })
    ).json()) as { items: { id: string; state: string }[] }
    expect(list.items.find((i) => i.id === p.id)!.state).toBe('active')
  })

  test('project 不存在 → 404', async () => {
    const res = await patch('prj_not_exist', { state: 'archived' }, await adminCookie())
    expect(res.status).toBe(404)
  })

  // state 现在是 optional（追加需求：description 要能独立于 state 单独改），空 body
  // 因此不再是"缺字段"的错误——是"这次请求两个字段都不碰"的合法 no-op。
  test('空 body（不带 state/description）→ 200，无副作用', async () => {
    const p = await createProject('archive-empty-body')
    const res = await app.request(`/api/projects/${p.id}`, {
      method: 'PATCH',
      headers: { Cookie: await adminCookie(), 'Content-Type': 'application/json' },
      body: '{}',
    })
    expect(res.status).toBe(200)
    const list = (await (
      await app.request('/api/projects', { headers: { Cookie: await adminCookie() } })
    ).json()) as { items: { id: string; state: string }[] }
    expect(list.items.find((i) => i.id === p.id)!.state).toBe('active')
  })

  test('state 传非法枚举值 → 400 INVALID_BODY', async () => {
    const p = await createProject('archive-bad-state-value')
    const res = await app.request(`/api/projects/${p.id}`, {
      method: 'PATCH',
      headers: { Cookie: await adminCookie(), 'Content-Type': 'application/json' },
      body: JSON.stringify({ state: 'bogus' }),
    })
    expect(res.status).toBe(400)
    expect(((await res.json()) as { code: string }).code).toBe('INVALID_BODY')
  })
})

// ─────────────────────────────────────────────
// 项目说明（用户追加需求，2026-09-04）：POST 可选带、PATCH 能独立改、三态语义
// ─────────────────────────────────────────────
describe('项目说明', () => {
  async function createProject(name: string, description?: string | null): Promise<{ id: string }> {
    const res = await app.request('/api/projects', {
      method: 'POST',
      headers: { Cookie: await adminCookie(), 'Content-Type': 'application/json' },
      body: JSON.stringify({ name, description }),
    })
    return (await res.json()) as { id: string }
  }

  async function descriptionOf(projectId: string): Promise<string | null> {
    const list = (await (
      await app.request('/api/projects', { headers: { Cookie: await adminCookie() } })
    ).json()) as { items: { id: string; description: string | null }[] }
    return list.items.find((i) => i.id === projectId)!.description
  }

  test('POST 建项目时可以带 description，GET 如实返回', async () => {
    const p = await createProject('desc-on-create', 'CI 冒烟测试')
    expect(await descriptionOf(p.id)).toBe('CI 冒烟测试')
  })

  test('POST 不带 description → null（不是空字符串，不是"没有这个字段"）', async () => {
    const p = await createProject('desc-absent')
    expect(await descriptionOf(p.id)).toBeNull()
  })

  test('PATCH 只改 description，不碰 state', async () => {
    const p = await createProject('desc-patch-only')
    const res = await app.request(`/api/projects/${p.id}`, {
      method: 'PATCH',
      headers: { Cookie: await adminCookie(), 'Content-Type': 'application/json' },
      body: JSON.stringify({ description: '这是一个测试项目' }),
    })
    expect(res.status).toBe(200)
    expect(await descriptionOf(p.id)).toBe('这是一个测试项目')
    const list = (await (
      await app.request('/api/projects', { headers: { Cookie: await adminCookie() } })
    ).json()) as { items: { id: string; state: string }[] }
    expect(list.items.find((i) => i.id === p.id)!.state).toBe('active') // 没被 PATCH 碰过
  })

  test('PATCH description:null 显式清空；传空白字符串归一化成 null', async () => {
    const p = await createProject('desc-clear', '原有说明')
    await app.request(`/api/projects/${p.id}`, {
      method: 'PATCH',
      headers: { Cookie: await adminCookie(), 'Content-Type': 'application/json' },
      body: JSON.stringify({ description: null }),
    })
    expect(await descriptionOf(p.id)).toBeNull()

    await app.request(`/api/projects/${p.id}`, {
      method: 'PATCH',
      headers: { Cookie: await adminCookie(), 'Content-Type': 'application/json' },
      body: JSON.stringify({ description: '   \n  ' }),
    })
    expect(await descriptionOf(p.id)).toBeNull()
  })

  test('归档时顺带传 description：两个字段同一个请求一起生效', async () => {
    const p = await createProject('desc-with-archive')
    const res = await app.request(`/api/projects/${p.id}`, {
      method: 'PATCH',
      headers: { Cookie: await adminCookie(), 'Content-Type': 'application/json' },
      body: JSON.stringify({ state: 'archived', description: '归档时补的说明' }),
    })
    expect(res.status).toBe(200)
    expect(await descriptionOf(p.id)).toBe('归档时补的说明')
    const list = (await (
      await app.request('/api/projects', { headers: { Cookie: await adminCookie() } })
    ).json()) as { items: { id: string; state: string }[] }
    expect(list.items.find((i) => i.id === p.id)!.state).toBe('archived')
  })

  test('description 超过长度上限 → 400 INVALID_BODY', async () => {
    const p = await createProject('desc-too-long')
    const res = await app.request(`/api/projects/${p.id}`, {
      method: 'PATCH',
      headers: { Cookie: await adminCookie(), 'Content-Type': 'application/json' },
      body: JSON.stringify({ description: 'x'.repeat(2001) }),
    })
    expect(res.status).toBe(400)
  })
})

// ─────────────────────────────────────────────
// 最近构建时间 / 构建次数（用户追加需求，2026-09-04）——归档确认框据此回答"这个项目
// 现在还在不在用"。🔴 两张表都要算：native_jobs-only 的项目不能显示成"从没构建过"，
// 那正好会诱导人去归档一个在用的项目（team-lead 明确点名这是最危险的一个 bug）。
// ─────────────────────────────────────────────
describe('构建统计（jobs + native_jobs 合计）', () => {
  async function createProject(name: string): Promise<{ id: string; token: string }> {
    const res = await app.request('/api/projects', {
      method: 'POST',
      headers: { Cookie: await adminCookie(), 'Content-Type': 'application/json' },
      body: JSON.stringify({ name }),
    })
    return (await res.json()) as { id: string; token: string }
  }

  async function projectTokenId(projectId: string): Promise<string> {
    const list = (await (
      await app.request('/api/projects', { headers: { Cookie: await adminCookie() } })
    ).json()) as { items: { id: string; tokens: { id: string }[] }[] }
    return list.items.find((i) => i.id === projectId)!.tokens[0]!.id
  }

  function insertJob(projectId: string, project: string, createdAt: number, status = 'succeeded'): void {
    db.insert(jobsTable)
      .values({
        id: newJobId(),
        projectId,
        project,
        command: ['echo', 'hi'],
        artifacts: [],
        imageTag: 'test:latest',
        // eslint-disable-next-line @typescript-eslint/no-explicit-any
        config: {} as any,
        syncRulesHash: 'sha256:test',
        status: status as never,
        jobSecret: 'js_test',
        createdAt,
      })
      .run()
  }

  function insertNativeJob(projectId: string, project: string, submitTokenId: string, createdAt: number, status = 'succeeded'): void {
    db.insert(nativeJobsTable)
      .values({
        id: `njb_${newJobId().slice(4)}`,
        projectId,
        project,
        submitTokenId,
        target: 'ios.preflight',
        status: status as never,
        jobSecret: 'js_test',
        createdAt,
      })
      .run()
  }

  async function statsOf(projectId: string): Promise<{ buildCount: number; lastBuildAt: number | null }> {
    const list = (await (
      await app.request('/api/projects', { headers: { Cookie: await adminCookie() } })
    ).json()) as { items: { id: string; buildCount: number; lastBuildAt: number | null }[] }
    const item = list.items.find((i) => i.id === projectId)!
    return { buildCount: item.buildCount, lastBuildAt: item.lastBuildAt }
  }

  test('从没构建过：buildCount=0，lastBuildAt=null', async () => {
    const p = await createProject('stats-never-built')
    expect(await statsOf(p.id)).toEqual({ buildCount: 0, lastBuildAt: null })
  })

  // 🔴 核心回归：只有 native_jobs、jobs 表里一条都没有的项目（对应生产的 acme_iOS：
  // jobs=0、native=19），不能被显示成"从没构建过"。
  test('只有 native_jobs 的项目（acme_iOS 那种）——不能显示成"从没构建过"', async () => {
    const p = await createProject('stats-native-only')
    const tokenId = await projectTokenId(p.id)
    insertNativeJob(p.id, 'stats-native-only', tokenId, 1000)
    insertNativeJob(p.id, 'stats-native-only', tokenId, 2000)
    insertNativeJob(p.id, 'stats-native-only', tokenId, 3000)

    const stats = await statsOf(p.id)
    expect(stats.buildCount).toBe(3)
    expect(stats.lastBuildAt).toBe(3000)
  })

  test('只有 jobs 的项目——正常统计', async () => {
    const p = await createProject('stats-jobs-only')
    insertJob(p.id, 'stats-jobs-only', 1000)
    insertJob(p.id, 'stats-jobs-only', 5000)

    const stats = await statsOf(p.id)
    expect(stats.buildCount).toBe(2)
    expect(stats.lastBuildAt).toBe(5000)
  })

  test('jobs 与 native_jobs 都有——合计次数，取两者里最新的时间', async () => {
    const p = await createProject('stats-both')
    const tokenId = await projectTokenId(p.id)
    insertJob(p.id, 'stats-both', 1000)
    insertJob(p.id, 'stats-both', 2000)
    insertNativeJob(p.id, 'stats-both', tokenId, 1500)
    insertNativeJob(p.id, 'stats-both', tokenId, 9000) // native 里最新，应该是全局最新

    const stats = await statsOf(p.id)
    expect(stats.buildCount).toBe(4)
    expect(stats.lastBuildAt).toBe(9000)
  })

  test('不同 project 的统计互不串——一个项目的构建不会算进另一个项目', async () => {
    const a = await createProject('stats-isolation-a')
    const b = await createProject('stats-isolation-b')
    insertJob(a.id, 'stats-isolation-a', 1000)
    insertJob(a.id, 'stats-isolation-a', 2000)
    insertJob(b.id, 'stats-isolation-b', 5000)

    expect(await statsOf(a.id)).toEqual({ buildCount: 2, lastBuildAt: 2000 })
    expect(await statsOf(b.id)).toEqual({ buildCount: 1, lastBuildAt: 5000 })
  })
})

// ─────────────────────────────────────────────
// 归档后名字复用（条件唯一索引依赖——待 team-lead 放行迁移号后这里才会真正跑通，
// 目前迁移已在本地注册，见 docs/design/23 §五 A.2）
// ─────────────────────────────────────────────
describe('归档后名字复用', () => {
  async function createProject(name: string): Promise<{ id: string }> {
    const res = await app.request('/api/projects', {
      method: 'POST',
      headers: { Cookie: await adminCookie(), 'Content-Type': 'application/json' },
      body: JSON.stringify({ name }),
    })
    return (await res.json()) as { id: string }
  }

  test('归档后可以用同一个名字重新创建一个新项目', async () => {
    const first = await createProject('reused-name')
    const archiveRes = await app.request(`/api/projects/${first.id}`, {
      method: 'PATCH',
      headers: { Cookie: await adminCookie(), 'Content-Type': 'application/json' },
      body: JSON.stringify({ state: 'archived' }),
    })
    expect(archiveRes.status).toBe(200)

    const second = await app.request('/api/projects', {
      method: 'POST',
      headers: { Cookie: await adminCookie(), 'Content-Type': 'application/json' },
      body: JSON.stringify({ name: 'reused-name' }),
    })
    expect(second.status).toBe(200)
    const secondBody = (await second.json()) as { id: string }
    expect(secondBody.id).not.toBe(first.id)
  })

  test('未归档时同名仍然 409 NAME_TAKEN（条件唯一索引没有放松普通重名校验）', async () => {
    await createProject('still-active-name')
    const res = await app.request('/api/projects', {
      method: 'POST',
      headers: { Cookie: await adminCookie(), 'Content-Type': 'application/json' },
      body: JSON.stringify({ name: 'still-active-name' }),
    })
    expect(res.status).toBe(409)
    expect(((await res.json()) as { code: string }).code).toBe('NAME_TAKEN')
  })
})

async function readonlyCookie(): Promise<string> {
  const token = 'fgv_ro_projects'
  const { tokens: tokensTable } = await import('../db/schema.ts')
  const { hashToken } = await import('../lib/token.ts')
  const { now } = await import('../lib/time.ts')
  db.insert(tokensTable)
    .values({ id: 'tok_ro_projects', kind: 'page', role: 'readonly', hash: hashToken(token), name: '只读', createdAt: now() })
    .run()
  const res = await app.request('/api/session', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ token }),
  })
  return cookieFrom(res.headers)
}


/** 递归收集 JSON 的全部键名/字符串值（hash 红线断言 ②③ 用）。 */
function collectKeys(v: unknown, acc: string[] = []): string[] {
  if (Array.isArray(v)) {
    for (const item of v) collectKeys(item, acc)
  } else if (v !== null && typeof v === 'object') {
    for (const [k, val] of Object.entries(v)) {
      acc.push(k)
      collectKeys(val, acc)
    }
  }
  return acc
}

function collectStringValues(v: unknown, acc: string[] = []): string[] {
  if (Array.isArray(v)) {
    for (const item of v) collectStringValues(item, acc)
  } else if (v !== null && typeof v === 'object') {
    for (const val of Object.values(v)) collectStringValues(val, acc)
  } else if (typeof v === 'string') {
    acc.push(v)
  }
  return acc
}
