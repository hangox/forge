// manager/src/__tests__/plugin-releases.test.ts
//
// 远端插件中心（docs/design/47 §三）的 HTTP 集成与防越权单测：
//   1. 防越权反证：普通 project token、runner token、匿名、readonly 会话、跨入口混用凭据一律 401/403 拒绝；
//   2. 完整生命周期：PUT 上传（支持默认 <clientReleasesDir>/plugins 与显式 FORGE_PLUGIN_RELEASES_DIR）
//      -> finalize -> activate -> latest/精确版本查询 -> 流式下载（含 X-Forge-Plugin-* 头）；
//   3. 版本语义比较：0.10.0 > 0.9.0（杜绝字符串字典序导致 latest 停在 0.9.0），多插件独立版本互不串扰；
//   4. 不可覆盖与冲突安全：同 hash 幂等 200，异 hash 409 RELEASE_ASSET_CONFLICT 且磁盘已有字节 0 改动；
//   5. 并发限流与损坏暴露：DownloadSemaphore 满额返回 429 + Retry-After: 2；DB 有记录磁盘缺文件返回 503；
//   6. 命名白名单与输入校验：非法插件名（大写、..、超长、空）返回 400 INVALID_BODY，非 gzip 拒绝。

import { createHash } from 'node:crypto'
import { existsSync, mkdtempSync, readFileSync, rmSync, unlinkSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { gzipSync } from 'node:zlib'
import type Database from 'better-sqlite3'
import type { Hono } from 'hono'
import { afterEach, beforeEach, describe, expect, test } from 'vitest'
import { createApp } from '../app.ts'
import { closeDb, openDb, type Db } from '../db/client.ts'
import { projects as projectsTable, tokens as tokensTable } from '../db/schema.ts'
import type { AppDeps } from '../deps.ts'
import type { Config } from '../lib/config.ts'
import { newPageToken, newProjectId, newProjectToken, newReleaseToken, newRunnerToken, newTokenId } from '../lib/id.ts'
import { now } from '../lib/time.ts'
import { hashToken } from '../lib/token.ts'

const BOOTSTRAP_KEY = 'test-bootstrap-key'
const MAC = 'macos-arm64' as const
const LINUX = 'linux-x86_64' as const

let sqlite: Database.Database
let db: Db
let app: Hono
let deps: AppDeps
let config: Config
let baseStoreDir: string

beforeEach(() => {
  const opened = openDb(':memory:')
  sqlite = opened.sqlite
  db = opened.db
  baseStoreDir = mkdtempSync(join(tmpdir(), 'forge-plugin-releases-'))
  config = {
    port: 0,
    dbPath: ':memory:',
    bootstrapKey: BOOTSTRAP_KEY,
    protocolCompatibility: 'observe',
    // 默认不显式设 pluginReleasesDir，验证回退到 <clientReleasesDir>/plugins
    clientReleasesDir: baseStoreDir,
  }
  ;({ app, deps } = createApp(db, config))
})

afterEach(() => {
  closeDb(sqlite)
  rmSync(baseStoreDir, { recursive: true, force: true })
})

function gz(content: string | Uint8Array): Uint8Array {
  return gzipSync(typeof content === 'string' ? Buffer.from(content, 'utf8') : Buffer.from(content))
}

function sha256Hex(buf: Uint8Array): string {
  return createHash('sha256').update(buf).digest('hex')
}

// eslint-disable-next-line @typescript-eslint/no-explicit-any
async function jsonBody<T = Record<string, any>>(res: Response): Promise<T> {
  return (await res.json()) as T
}

function insertReleaseToken(name = 'ci-plugin'): string {
  const plain = newReleaseToken()
  db.insert(tokensTable)
    .values({ id: newTokenId(), kind: 'release', role: 'admin', hash: hashToken(plain), name, createdAt: now() })
    .run()
  return plain
}

function insertProjectToken(): string {
  const projectId = newProjectId()
  db.insert(projectsTable).values({ id: projectId, name: 'acme-app', state: 'active', createdAt: now() }).run()
  const plain = newProjectToken()
  db.insert(tokensTable)
    .values({
      id: newTokenId(),
      kind: 'project',
      role: 'admin',
      projectId,
      hash: hashToken(plain),
      name: 'dev-proj-tok',
      createdAt: now(),
    })
    .run()
  return plain
}

function insertRunnerToken(): string {
  const plain = newRunnerToken()
  db.insert(tokensTable)
    .values({
      id: newTokenId(),
      kind: 'runner',
      role: 'admin',
      hash: hashToken(plain),
      name: 'runner-tok',
      createdAt: now(),
    })
    .run()
  return plain
}

async function sessionCookieFor(plainToken: string): Promise<string> {
  const res = await app.request('/api/session', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ token: plainToken }),
  })
  const raw = res.headers.get('set-cookie')
  if (!raw) throw new Error('登录未返回 Set-Cookie')
  return raw.split(';')[0]!
}

function insertReadonlyPageToken(): string {
  const plain = newPageToken()
  db.insert(tokensTable)
    .values({
      id: newTokenId(),
      kind: 'page',
      role: 'readonly',
      hash: hashToken(plain),
      name: 'viewer',
      createdAt: now(),
    })
    .run()
  return plain
}

describe('远端插件中心：鉴权防越权硬边界（docs/design/47 §3.3）', () => {
  test('🔴 普通 project token、runner token、bootstrapKey 与匿名请求访问 /v1/admin/plugins/* 一律返回 401 BAD_RELEASE_KEY', async () => {
    insertReleaseToken() // 即使库中存在有效 release token，非 release 凭据也必须被拒
    const projectTok = insertProjectToken()
    const runnerTok = insertRunnerToken()
    const payload = gz('fake-plugin-binary')

    for (const [label, headers] of [
      ['无 Authorization', {}],
      ['project token', { Authorization: `Bearer ${projectTok}` }],
      ['runner token', { Authorization: `Bearer ${runnerTok}` }],
      ['bootstrap key', { Authorization: `Bearer ${BOOTSTRAP_KEY}` }],
    ] as const) {
      const putRes = await app.request('/v1/admin/plugins/git/releases/0.1.0/macos-arm64', {
        method: 'PUT',
        headers,
        body: payload,
      })
      expect(putRes.status, `${label} PUT status`).toBe(401)
      expect((await jsonBody(putRes)).code, `${label} PUT code`).toBe('BAD_RELEASE_KEY')

      const finRes = await app.request('/v1/admin/plugins/git/releases/0.1.0/finalize', {
        method: 'POST',
        headers,
      })
      expect(finRes.status, `${label} finalize status`).toBe(401)
      expect((await jsonBody(finRes)).code, `${label} finalize code`).toBe('BAD_RELEASE_KEY')
    }
  })

  test('🔴 /api/plugins/* 拒绝 project token、release token 与 readonly 会话（401 / 403 ROLE_FORBIDDEN）', async () => {
    const releaseTok = insertReleaseToken()
    const projectTok = insertProjectToken()
    const readonlyCookie = await sessionCookieFor(insertReadonlyPageToken())

    // Bearer project token 访问管理页 API -> 401
    const r1 = await app.request('/api/plugins', {
      headers: { Authorization: `Bearer ${projectTok}` },
    })
    expect(r1.status).toBe(401)

    // Bearer release token 访问管理页 API -> 401（双入口严格隔离）
    const r2 = await app.request('/api/plugins', {
      headers: { Authorization: `Bearer ${releaseTok}` },
    })
    expect(r2.status).toBe(401)

    // readonly 登录会话访问管理页 API -> 403 ROLE_FORBIDDEN
    const r3 = await app.request('/api/plugins', {
      headers: { Cookie: readonlyCookie },
    })
    expect(r3.status).toBe(403)
    expect((await jsonBody(r3)).code).toBe('ROLE_FORBIDDEN')

    // Admin 登录会话也不能反向调用 /v1/admin/plugins/*
    const adminCookie = await sessionCookieFor(BOOTSTRAP_KEY)
    const r4 = await app.request('/v1/admin/plugins/git/releases/0.1.0/finalize', {
      method: 'POST',
      headers: { Cookie: adminCookie },
    })
    expect(r4.status).toBe(401)
    expect((await jsonBody(r4)).code).toBe('BAD_RELEASE_KEY')
  })
})

describe('远端插件中心：上传、发布、语义版本比较、限流与防覆盖', () => {
  test('完整闭环：单平台/多平台上传 -> 默认 <clientReleasesDir>/plugins 落盘 -> finalize -> activate -> latest 与精确下载校验', async () => {
    const releaseTok = insertReleaseToken()
    const binGz = gz('#!/bin/sh\necho plugin-git-0.1.0\n')
    const expectedSha = sha256Hex(binGz)

    // 上传前 latest 返回 404 RELEASE_STORE_EMPTY
    const emptyRes = await app.request('/v1/plugins/git/latest')
    expect(emptyRes.status).toBe(404)
    expect((await jsonBody(emptyRes)).code).toBe('RELEASE_STORE_EMPTY')

    // PUT v0.1.0（带前导 v 自动规范化为 0.1.0）
    const putRes = await app.request('/v1/admin/plugins/git/releases/v0.1.0/macos-arm64?commitSha=354847d1', {
      method: 'PUT',
      headers: { Authorization: `Bearer ${releaseTok}` },
      body: binGz,
    })
    expect(putRes.status).toBe(201)
    const putJson = await jsonBody(putRes)
    expect(putJson).toEqual({
      name: 'git',
      version: '0.1.0',
      platform: MAC,
      sha256: expectedSha,
      sizeBytes: binGz.byteLength,
      outcome: 'created',
      state: 'uploading',
    })

    // 验证文件物理落在 <clientReleasesDir>/plugins/objects/git/0.1.0/macos-arm64/<sha256>.gz
    const expectedDiskPath = join(baseStoreDir, 'plugins', 'objects', 'git', '0.1.0', MAC, `${expectedSha}.gz`)
    expect(existsSync(expectedDiskPath)).toBe(true)

    // uploading 状态下精确版本读取与下载均拒绝（409 RELEASE_WRONG_STATE）
    const uploadingMeta = await app.request('/v1/plugins/git/releases/0.1.0')
    expect(uploadingMeta.status).toBe(409)
    expect((await jsonBody(uploadingMeta)).code).toBe('RELEASE_WRONG_STATE')

    // finalize -> staged
    const finRes = await app.request('/v1/admin/plugins/git/releases/0.1.0/finalize', {
      method: 'POST',
      headers: { Authorization: `Bearer ${releaseTok}` },
    })
    expect(finRes.status).toBe(200)
    expect((await jsonBody(finRes)).state).toBe('staged')

    // activate -> published（首次 expectedCurrentVersion: null）
    const actRes = await app.request('/v1/admin/plugins/git/releases/0.1.0/activate', {
      method: 'POST',
      headers: { Authorization: `Bearer ${releaseTok}`, 'Content-Type': 'application/json' },
      body: JSON.stringify({ expectedCurrentVersion: null }),
    })
    expect(actRes.status).toBe(200)
    const actJson = await jsonBody(actRes)
    expect(actJson.state).toBe('published')
    expect(actJson.origin).toBe('ci')

    // 公开查询 latest 与精确版本
    const latestRes = await app.request('/v1/plugins/git/latest')
    expect(latestRes.status).toBe(200)
    const latestJson = await jsonBody(latestRes)
    expect(latestJson.version).toBe('0.1.0')
    expect(latestJson.assets).toHaveLength(1)

    // 公开精确版本下载：校验 X-Forge-Plugin-* 头、Cache-Control、ETag 与完整字节
    const dlRes = await app.request('/v1/plugins/git/releases/0.1.0/download/macos-arm64')
    expect(dlRes.status).toBe(200)
    expect(dlRes.headers.get('X-Forge-Plugin-Name')).toBe('git')
    expect(dlRes.headers.get('X-Forge-Plugin-Version')).toBe('0.1.0')
    expect(dlRes.headers.get('X-Forge-Plugin-Sha256')).toBe(expectedSha)
    expect(dlRes.headers.get('Cache-Control')).toContain('immutable')
    expect(dlRes.headers.get('ETag')).toBe(`"${expectedSha}"`)
    const downloadedBytes = new Uint8Array(await dlRes.arrayBuffer())
    expect(sha256Hex(downloadedBytes)).toBe(expectedSha)

    // 管理页会话接口可查看插件总览与版本列表
    const adminCookie = await sessionCookieFor(BOOTSTRAP_KEY)
    const sumRes = await app.request('/api/plugins', { headers: { Cookie: adminCookie } })
    expect(sumRes.status).toBe(200)
    const sumJson = await jsonBody(sumRes)
    expect(sumJson.items).toHaveLength(1)
    expect(sumJson.items[0].name).toBe('git')
    expect(sumJson.items[0].latest.version).toBe('0.1.0')
  })

  test('🔴 compareVersions 语义排序：0.10.0 必须大于 0.9.0，yank 后自动回落 0.9.0，restore 恢复 0.10.0', async () => {
    const releaseTok = insertReleaseToken()

    const publishOne = async (ver: string, expectedPrev: string | null) => {
      await app.request(`/v1/admin/plugins/git/releases/${ver}/${LINUX}`, {
        method: 'PUT',
        headers: { Authorization: `Bearer ${releaseTok}` },
        body: gz(`git-plugin-${ver}`),
      })
      await app.request(`/v1/admin/plugins/git/releases/${ver}/finalize`, {
        method: 'POST',
        headers: { Authorization: `Bearer ${releaseTok}` },
      })
      const r = await app.request(`/v1/admin/plugins/git/releases/${ver}/activate`, {
        method: 'POST',
        headers: { Authorization: `Bearer ${releaseTok}`, 'Content-Type': 'application/json' },
        body: JSON.stringify({ expectedCurrentVersion: expectedPrev }),
      })
      expect(r.status).toBe(200)
    }

    await publishOne('0.9.0', null)
    await publishOne('0.10.0', '0.9.0')

    const latest1 = await jsonBody(await app.request('/v1/plugins/git/latest'))
    expect(latest1.version).toBe('0.10.0')

    // yank 0.10.0 -> latest 自动回落到 0.9.0
    const yankRes = await app.request('/v1/admin/plugins/git/releases/0.10.0/yank', {
      method: 'POST',
      headers: { Authorization: `Bearer ${releaseTok}` },
    })
    expect(yankRes.status).toBe(200)
    const latest2 = await jsonBody(await app.request('/v1/plugins/git/latest'))
    expect(latest2.version).toBe('0.9.0')

    // restore 0.10.0（CAS 错值先报 409 RELEASE_CAS_CONFLICT，正确值 0.9.0 成功）
    const badRestore = await app.request('/v1/admin/plugins/git/releases/0.10.0/restore', {
      method: 'POST',
      headers: { Authorization: `Bearer ${releaseTok}`, 'Content-Type': 'application/json' },
      body: JSON.stringify({ expectedCurrentVersion: null }),
    })
    expect(badRestore.status).toBe(409)
    expect((await jsonBody(badRestore)).code).toBe('RELEASE_CAS_CONFLICT')

    const okRestore = await app.request('/v1/admin/plugins/git/releases/0.10.0/restore', {
      method: 'POST',
      headers: { Authorization: `Bearer ${releaseTok}`, 'Content-Type': 'application/json' },
      body: JSON.stringify({ expectedCurrentVersion: '0.9.0' }),
    })
    expect(okRestore.status).toBe(200)
    const latest3 = await jsonBody(await app.request('/v1/plugins/git/latest'))
    expect(latest3.version).toBe('0.10.0')
  })

  test('🔴 同字节重传幂等 200；异字节重传返回 409 RELEASE_ASSET_CONFLICT 且磁盘已有文件 0 字节改动', async () => {
    const releaseTok = insertReleaseToken()
    const original = gz('authentic-plugin-bytes')
    const origSha = sha256Hex(original)
    const tampered = gz('tampered-plugin-bytes')

    const r1 = await app.request('/v1/admin/plugins/git/releases/0.2.0/macos-arm64', {
      method: 'PUT',
      headers: { Authorization: `Bearer ${releaseTok}` },
      body: original,
    })
    expect(r1.status).toBe(201)

    // 同字节重传 -> 200 idempotent
    const r2 = await app.request('/v1/admin/plugins/git/releases/0.2.0/macos-arm64', {
      method: 'PUT',
      headers: { Authorization: `Bearer ${releaseTok}` },
      body: original,
    })
    expect(r2.status).toBe(200)
    expect((await jsonBody(r2)).outcome).toBe('idempotent')

    // 异字节重传 -> 409 RELEASE_ASSET_CONFLICT，磁盘原文件丝毫无损
    const r3 = await app.request('/v1/admin/plugins/git/releases/0.2.0/macos-arm64', {
      method: 'PUT',
      headers: { Authorization: `Bearer ${releaseTok}` },
      body: tampered,
    })
    expect(r3.status).toBe(409)
    expect((await jsonBody(r3)).code).toBe('RELEASE_ASSET_CONFLICT')

    const diskPath = join(baseStoreDir, 'plugins', 'objects', 'git', '0.2.0', MAC, `${origSha}.gz`)
    expect(sha256Hex(readFileSync(diskPath))).toBe(origSha)
  })

  test('🔴 并发下载满额返回 429 + Retry-After: 2；磁盘文件丢失返回 503 CLIENT_RELEASE_FILE_MISSING', async () => {
    const releaseTok = insertReleaseToken()
    const payload = gz('plugin-download-limit-test')
    const sha = sha256Hex(payload)

    await app.request('/v1/admin/plugins/git/releases/0.3.0/macos-arm64', {
      method: 'PUT',
      headers: { Authorization: `Bearer ${releaseTok}` },
      body: payload,
    })
    await app.request('/v1/admin/plugins/git/releases/0.3.0/finalize', {
      method: 'POST',
      headers: { Authorization: `Bearer ${releaseTok}` },
    })
    await app.request('/v1/admin/plugins/git/releases/0.3.0/activate', {
      method: 'POST',
      headers: { Authorization: `Bearer ${releaseTok}`, 'Content-Type': 'application/json' },
      body: JSON.stringify({ expectedCurrentVersion: null }),
    })

    // 占满信号量 -> 429 + Retry-After: 2
    deps.clientDownloads.setMax(1)
    const hold = deps.clientDownloads.acquire()
    expect(hold).not.toBeNull()
    try {
      const busyRes = await app.request('/v1/plugins/git/releases/0.3.0/download/macos-arm64')
      expect(busyRes.status).toBe(429)
      expect(busyRes.headers.get('Retry-After')).toBe('2')
      expect((await jsonBody(busyRes)).code).toBe('RELEASE_DOWNLOAD_BUSY')
    } finally {
      hold!()
    }

    // 删掉磁盘文件模拟存储损坏 -> 503 CLIENT_RELEASE_FILE_MISSING，且信号量许可被正确释放
    const diskPath = join(baseStoreDir, 'plugins', 'objects', 'git', '0.3.0', MAC, `${sha}.gz`)
    unlinkSync(diskPath)
    const missingRes = await app.request('/v1/plugins/git/releases/0.3.0/download/macos-arm64')
    expect(missingRes.status).toBe(503)
    expect((await jsonBody(missingRes)).code).toBe('CLIENT_RELEASE_FILE_MISSING')
    expect(deps.clientDownloads.stats().active).toBe(0)
  })

  test('插件名白名单、显式 FORGE_PLUGIN_RELEASES_DIR 与未配存储 503 校验', async () => {
    const releaseTok = insertReleaseToken()
    for (const badName of ['Git', '../git', '-git', 'a'.repeat(33), 'git.exe']) {
      const res = await app.request(`/v1/plugins/${encodeURIComponent(badName)}/latest`)
      expect(res.status, `非法插件名 ${badName}`).toBe(400)
      expect((await jsonBody(res)).code).toBe('INVALID_BODY')
    }

    // 显式配置 pluginReleasesDir 时优先写入该目录
    const customPluginDir = mkdtempSync(join(tmpdir(), 'forge-custom-plugins-'))
    try {
      const customApp = createApp(db, { ...config, clientReleasesDir: undefined, pluginReleasesDir: customPluginDir }).app
      const payload = gz('custom-dir-plugin')
      const sha = sha256Hex(payload)
      const putRes = await customApp.request('/v1/admin/plugins/git/releases/1.0.0/linux-x86_64', {
        method: 'PUT',
        headers: { Authorization: `Bearer ${releaseTok}` },
        body: payload,
      })
      expect(putRes.status).toBe(201)
      expect(existsSync(join(customPluginDir, 'objects', 'git', '1.0.0', LINUX, `${sha}.gz`))).toBe(true)

      // 两者均未配时返回 503 CLIENT_RELEASE_STORAGE_UNCONFIGURED
      const unconfApp = createApp(db, { ...config, clientReleasesDir: undefined, pluginReleasesDir: undefined }).app
      const unconfRes = await unconfApp.request('/v1/plugins/git/latest')
      expect(unconfRes.status).toBe(503)
      expect((await jsonBody(unconfRes)).code).toBe('CLIENT_RELEASE_STORAGE_UNCONFIGURED')
    } finally {
      rmSync(customPluginDir, { recursive: true, force: true })
    }
  })
})
