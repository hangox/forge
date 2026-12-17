// manager/src/__tests__/client-releases.test.ts
//
// CLI 分发（docs/design/24 §5/§10）的 HTTP 层集成测试。手法同 api-relays.test.ts
// （createApp() + app.request() + :memory: 真迁移链 + 真实临时目录落盘）。
//
// 【按什么顺序排】不按"端点"排，按**风险**排：越容易"错了但什么都不响"的越在前。
// §10 明确要求测的几条各自有专门的用例，注释里标了对应条款。
//
// ⚠️ 为什么每个断言都先看 status 再看 code：只断言 status 时，"409 因为版本冲突"与
// "409 因为状态机不允许"在测试里等价，而它们给调用方的下一步动作完全不同（§㉞）。

import { createHash, randomBytes } from 'node:crypto'
import { gzipSync } from 'node:zlib'
import { mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, statSync, unlinkSync, existsSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import type Database from 'better-sqlite3'
import type { Hono } from 'hono'
import { afterEach, beforeEach, describe, expect, test } from 'vitest'
import { eq } from 'drizzle-orm'
import { createApp } from '../app.ts'
import { closeDb, openDb, type Db } from '../db/client.ts'
import { clientReleaseAssets, clientReleases, clientReleaseStoreMeta, tokens as tokensTable } from '../db/schema.ts'
import type { Config } from '../lib/config.ts'
import { now } from '../lib/time.ts'
import { hashToken } from '../lib/token.ts'
import { newReleaseToken, newTokenId } from '../lib/id.ts'
import { DownloadSemaphore } from '../lib/client-release-store.ts'

const BOOTSTRAP_KEY = 'test-bootstrap-key'
const MAC = 'macos-arm64' as const
const LINUX = 'linux-x86_64' as const
/** 2026-09-12 新增的第三个平台。**只在 KNOWN 里，不在 REQUIRED**——下面两条 🔴 用例专门钉这个区别。 */
const AARCH64 = 'linux-aarch64' as const
/** 2026-12-01 新增的 Intel Mac 平台。同样只在 KNOWN 里，不在 REQUIRED。 */
const MAC_X64 = 'macos-x86_64' as const

let sqlite: Database.Database
let db: Db
let app: Hono
let config: Config
let storeDir: string

beforeEach(() => {
  const opened = openDb(':memory:')
  sqlite = opened.sqlite
  db = opened.db
  storeDir = mkdtempSync(join(tmpdir(), 'forge-client-releases-'))
  config = {
    port: 0,
    dbPath: ':memory:',
    bootstrapKey: BOOTSTRAP_KEY,
    protocolCompatibility: 'observe',
    clientReleasesDir: storeDir,
  }
  ;({ app } = createApp(db, config))
})

afterEach(() => {
  closeDb(sqlite)
  rmSync(storeDir, { recursive: true, force: true })
})

// ─────────────────────────────────────────────
// 测试脚手架
// ─────────────────────────────────────────────

async function cookieForBootstrap(): Promise<string> {
  const res = await app.request('/api/session', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ token: BOOTSTRAP_KEY }),
  })
  const raw = res.headers.get('set-cookie')
  if (!raw) throw new Error('登录没有返回 Set-Cookie（探针失效：后面的会话用例全部无意义）')
  return raw.split(';')[0]!
}

/** 直插一条有效的 release token（绕开被测的发行端点），返回明文。 */
function insertReleaseToken(name = 'ci'): string {
  const plain = newReleaseToken()
  db.insert(tokensTable)
    .values({ id: newTokenId(), kind: 'release', role: 'admin', hash: hashToken(plain), name, createdAt: now() })
    .run()
  return plain
}

function gz(content: string | Uint8Array): Uint8Array {
  return gzipSync(typeof content === 'string' ? Buffer.from(content, 'utf8') : Buffer.from(content))
}

async function call(method: string, path: string, opts: { token?: string; cookie?: string; body?: unknown; raw?: Uint8Array } = {}) {
  const headers: Record<string, string> = {}
  if (opts.token) headers.Authorization = `Bearer ${opts.token}`
  if (opts.cookie) headers.Cookie = opts.cookie
  // 不用 BodyInit 这个名字：本仓库 tsconfig 没引 DOM lib，这里按 app.request 实际接受的
  // 三种入参形状（字符串 / 字节 / 流）联合声明即可。
  let body: string | Uint8Array | ReadableStream<Uint8Array> | undefined
  if (opts.raw !== undefined) {
    headers['Content-Type'] = 'application/octet-stream'
    body = opts.raw
  } else if (opts.body !== undefined) {
    headers['Content-Type'] = 'application/json'
    body = JSON.stringify(opts.body)
  }
  const res = await app.request(path, { method, headers, body })
  const text = await res.text()
  let json: Record<string, unknown> | null = null
  try {
    json = text.length > 0 ? JSON.parse(text) : null
  } catch {
    json = null
  }
  return { status: res.status, json, headers: res.headers, text }
}

const putGz = (token: string, version: string, platform: string, content: string | Uint8Array, query = '') =>
  call('PUT', `/v1/admin/client-releases/${version}/${platform}${query}`, { token, raw: gz(content) })

/** 走完 PUT 两个平台 + finalize，停在 staged。 */
async function stageBoth(token: string, version: string, macContent = `mac-${version}`, linuxContent = `linux-${version}`) {
  const a = await putGz(token, version, MAC, macContent)
  const b = await putGz(token, version, LINUX, linuxContent)
  // 200 也接受：同一个 tag 重跑时两次 PUT 都是幂等 200（首次 201 由专门的用例钉）。
  expect([a.status, b.status], `PUT 两个平台应成功: ${JSON.stringify([a.json, b.json])}`).toEqual([expect.any(Number), expect.any(Number)])
  for (const r of [a, b]) {
    expect([200, 201], `PUT 应成功，实际 ${r.status} ${r.text}`).toContain(r.status)
  }
  const f = await call('POST', `/v1/admin/client-releases/${version}/finalize`, { token })
  expect(f.status, `finalize 应成功: ${f.text}`).toBe(200)
  return { a, b, f }
}

function releaseRow(version: string) {
  return db.select().from(clientReleases).where(eq(clientReleases.version, version)).get()
}
function assetRows(version: string) {
  return db.select().from(clientReleaseAssets).where(eq(clientReleaseAssets.version, version)).all()
}

// ─────────────────────────────────────────────
// §5.2 写入顺序与状态机
// ─────────────────────────────────────────────

describe('§5.2 PUT / finalize / activate 的状态机', () => {
  test('第一次 PUT 就创建 client_releases 行（FK 要求 parent 先存在），状态停在 uploading', async () => {
    const tok = insertReleaseToken()
    const res = await putGz(tok, '0.9.0', MAC, 'm')
    expect(res.status).toBe(201)
    const row = releaseRow('0.9.0')
    // 原始事实 + 结论：少了前半，"行存在但状态是别的值"会被 toBe('uploading') 一句话糊过
    console.log('release 行原始值:', JSON.stringify(row))
    expect(row?.state).toBe('uploading')
    expect(row?.origin).toBe('ci')
    expect(assetRows('0.9.0').length).toBe(1)
  })

  test('🔴 只 PUT 一个平台时 finalize 必须失败且停在 uploading（§10"半成品不算数"）', async () => {
    const tok = insertReleaseToken()
    await putGz(tok, '0.9.0', MAC, 'm')
    const f = await call('POST', '/v1/admin/client-releases/0.9.0/finalize', { token: tok })
    expect([f.status, f.json?.code], `应 409 RELEASE_INCOMPLETE，实际: ${f.text}`).toEqual([409, 'RELEASE_INCOMPLETE'])
    expect(releaseRow('0.9.0')?.state).toBe('uploading')
    // 半成品连 activate 都该进不去（它压根到不了 staged）
    const a = await call('POST', '/v1/admin/client-releases/0.9.0/activate', { token: tok, body: { expectedCurrentVersion: null } })
    expect(a.status).toBe(409)
    expect(a.json?.code).toBe('RELEASE_WRONG_STATE')
  })

  test('finalize 齐了两个平台 → staged，且 latest 不变；activate 之后 latest 才切', async () => {
    const tok = insertReleaseToken()
    await stageBoth(tok, '0.9.0')
    expect(releaseRow('0.9.0')?.state).toBe('staged')

    const empty = await call('GET', '/v1/client/latest')
    expect([empty.status, empty.json?.code]).toEqual([404, 'RELEASE_STORE_EMPTY'])

    const act = await call('POST', '/v1/admin/client-releases/0.9.0/activate', { token: tok, body: { expectedCurrentVersion: null } })
    expect(act.status, act.text).toBe(200)
    const latest = await call('GET', '/v1/client/latest')
    expect(latest.json?.version).toBe('0.9.0')
    expect(latest.json?.origin).toBe('ci')
    expect(releaseRow('0.9.0')?.activatedBy).toBe('release-key')
  })

  // ─────────────────────────────────────────────
  // 🔴 不变量 1：历史版本（只有两个平台）不能被新平台卡住
  // ─────────────────────────────────────────────
  test('🔴 不变量 1：只有两个平台（没有 linux-aarch64）的历史 release，finalize / activate / restore 全部通过', async () => {
    // 这一条测的**不是**新平台能不能用，是**老版本会不会被新平台弄坏**：
    // v0.14.x 及以前的每一条 release 都只有两个平台，而 finalize 与 publishTransition
    // 两处齐全性检查若用了 KNOWN（= REQUIRED + aarch64），它们会集体报 RELEASE_INCOMPLETE
    // ——现象是所有历史版本发不出去、管理页发布按钮全灰。
    //
    // §㊸ 自查：**有没有一个更笨的实现也能通过这条？**
    //   「REQUIRED 直接写成 KNOWN 的别名」⇒ `stageBoth` 里那句 finalize 应 200 会当场红。
    //   ⇒ 这条验收对"两集合没真的拆开"是有判别力的。下面第一条断言就是在钉这个前提。
    const tok = insertReleaseToken()
    await stageBoth(tok, '0.9.0')
    const platforms = assetRows('0.9.0').map((a) => a.platform)
    console.log('原始事实: 0.9.0 实际入库的平台 =', JSON.stringify(platforms))
    expect(platforms, '前提：这条 release 必须真的没有 aarch64，否则下面全是空转').not.toContain(AARCH64)
    expect(releaseRow('0.9.0')?.state, 'finalize 必须放行两平台的历史版本').toBe('staged')

    const act = await call('POST', '/v1/admin/client-releases/0.9.0/activate', { token: tok, body: { expectedCurrentVersion: null } })
    console.log('原始事实: 两平台历史版本 activate →', act.status, act.text.slice(0, 160))
    expect(act.status, `两平台的历史版本必须能发布，实际: ${act.text}`).toBe(200)
    expect((await call('GET', '/v1/client/latest')).json?.version).toBe('0.9.0')

    // restore 是**另一个**齐全性检查调用点（publishTransition 被两条边共用，但只测 activate
    // 会漏掉"这条边将来被拆成两份实现"的回归）。走完整的 yanked → published。
    const yank = await call('POST', '/v1/admin/client-releases/0.9.0/yank', { token: tok })
    expect(yank.status, yank.text).toBe(200)
    expect((await call('GET', '/v1/client/latest')).json?.code).toBe('RELEASE_STORE_EMPTY')
    const restore = await call('POST', '/v1/admin/client-releases/0.9.0/restore', { token: tok, body: { expectedCurrentVersion: null } })
    console.log('原始事实: 两平台历史版本 restore →', restore.status, restore.text.slice(0, 160))
    expect(restore.status, `两平台的历史版本必须能 restore，实际: ${restore.text}`).toBe(200)
    expect((await call('GET', '/v1/client/latest')).json?.version).toBe('0.9.0')
  })

  test('🔴 不变量 3：linux-aarch64 能上传、能入库、能下载；瞎编的平台名上传/下载两侧都仍然拒绝', async () => {
    const tok = insertReleaseToken()

    // ③ 下载与上传都用 KNOWN 做白名单 ⇒ 用 REQUIRED 会让这返回 400，而包明明已经在库里
    const put = await putGz(tok, '0.10.0', AARCH64, 'aarch64-payload')
    console.log('原始事实: PUT linux-aarch64 →', put.status, put.text.slice(0, 160))
    expect([put.status, put.json?.platform], `aarch64 必须能上传，实际: ${put.text}`).toEqual([201, AARCH64])

    // 反证：白名单是"认不认识"，不是"来者不拒"——瞎编的名字两侧都要被拒，且拒的码是同一个
    const badPut = await putGz(tok, '0.10.0', 'windows-arm64', 'nope')
    expect([badPut.status, badPut.json?.code]).toEqual([400, 'UNSUPPORTED_CLIENT_PLATFORM'])
    const badGet = await call('GET', `/v1/client/releases/0.10.0/download/windows-arm64`)
    expect([badGet.status, badGet.json?.code]).toEqual([400, 'UNSUPPORTED_CLIENT_PLATFORM'])

    // 补齐必需的两个平台 → finalize 放行（aarch64 不该让它失败，但它自己也不该被丢掉）
    await putGz(tok, '0.10.0', MAC, 'm')
    await putGz(tok, '0.10.0', LINUX, 'l')
    const f = await call('POST', '/v1/admin/client-releases/0.10.0/finalize', { token: tok })
    expect(f.status, f.text).toBe(200)
    const platforms = assetRows('0.10.0').map((a) => a.platform).sort()
    console.log('原始事实: 三平台 release 入库的平台 =', JSON.stringify(platforms))
    // 这条钉的是"种子导入遍历/DB 列枚举那几处白名单也生效了"——少了任何一处，aarch64 会
    // 在库里消失，而 finalize 照样绿（§91：讨喜的结果最容易被放过）
    expect(platforms).toEqual([AARCH64, LINUX, MAC].sort())

    const act = await call('POST', '/v1/admin/client-releases/0.10.0/activate', { token: tok, body: { expectedCurrentVersion: null } })
    expect(act.status, act.text).toBe(200)

    // ③ 真把 aarch64 的字节下下来（"能被下载"的证据是字节，不是状态码好看）
    const dl = await call('GET', `/v1/client/releases/0.10.0/download/${AARCH64}`)
    expect(dl.status, `linux-aarch64 的包必须可下载，实际: ${dl.text}`).toBe(200)
    expect(dl.headers.get('x-forge-client-version')).toBe('0.10.0')
    // 反证：下到的是 aarch64 那一份的字节，且与 linux 那份**不同**——否则上面那条
    // （下载端点 200）在"按平台取错了对象"时也会通过（本仓库 §72 那个 404 JSON 的手法）
    const bytesOf = async (platform: string) =>
      Buffer.from(await (await app.request(`/v1/client/releases/0.10.0/download/${platform}`)).arrayBuffer())
    const shaOf = (b: Buffer) => createHash('sha256').update(b).digest('hex')
    const [own, other] = [shaOf(await bytesOf(AARCH64)), shaOf(await bytesOf(LINUX))]
    const declared = assetRows('0.10.0').find((a) => a.platform === AARCH64)!.sha256
    console.log('原始事实: aarch64 下载字节 sha =', own.slice(0, 16), '| DB 记的 =', declared.slice(0, 16), '| linux 那份 =', other.slice(0, 16))
    expect(own).toBe(declared)
    expect(own).not.toBe(other)
  })

  test('macos-x86_64 能上传、finalize 保留、activate 后可按精确字节下载', async () => {
    const tok = insertReleaseToken()
    const put = await putGz(tok, '0.26.0', MAC_X64, 'intel-mac-payload')
    expect([put.status, put.json?.platform], `macos-x86_64 必须能上传，实际: ${put.text}`).toEqual([201, MAC_X64])

    await putGz(tok, '0.26.0', MAC, 'arm-mac-payload')
    await putGz(tok, '0.26.0', LINUX, 'linux-payload')
    const fin = await call('POST', '/v1/admin/client-releases/0.26.0/finalize', { token: tok })
    expect(fin.status, fin.text).toBe(200)
    expect(assetRows('0.26.0').map((a) => a.platform).sort()).toEqual([LINUX, MAC, MAC_X64].sort())

    const act = await call('POST', '/v1/admin/client-releases/0.26.0/activate', { token: tok, body: { expectedCurrentVersion: null } })
    expect(act.status, act.text).toBe(200)

    const dl = await call('GET', `/v1/client/releases/0.26.0/download/${MAC_X64}`)
    expect(dl.status, `macos-x86_64 必须可下载，实际: ${dl.text}`).toBe(200)
    const body = Buffer.from(await (await app.request(`/v1/client/releases/0.26.0/download/${MAC_X64}`)).arrayBuffer())
    const actualSha = createHash('sha256').update(body).digest('hex')
    const declaredSha = assetRows('0.26.0').find((a) => a.platform === MAC_X64)!.sha256
    expect(actualSha).toBe(declaredSha)
  })

  test('🔴 uploading 的版本请求精确下载必须失败，但 staged 可以下载（§10 两条可见性规则）', async () => {
    const tok = insertReleaseToken()
    await putGz(tok, '0.9.1', MAC, 'm')
    const up = await call('GET', `/v1/client/releases/0.9.1/download/${MAC}`)
    expect([up.status, up.json?.code]).toEqual([409, 'RELEASE_WRONG_STATE'])

    // 补第二个平台 → staged，精确下载立刻可用（发布负责人要在 activate 前验包）
    await putGz(tok, '0.9.1', LINUX, 'l')
    await call('POST', '/v1/admin/client-releases/0.9.1/finalize', { token: tok })
    const staged = await call('GET', `/v1/client/releases/0.9.1/download/${MAC}`)
    expect(staged.status).toBe(200)
    expect(staged.headers.get('cache-control')).toContain('immutable')
    // 而 latest 与别名端点仍然看不见它
    const latest = await call('GET', '/v1/client/latest')
    expect(latest.json?.code).toBe('RELEASE_STORE_EMPTY')
    const alias = await call('GET', `/v1/client/download/${MAC}`)
    expect(alias.json?.code).toBe('RELEASE_STORE_EMPTY')
  })

  test('yank 之后 latest 自动回落到剩余 published 里最大的；restore 与 activate 不能互换（§5.2）', async () => {
    const tok = insertReleaseToken()
    await stageBoth(tok, '0.9.0')
    await call('POST', '/v1/admin/client-releases/0.9.0/activate', { token: tok, body: { expectedCurrentVersion: null } })
    await stageBoth(tok, '0.9.1')
    await call('POST', '/v1/admin/client-releases/0.9.1/activate', { token: tok, body: { expectedCurrentVersion: '0.9.0' } })
    expect((await call('GET', '/v1/client/latest')).json?.version).toBe('0.9.1')

    // 下线坏版本 → 回落到 0.9.0，不需要"重新发布旧版本"
    const yank = await call('POST', '/v1/admin/client-releases/0.9.1/yank', { token: tok })
    expect(yank.status, yank.text).toBe(200)
    expect((await call('GET', '/v1/client/latest')).json?.version).toBe('0.9.0')
    // yank 只改状态不删文件：精确下载仍可用（取证/手动装回）
    expect((await call('GET', `/v1/client/releases/0.9.1/download/${MAC}`)).status).toBe(200)

    // 🔴 对 yanked 调 activate 必须失败，且错误文案指向 restore
    const wrong = await call('POST', '/v1/admin/client-releases/0.9.1/activate', { token: tok, body: { expectedCurrentVersion: '0.9.0' } })
    expect([wrong.status, wrong.json?.code]).toEqual([409, 'RELEASE_WRONG_STATE'])
    expect(String(wrong.json?.error)).toContain('restore')

    const back = await call('POST', '/v1/admin/client-releases/0.9.1/restore', { token: tok, body: { expectedCurrentVersion: '0.9.0' } })
    expect(back.status, back.text).toBe(200)
    expect((await call('GET', '/v1/client/latest')).json?.version).toBe('0.9.1')

    // 反证：restore 只认 yanked，对 staged 用它必须失败
    await stageBoth(tok, '0.9.2')
    const badRestore = await call('POST', '/v1/admin/client-releases/0.9.2/restore', { token: tok, body: { expectedCurrentVersion: '0.9.1' } })
    expect(badRestore.json?.code).toBe('RELEASE_WRONG_STATE')
  })

  test('CAS：expectedCurrentVersion 与实际 latest 不符 → 409，且状态不变', async () => {
    const tok = insertReleaseToken()
    await stageBoth(tok, '0.9.0')
    await call('POST', '/v1/admin/client-releases/0.9.0/activate', { token: tok, body: { expectedCurrentVersion: null } })
    await stageBoth(tok, '0.9.1')
    // 别人刚发布了 0.9.0，我这里还声明"我以为没有已发布版本"
    const stale = await call('POST', '/v1/admin/client-releases/0.9.1/activate', { token: tok, body: { expectedCurrentVersion: null } })
    expect([stale.status, stale.json?.code], stale.text).toEqual([409, 'RELEASE_CAS_CONFLICT'])
    expect(releaseRow('0.9.1')?.state).toBe('staged')
    expect((await call('GET', '/v1/client/latest')).json?.version).toBe('0.9.0')
  })

  test('🔴 CAS 也要走语义比较（compareVersions 的第二个调用点，第一版没覆盖到）', async () => {
    const tok = insertReleaseToken()
    // 造一个 published = {0.9.0, 0.10.0} 的集合——**字典序的最大值是 '0.9.0'**，
    // 语义最大的是 '0.10.0'。调用方按语义（正确）声明 expectedCurrentVersion='0.10.0'：
    //   实现正确 → 匹配 → activate 成功；
    //   CAS 那处若退化成字符串序 → actualLatest 被算成 '0.9.0' → 409。
    // 原来那条 CAS 用例用 0.9.0/0.9.1，两种排序结果相同，所以**第二个调用点的回归是静默的**
    // （reviewer 的变异测试抓出来的：字典序变异只红了算 latest 那一处）。
    await stageBoth(tok, '0.9.0')
    await call('POST', '/v1/admin/client-releases/0.9.0/activate', { token: tok, body: { expectedCurrentVersion: null } })
    await stageBoth(tok, '0.10.0')
    await call('POST', '/v1/admin/client-releases/0.10.0/activate', { token: tok, body: { expectedCurrentVersion: '0.9.0' } })

    const sanity = await call('GET', '/v1/client/latest')
    expect(sanity.json?.version, '前置条件：latest 应已是 0.10.0').toBe('0.10.0')

    await stageBoth(tok, '0.10.1')
    const act = await call('POST', '/v1/admin/client-releases/0.10.1/activate', { token: tok, body: { expectedCurrentVersion: '0.10.0' } })
    console.log('原始事实: 带 0.10.x 的 CAS activate →', act.status, act.text.slice(0, 150))
    expect(act.status, `CAS 应认出语义最大的 0.10.0，却被拒: ${act.text}`).toBe(200)
    expect((await call('GET', '/v1/client/latest')).json?.version).toBe('0.10.1')
  })
})

// ─────────────────────────────────────────────
// §5.2 那条最重的：先比较再碰最终路径
// ─────────────────────────────────────────────

describe('§5.2 冲突与并发：409 不能是一句谎言', () => {
  test('同 version/platform 重传相同字节 → 幂等 200；重传不同字节 → 409 且**磁盘上那份没被碰过**', async () => {
    const tok = insertReleaseToken()
    await stageBoth(tok, '0.9.0')
    const before = assetRows('0.9.0').find((a) => a.platform === MAC)!
    const absPath = join(storeDir, before.storagePath)
    const bytesBefore = readFileSync(absPath)
    const mtimeBefore = statSync(absPath).mtimeMs
    const shaBefore = createHash('sha256').update(bytesBefore).digest('hex')

    // 幂等重传
    const again = await putGz(tok, '0.9.0', MAC, 'mac-0.9.0')
    expect([again.status, again.json?.outcome]).toEqual([200, 'idempotent'])

    // 不同字节
    const conflict = await putGz(tok, '0.9.0', MAC, 'ANOTHER-BUILD-SAME-VERSION')
    expect([conflict.status, conflict.json?.code], conflict.text).toEqual([409, 'RELEASE_ASSET_CONFLICT'])

    // 🔴 只断言 409 不够：一个"先覆盖、检测到冲突再回头报 409"的实现同样通过。
    // 必须证明文件内容与 mtime 都没变，且下载的字节仍是原来那份。
    const bytesAfter = readFileSync(absPath)
    console.log('原始事实: 冲突前 sha256=', shaBefore.slice(0, 16), '冲突后 sha256=', createHash('sha256').update(bytesAfter).digest('hex').slice(0, 16))
    expect(createHash('sha256').update(bytesAfter).digest('hex')).toBe(shaBefore)
    expect(statSync(absPath).mtimeMs).toBe(mtimeBefore)
    const dl = await app.request(`/v1/client/releases/0.9.0/download/${MAC}`)
    const dlBuf = Buffer.from(await dl.arrayBuffer())
    expect(createHash('sha256').update(dlBuf).digest('hex')).toBe(before.sha256)
  })

  test('🔴 真并发：两个不同字节的首次 PUT 同时放行 → 一个成功一个 409，且赢家 sha 与实际下载字节一致', async () => {
    const tok = insertReleaseToken()
    // 用同一个门控把两个请求卡在同一个点同时放行——串行用例测不出"两个 link 谁后写谁留下"。
    let openGate!: () => void
    const gate = new Promise<void>((r) => { openGate = r })
    const stream = (payload: Uint8Array) => {
      let sent = false
      return new ReadableStream<Uint8Array>({
        async pull(controller) {
          await gate
          if (!sent) {
            sent = true
            // 切小块，让两个 handler 在 await 上真正交错
            const half = Math.floor(payload.byteLength / 2)
            controller.enqueue(payload.slice(0, half))
            controller.enqueue(payload.slice(half))
          } else controller.close()
        },
      })
    }
    const fire = (content: string) =>
      app.request(`/v1/admin/client-releases/0.9.7/${MAC}`, {
        method: 'PUT',
        headers: { Authorization: `Bearer ${tok}`, 'Content-Type': 'application/octet-stream' },
        body: stream(gz(content)),
        // undici 的 Request 在 body 是流时强制要求 duplex 标记，否则抛
        // "duplex option is required when sending a body"——这是请求构造层的要求，与被测逻辑无关。
        duplex: 'half',
      } as RequestInit)

    const pA = fire('winner-bytes-'.repeat(400))
    const pB = fire('loser-bytes-'.repeat(400))
    openGate()
    const [ra, rb] = await Promise.all([pA, pB])
    const sa = await ra.text()
    const sb = await rb.text()
    console.log('原始事实: 两个并发 PUT 的状态 =', JSON.stringify([ra.status, rb.status]), sa.slice(0, 120), sb.slice(0, 120))

    const statuses = [ra.status, rb.status].sort()
    expect(statuses, '必须恰好一个成功、一个 409').toEqual([201, 409])

    // 赢家那一行的 sha256/storagePath 必须与实际能下载到的字节一致
    const row = assetRows('0.9.7').find((a) => a.platform === MAC)!
    // 🔴 这一版**只 PUT 了 mac 一个平台**，版本还停在 uploading，精确下载端点按 §5.1
    // 必须拒绝它（第一版在这里去下载，拿到的是正确的 409，然后测试在断言 200 上炸了——
    // 报错的是测试不是实现）。所以"赢家 sha 与实际字节一致"这条不变量直接用磁盘上
    // storagePath 指向的文件来验：那正是下载端点会发出去的同一份字节。
    const buf = readFileSync(join(storeDir, row.storagePath))
    const actualSha = createHash('sha256').update(buf).digest('hex')
    expect(actualSha, '下载的字节与 DB 记录的 sha 不符 → 发生了覆盖').toBe(row.sha256)
    expect(row.storagePath).toBe(`objects/0.9.7/${MAC}/${actualSha}.gz`)
    expect(buf.length).toBeGreaterThan(0)

    // 输家那份（另一个 hash 命名的文件）必须被清掉，且不得连带删掉赢家的
    const dir = join(storeDir, 'objects', '0.9.7', MAC)
    const files = readdirSync(dir).filter((f) => f.endsWith('.gz'))
    console.log('原始事实: 该目录下 .gz 文件数 =', files.length, files)
    expect(files.length, '输家的 orphan 未清理，或赢家的文件被误删').toBe(1)
    expect(files[0]).toBe(`${actualSha}.gz`)
  })

  test('不信任自报：PUT query 里带 sha256/origin 也不参与任何判定，origin 仍写死 ci', async () => {
    const tok = insertReleaseToken()
    const res = await putGz(tok, '0.9.3', MAC, 'real-bytes', '?origin=embedded-seed&sha256=deadbeef&sizeBytes=1')
    expect(res.status).toBe(201)
    const row = releaseRow('0.9.3')
    // 🔴 必须是**成功落库**后 origin 仍为 ci。如果实现是"看到未知参数就 400"，
    // 这条测试也会通过——但那是对的理由错的原因（它没有证明服务端忽略了自报值）。
    console.log('原始事实: status=', res.status, ' origin=', row?.origin)
    expect(res.status, '带 origin query 必须仍然成功，否则本用例证明不了"忽略"').toBe(201)
    expect(row?.origin).toBe('ci')
    expect(assetRows('0.9.3')[0]!.sha256).not.toBe('deadbeef')
    expect(assetRows('0.9.3')[0]!.sha256).toBe(createHash('sha256').update(gz('real-bytes')).digest('hex'))
  })

  test('同一个 tag 重跑（同 version 同字节）两个平台都幂等，不改变 latest', async () => {
    const tok = insertReleaseToken()
    await stageBoth(tok, '0.9.4')
    await call('POST', '/v1/admin/client-releases/0.9.4/activate', { token: tok, body: { expectedCurrentVersion: null } })
    const second = await stageBoth(tok, '0.9.4')
    expect([second.a.json?.outcome, second.b.json?.outcome]).toEqual(['idempotent', 'idempotent'])
    expect((await call('GET', '/v1/client/latest')).json?.version).toBe('0.9.4')
    // 重跑一个更旧的 tag 不该改变 latest
    await stageBoth(tok, '0.9.3')
    expect((await call('GET', '/v1/client/latest')).json?.version).toBe('0.9.4')
  })
})

// ─────────────────────────────────────────────
// §10 五类失败必须互相可区分
// ─────────────────────────────────────────────

describe('§10 五类失败的码必须互不相同', () => {
  test('未配置存储 / 空表 / 平台不支持 / asset 与 DB 不一致 —— 各自一个码', async () => {
    const tok = insertReleaseToken()

    // ② 空表（配置齐全但一条 published 都没有）
    const empty = await call('GET', '/v1/client/latest')
    expect([empty.status, empty.json?.code]).toEqual([404, 'RELEASE_STORE_EMPTY'])

    // ③ 平台不支持
    await stageBoth(tok, '0.9.0')
    await call('POST', '/v1/admin/client-releases/0.9.0/activate', { token: tok, body: { expectedCurrentVersion: null } })
    const badPlatform = await call('GET', '/v1/client/download/windows-arm64')
    expect([badPlatform.status, badPlatform.json?.code]).toEqual([400, 'UNSUPPORTED_CLIENT_PLATFORM'])

    // ④ asset 与 DB 记录不一致（文件被单独删）
    // 🔴 必须按平台取那一行：assetRows()[0] 拿到的是哪个平台不保证，删了 linux 却去下载
    // mac 会得到一个"正确的 200"，测试就变成在测别的东西（本轮就是这么错的，靠打印原始
    // 事实才发现：期望 503 却看到 200）。
    const row = assetRows('0.9.0').find((a) => a.platform === MAC)!
    unlinkSync(join(storeDir, row.storagePath))
    const gone = await call('GET', `/v1/client/releases/0.9.0/download/${MAC}`)
    console.log('原始事实: 文件被删后 exact 下载 →', gone.status, JSON.stringify(gone.json))
    expect([gone.status, gone.json?.code]).toEqual([503, 'CLIENT_RELEASE_FILE_MISSING'])
    // 🔴 不能悄悄换一个版本糊弄：响应里既没有别的版本号，也没有可下载的字节
    expect(gone.headers.get('x-forge-client-version')).toBeNull()
    // 同一版本另一个平台的文件还在 → 另一条下载仍 200，证明刚才不是"整个版本都下不了"
    const other = await app.request(`/v1/client/releases/0.9.0/download/${LINUX}`)
    expect(other.status).toBe(200)
    await other.arrayBuffer()

    // ⑤ 空 asset（该平台没传过）
    const noMac = await call('GET', '/v1/client/releases/0.9.0/download/windows-x86')
    expect(noMac.json?.code).toBe('UNSUPPORTED_CLIENT_PLATFORM') // 平台未知优先于 asset 缺失，两个不是一回事

    // ① 未配置存储 → 503，且与上面全部不同
    const unconfiguredApp = (() => {
      const c2: Config = { ...config, clientReleasesDir: undefined }
      return createApp(db, c2).app
    })()
    const res = await unconfiguredApp.request('/v1/client/latest')
    const body = await res.text()
    console.log('原始事实: 未配置存储 →', res.status, body)
    expect([res.status, JSON.parse(body).code]).toEqual([503, 'CLIENT_RELEASE_STORAGE_UNCONFIGURED'])

    const codes = new Set([empty.json!.code, badPlatform.json!.code, gone.json!.code])
    expect(codes.size, '五类里挑的三类居然同码 → §10 不成立').toBe(3)
  })

  test('别名下载在文件缺失时也是 FILE_MISSING，不回退到别的版本', async () => {
    const tok = insertReleaseToken()
    await stageBoth(tok, '0.9.0')
    await call('POST', '/v1/admin/client-releases/0.9.0/activate', { token: tok, body: { expectedCurrentVersion: null } })
    for (const a of assetRows('0.9.0')) unlinkSync(join(storeDir, a.storagePath))
    const res = await call('GET', `/v1/client/download/${LINUX}`)
    expect([res.status, res.json?.code]).toEqual([503, 'CLIENT_RELEASE_FILE_MISSING'])
  })
})

// ─────────────────────────────────────────────
// 版本号规范化与排序（§6.2）
// ─────────────────────────────────────────────

describe('§6.2 版本号规范化与 latest 排序', () => {
  test('带 v 前缀的 tag 存成去 v 的 X.Y.Z；开发构建一律拒绝入库', async () => {
    const tok = insertReleaseToken()
    const res = await putGz(tok, 'v0.9.6', MAC, 'm')
    expect(res.status).toBe(201)
    expect(res.json?.version).toBe('0.9.6')
    expect(releaseRow('0.9.6')?.version).toBe('0.9.6')
    expect(releaseRow('v0.9.6')).toBeUndefined() // 不能并存出第二条带 v 的行

    const dev = await putGz(tok, 'v0.9.6-2-g1a2b3c4', MAC, 'm')
    expect([dev.status, dev.json?.code]).toEqual([400, 'INVALID_CLIENT_VERSION'])
    const unknown = await putGz(tok, '0.1.0-unknown', MAC, 'm')
    expect(unknown.json?.code).toBe('INVALID_CLIENT_VERSION')
  })

  test('🔴 latest 用语义比较不是字典序：0.10.0 必须赢过 0.9.0', async () => {
    const tok = insertReleaseToken()
    // 故意先发布 0.10.0 再发布 0.9.0，再发布 0.9.1 —— 若按字典序，latest 会停在 '0.9.0'
    await stageBoth(tok, '0.10.0')
    await call('POST', '/v1/admin/client-releases/0.10.0/activate', { token: tok, body: { expectedCurrentVersion: null } })
    await stageBoth(tok, '0.9.0')
    await call('POST', '/v1/admin/client-releases/0.9.0/activate', { token: tok, body: { expectedCurrentVersion: '0.10.0' } })
    await stageBoth(tok, '0.9.1')
    await call('POST', '/v1/admin/client-releases/0.9.1/activate', { token: tok, body: { expectedCurrentVersion: '0.10.0' } })
    const latest = await call('GET', '/v1/client/latest')
    console.log('原始事实: published 集合 =', db.select().from(clientReleases).where(eq(clientReleases.state, 'published')).all().map((r) => r.version).join(','))
    expect(latest.json?.version, "字典序会把 latest 停在 '0.9.1'").toBe('0.10.0')
    // 管理页那个服务端算好的 latest 必须与公开端点一致（两处各算一份就会漂移）
    const cookie = await cookieForBootstrap()
    const list = await call('GET', '/api/client-releases', { cookie })
    expect((list.json?.latest as { version: string }).version).toBe('0.10.0')
  })
})

// ─────────────────────────────────────────────
// 两组入口的凭据不能互换（§6.4 / §10）
// ─────────────────────────────────────────────

describe('凭据分组：release token 与登录会话不能互用', () => {
  test('🔴 双向都拒绝：release key 调 /api/*，会话 cookie 调 /v1/admin/*', async () => {
    const tok = insertReleaseToken()
    await stageBoth(tok, '0.9.0')

    const viaReleaseKey = await call('POST', '/api/client-releases/0.9.0/activate', { token: tok, body: { expectedCurrentVersion: null } })
    console.log('原始事实: release key 打管理页端点 →', viaReleaseKey.status, JSON.stringify(viaReleaseKey.json))
    expect(viaReleaseKey.status).toBe(401)
    expect(viaReleaseKey.json?.code).toBe('BAD_TOKEN') // 会话侧根本不认这个凭据

    const viaCookie = await call('POST', '/v1/admin/client-releases/0.9.0/activate', { cookie: await cookieForBootstrap(), body: { expectedCurrentVersion: null } })
    console.log('原始事实: 会话 cookie 打发布端点 →', viaCookie.status, JSON.stringify(viaCookie.json))
    expect(viaCookie.status).toBe(401)
    expect(viaCookie.json?.code).toBe('BAD_RELEASE_KEY')
  })

  test('撤销立刻生效：没有内存缓存层（每次请求真查库）', async () => {
    const cookie = await cookieForBootstrap()
    const created = await call('POST', '/api/release-tokens', { cookie, body: { name: '要撤销的' } })
    expect(created.status, created.text).toBe(201)
    const { tokenId, token } = created.json as unknown as { tokenId: string; token: string }
    expect(token.startsWith('fgk_'), `前缀应是 fgk_，实际 ${token.slice(0, 4)}`).toBe(true)

    const ok = await putGz(token, '0.9.5', MAC, 'm')
    expect([ok.status, ok.json?.state], ok.text).toEqual([201, 'uploading'])

    const rev = await call('POST', `/api/release-tokens/${tokenId}/revoke`, { cookie })
    expect(rev.status).toBe(200)
    // 🔴 同一个 token、同一次进程生命周期内，撤销后必须**马上** 401。
    // 一旦有人为性能把有效集合缓进内存，这条会红，而"管理页看起来已撤销"不会暴露它。
    const after = await putGz(token, '0.9.5', LINUX, 'l')
    console.log('原始事实: 撤销后同 token 再 PUT →', after.status, JSON.stringify(after.json))
    expect([after.status, after.json?.code]).toEqual([401, 'BAD_RELEASE_KEY'])
    expect(releaseRow('0.9.5') && assetRows('0.9.5').length).toBe(1) // 第二次 PUT 没有留下任何痕迹

    // 幂等：重复撤销返回原 revokedAt，不是 409
    const again = await call('POST', `/api/release-tokens/${tokenId}/revoke`, { cookie })
    expect([again.status, again.json?.revokedAt]).toEqual([200, rev.json!.revokedAt])
    // 列表不回明文也不回 hash
    const list = await call('GET', '/api/release-tokens', { cookie })
    const txt = JSON.stringify(list.json)
    expect(txt).not.toContain(token)
    expect(txt).not.toContain('hash')
    console.log('原始事实: 列表 items =', txt)
    expect((list.json!.items as unknown[]).length).toBe(1)
  })

  test('表里没有有效 release token 时发布面一律 401，不是放行', async () => {
    const res = await call('PUT', `/v1/admin/client-releases/0.9.0/${MAC}`, { token: 'fgk_never-issued', raw: gz('x') })
    expect([res.status, res.json?.code]).toEqual([401, 'BAD_RELEASE_KEY'])
    const none = await call('PUT', `/v1/admin/client-releases/0.9.0/${MAC}`, { raw: gz('x') })
    // 🔴 必须同时断言 code。只断 401 时这格是"被别的测试顺带保护"：它回归了不会红，
    // 红的是另一条不相关的会话 cookie 用例——**归因会指错地方**（reviewer 指出）。
    console.log('原始事实: 完全不带 Authorization 头 →', none.status, none.text.slice(0, 120))
    expect([none.status, none.json?.code]).toEqual([401, 'BAD_RELEASE_KEY'])
    expect(releaseRow('0.9.0')).toBeUndefined()
  })
})

// ─────────────────────────────────────────────
// §5.5 请求体上限：豁免只给那一条 PUT
// ─────────────────────────────────────────────

describe('§5.5 bodyLimit 豁免的边界', () => {
  test('一个 6MiB 的合法 gzip 能穿过全局 5MiB 闸到达 store', async () => {
    const tok = insertReleaseToken()
    const big = gz(randomBuf(6 * 1024 * 1024 + 1024))
    const res = await call('PUT', `/v1/admin/client-releases/0.9.8/${MAC}`, { token: tok, raw: big })
    console.log('原始事实: 6MiB PUT →', res.status, res.text.slice(0, 160))
    expect([res.status, res.json?.code]).toEqual([201, undefined])
  }, 60_000)

  test('🔴 linux-aarch64 的 6MiB 包也能穿过全局 5MiB 闸（豁免白名单用的是 KNOWN，不是 REQUIRED）', async () => {
    // 上面那条用的是 ${MAC}——它**一直在白名单里**，所以那一格即使把白名单误写成 REQUIRED
    // 也照样绿。这条补的是那个【交叉格】：aarch64 × 大 body。
    //
    // ⚠️ 它**拦不住** 2026-09-12 那次生产事故——那次根因是 manager 没部署（跑的是旧代码），
    //    而单元测试跑的是新代码，这条当时会通过。**别把它读成"以后不会再出那种事"。**
    // 它防的是另一件事：把 app.ts:119-121 那条**只存在于注释里**的警告
    // （"用 REQUIRED 会让 linux-aarch64 的包穿不过 5 MiB 全局闸"）变成**会响的东西**——
    // 将来有人把白名单从 KNOWN 改成 REQUIRED，这里当场红，而不是等下一次发布时
    // 收到一个"看起来像凭据问题"的 413。
    const tok = insertReleaseToken()
    const big = gz(randomBuf(6 * 1024 * 1024 + 1024))
    const res = await call('PUT', `/v1/admin/client-releases/0.9.8/${AARCH64}`, { token: tok, raw: big })
    console.log('原始事实: aarch64 6MiB PUT →', res.status, res.text.slice(0, 160))
    expect([res.status, res.json?.code], `aarch64 的大包也必须被豁免，实际: ${res.text}`).toEqual([201, undefined])
  }, 60_000)

  test('macos-x86_64 的 6MiB 包也能穿过全局 5MiB 闸（豁免白名单含 macos-x86_64）', async () => {
    const tok = insertReleaseToken()
    const big = gz(randomBuf(6 * 1024 * 1024 + 1024))
    const res = await call('PUT', `/v1/admin/client-releases/0.26.0/${MAC_X64}`, { token: tok, raw: big })
    expect([res.status, res.json?.code], `macos-x86_64 的大包也必须被豁免，实际: ${res.text}`).toEqual([201, undefined])
  }, 60_000)

  test('🔴 末段不是平台名的 PUT 带 6MiB 仍必须被全局 5MiB 拦下（白名单的第二重作用）', async () => {
    // app.ts:117-118 写明这条豁免有【两重】作用，第二重是"形状恰好两段、且第二段在 KNOWN 里"，
    // 用来挡住"`PUT …/<version>/finalize`（假想的新 endpoint）顺带被豁免"这类将来才会出现的问题。
    // 在加这条之前，第二重的【成员检查】零覆盖：把 isClientReleaseUpload 退化成
    // `return m !== null`（只判形状、不判成员）的更弱实现，能通过本文件全部用例。
    //
    // ⚠️ 两条边界，别把它读大了：
    //   ① 它【不是】上面 aarch64 那条的替代品——那条钉"白名单用 KNOWN 不用 REQUIRED"，
    //      这条钉"必须真的检查成员"，两个方向。
    //   ② 退化实现下这条请求返回的是 400 UNSUPPORTED_CLIENT_PLATFORM（不经全局闸 ⇒ 落到路由 ⇒
    //      被路由自己的平台枚举挡下），**今天并不构成可利用的洞**。所以它钉的是**纵深防御**：
    //      等哪天真有人新增一个 `PUT …/:param` 端点时，这条豁免不会静默变宽。
    const tok = insertReleaseToken()
    const big = gz(randomBuf(6 * 1024 * 1024 + 1024))
    const res = await call('PUT', '/v1/admin/client-releases/0.9.6/finalize', { token: tok, raw: big })
    console.log('原始事实: PUT …/finalize 6MiB →', res.status, res.text.slice(0, 160))
    expect([res.status, res.json?.code], `末段不是平台名的大 body 不该被豁免，实际: ${res.text}`).toEqual([413, 'TOO_LARGE'])
  }, 60_000)

  test('🔴 同前缀下的 activate 带 6MiB body 仍被全局 5MiB 拦下（证明豁免没扩到前缀）', async () => {
    const tok = insertReleaseKeyPlaceholder()
    const fat = JSON.stringify({ expectedCurrentVersion: null, pad: 'x'.repeat(6 * 1024 * 1024) })
    const res = await app.request('/v1/admin/client-releases/0.9.0/activate', {
      method: 'POST',
      headers: { Authorization: `Bearer ${tok}`, 'Content-Type': 'application/json' },
      body: fat,
    })
    const body = await res.text()
    console.log('原始事实: 6MiB activate →', res.status, body.slice(0, 160))
    expect(res.status).toBe(413)
    expect(JSON.parse(body).code).toBe('TOO_LARGE')
  })

  test('超过 release 专用上限 → 413/TOO_LARGE 且不留 .incoming 残留', async () => {
    config.clientReleaseMaxBytes = 4096
    const tok = insertReleaseToken()
    const payload = gz(randomBuf(64 * 1024))
    const res = await call('PUT', `/v1/admin/client-releases/0.9.9/${MAC}`, { token: tok, raw: payload })
    console.log('原始事实:', res.status, res.text.slice(0, 200))
    expect([res.status, res.json?.code]).toEqual([413, 'TOO_LARGE'])
    await expectNoIncoming(join(storeDir, 'objects', '0.9.9'))
  })

  test('🔴 客户端中途 abort：不 2xx，且不留 .incoming 残留', async () => {
    // 我之前说"没验 undici 的 abort 语义所以测不了"——这个理由不成立（reviewer 指出）：
    // stageIncoming 收的是**任意 ReadableStream**，不需要真断连，在 seam 上喂一个
    // read() 会 reject 的流就能测到那条 catch → closeAndRemove 的路径。
    const tok = insertReleaseToken()
    let pulled = 0
    const aborting = new ReadableStream<Uint8Array>({
      pull(controller) {
        pulled += 1
        if (pulled === 1) {
          controller.enqueue(gz('partial-then-abort').slice(0, 12)) // 先给一段合法 gzip 头
          return
        }
        return Promise.reject(new Error('client aborted upload'))
      },
    })
    const res = await app.request(`/v1/admin/client-releases/0.9.99/${MAC}`, {
      method: 'PUT',
      headers: { Authorization: `Bearer ${tok}`, 'Content-Type': 'application/octet-stream' },
      body: aborting,
      duplex: 'half',
    } as RequestInit)
    const text = await res.text()
    let json: { code?: string } | null = null
    try {
      json = text.length > 0 ? JSON.parse(text) : null
    } catch {
      json = null
    }
    console.log('原始事实: 中途 reject 的上传 →', res.status, text.slice(0, 140), '| pull 次数=', pulled)
    expect(pulled, '流必须真的被读过（否则这条测的是别的东西）').toBeGreaterThanOrEqual(1)
    expect(res.ok, `abort 不该被当成成功，实际 ${res.status} ${text}`).toBe(false)
    // 🔴 真正的要点不是"给 CI 一个更好看的归因"，是**别让一次正常断连去冒
    // `[manager] unhandled error` 这条 ERROR 日志**。它走的是 lib/errors.ts 的兜底分支
    // （500 + code INTERNAL，而 INTERNAL 不在 ErrorCode 枚举里）。为正常事件而亮的红灯
    // 会让之后真正的 unhandled bug 藏进噪音里（§73 那族），所以这两条断言是钉"它没冒"。
    expect([res.status, json?.code], '客户端断连不该被报成 unhandled 500/INTERNAL').toEqual([400, 'INVALID_BODY'])
    expect(text).not.toContain('"INTERNAL"')
    // 临时文件必须被清掉；探针本身的可信度由 expectNoIncoming 里的正对照负责
    await expectNoIncoming(join(storeDir, 'objects', '0.9.99'))
    // 且 DB 里不该留下一行指向不存在文件的 asset
    expect(assetRows('0.9.99').length).toBe(0)
  })

  test('非 gzip 的 body 被拒（gzip magic 校验）', async () => {
    const tok = insertReleaseToken()
    const res = await call('PUT', `/v1/admin/client-releases/0.9.2/${MAC}`, { token: tok, raw: Buffer.from('plain text, not gzip') })
    expect([res.status, res.json?.code]).toEqual([400, 'INVALID_BODY'])
  })
})

// ─────────────────────────────────────────────
// §5.4 下载并发闸门
// ─────────────────────────────────────────────

describe('§5.4 并发下载信号量', () => {
  test('拿满许可后下载回 429 且带 Retry-After', async () => {
    const tok = insertReleaseToken()
    await stageBoth(tok, '0.9.0')
    await call('POST', '/v1/admin/client-releases/0.9.0/activate', { token: tok, body: { expectedCurrentVersion: null } })
    // 🔴 必须拿**被测那个 app** 的 deps：createApp 每次 new 一个新信号量，
    // 在 A 实例上 setMax/acquire、却向 B 实例发请求，测的就不是限流了。
    const fresh = createApp(db, config)
    const sem = fresh.deps.clientDownloads
    sem.setMax(1)
    const held = sem.acquire()
    // ✅ **保持 `.not.toBeNull()`**：`DownloadSemaphore.acquire()` 的返回类型是 `(() => void) | null`，
    // **不含 `undefined`** ⇒ 这里本来就对，不是漏改（判据：`not.toBeNull()` 只在类型含 `undefined` 时失效）。
    expect(held, '第一枚许可应能拿到').not.toBeNull()
    const res = await fresh.app.request(`/v1/client/releases/0.9.0/download/${MAC}`)
    const body = await res.text()
    console.log('原始事实: 占满后下载 →', res.status, 'Retry-After=', res.headers.get('retry-after'), body.slice(0, 120))
    expect(res.status).toBe(429)
    expect(res.headers.get('retry-after')).toBeTruthy() // ← 抛 ApiError 的写法会在这里失败
    expect(JSON.parse(body).code).toBe('RELEASE_DOWNLOAD_BUSY')
    held!()
  })

  test('🔴 释放绑在文件流 close/error 上，不是 handler 返回：用假流逐项验计数', async () => {
    const sem = new DownloadSemaphore(1)
    const { EventEmitter } = await import('node:events')
    // 只用它的 emit 来手动驱动 close/error 这两条事件——真实的文件流没法在测试里可靠地
    // "停在发送中途"，而 §10 要验的正是"释放绑在流的事件上"这个时机点。
    const fake = new EventEmitter()
    const release = sem.acquire()!
    sem.trackFile(fake as never, release)
    expect(sem.stats().active).toBe(1)

    fake.emit('data', Buffer.alloc(1234))
    expect(sem.stats().sentBytes, '字节要按实际发送计，不是 Content-Length').toBe(1234)

    // error 与 close 都来（node destroy 路径的真实形态）：只该减一次
    fake.emit('error', new Error('客户端断开'))
    expect(sem.stats().active).toBe(0)
    expect(sem.stats().aborted).toBe(1)
    fake.emit('close')
    expect(sem.stats().active, '双重释放：close 又把计数减了一次 → 会永久多放许可').toBe(0)
    expect(sem.stats().completed, 'error 之后不该再算一次 completed').toBe(0)

    // 正常读完的那一支
    const release2 = sem.acquire()!
    const ok = new EventEmitter()
    sem.trackFile(ok as never, release2)
    ok.emit('data', Buffer.alloc(10))
    ok.emit('close')
    expect(sem.stats()).toMatchObject({ active: 0, started: 2, completed: 1, aborted: 1 })
  })
})

// ─────────────────────────────────────────────
// §5.1 缓存头的两条不同规则
// ─────────────────────────────────────────────

describe('下载响应头', () => {
  test('精确版本 immutable + ETag=sha256；latest 别名 no-store', async () => {
    const tok = insertReleaseToken()
    await stageBoth(tok, '0.9.0')
    await call('POST', '/v1/admin/client-releases/0.9.0/activate', { token: tok, body: { expectedCurrentVersion: null } })
    const shaOf = (pf: string) => assetRows('0.9.0').find((a) => a.platform === pf)!.sha256
    const macSha = shaOf(MAC)
    const sha = macSha
    void shaOf
    const exact = await app.request(`/v1/client/releases/0.9.0/download/${MAC}`)
    expect(exact.headers.get('cache-control')).toBe('public, max-age=31536000, immutable')
    expect(exact.headers.get('etag')).toBe(`"${macSha}"`)
    expect(exact.headers.get('x-forge-client-version')).toBe('0.9.0')
    expect(exact.headers.get('content-length')).toBe(String(assetRows('0.9.0').find((a) => a.platform === MAC)!.sizeBytes))
    const alias = await app.request(`/v1/client/download/${MAC}`)
    expect(alias.headers.get('cache-control')).toBe('no-store')
    await alias.arrayBuffer()
  })
})

// ─────────────────────────────────────────────
// helpers
// ─────────────────────────────────────────────

function insertReleaseKeyPlaceholder(): string {
  return insertReleaseToken('pad-test')
}

/** 不可压缩的随机字节——测 body 上限时必须真这么大，gzip(重复内容) 会压成几百字节。 */
function randomBuf(n: number): Uint8Array {
  return new Uint8Array(randomBytes(n))
}

/**
 * 断言"该 release 目录下没有 `.incoming` 残留"，并**先自证这个探针看得见东西**。
 *
 * 🔴 不能直接扫了就下结论——这是 §72 那个形状：探针拿不到东西时，"确实没有残留"与
 * "有残留但看不见"完全同形。两个具体的假绿来源：
 *   ① `createWriteStream(..., {flags:'wx'})` 的 fd 是**异步打开**的，请求返回那一刻文件
 *      可能还没被创建出来 ⇒ 至少要**让出一个宏任务**再扫。下面那个 50 是给线程池留的
 *      **余量、不是判据**（实测 `setTimeout(r, 0)` 也照样抓得到；但把这句 `await` 整个删掉，
 *      清理缺失时两条用例就一起假绿——所以"让出"承重，"50" 不承重）；
 *   ② 目录不存在 / filter 拼错 / 扫错目录 ⇒ 扫描恒返回空数组，看起来正是"干净"。
 * 所以先塞一个已知 `.incoming` 进去、确认扫得到（正对照），删掉后再确认扫不到——
 * "看得见"与"看不见"由同一个探针给出，后者才是结论而不是盲区。
 * （第一版没这道正对照：反证时把清理整个删掉，两条用例照样绿——就是被 ①② 骗了。）
 */
async function expectNoIncoming(dir: string): Promise<void> {
  await new Promise((r) => setTimeout(r, 50))
  if (!existsSync(dir)) mkdirSync(dir, { recursive: true })
  const rel = (f: string[]): string[] => f.map((x) => x.replace(`${dir}/`, ''))
  const scan = (): string[] => rel(walk(dir).filter((f) => f.includes('.incoming')))
  const decoy = join(dir, '.probe-positive-control.incoming')
  writeFileSync(decoy, 'x')
  const sawDecoy = scan()
  console.log(`原始事实(正对照) ${dir}: 探针能看见已知的 .incoming 吗 =`, sawDecoy, '| 全部条目 =', rel(walk(dir)))
  // ⚠️ 用 toContain 而不是 length===1。**第一版写的是 toBe(1)，被反证当场打死**：
  // 真留着残留时这里扫到 2 个（我的诱饵 + 那份残留），于是失败的是"探针看不见"这条
  // 断言，而它说的是一句假话（探针看得很清楚，正因为看得见才数到 2）。
  // 后果比"红错一行"严重：报错会把人指向"探针坏了"，而真正的残留被藏在这条误诊后面。
  // 两件事必须各自断言：①探针看得见（toContain 诱饵）②没有残留（下面那个 toEqual([])）。
  expect(sawDecoy, `探针在 ${dir} 上看不见已知的 .incoming ⇒ 下面"无残留"那条不作数`).toContain('.probe-positive-control.incoming')
  unlinkSync(decoy)
  const leftovers = scan()
  console.log(`原始事实 ${dir}: 该目录全部条目 =`, rel(walk(dir)))
  expect(leftovers, `.incoming 残留: ${leftovers.join(', ')}`).toEqual([])
}

function walk(dir: string, out: string[] = []): string[] {
  for (const e of readdirSync(dir, { withFileTypes: true })) {
    const p = join(dir, e.name)
    if (e.isDirectory()) walk(p, out)
    else out.push(p)
  }
  return out
}
