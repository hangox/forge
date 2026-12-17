// manager/src/lib/__tests__/capability-signer.test.ts
//
// 跨语言签名测试（Rust 侧 `crates/forge-proto/src/capability.rs` 的 decode_capability）：
// 用 `fixtures/crypto/capability-token.json` 的固定测试密钥，验证 Node 签发的 token 与 fixture
// 一致（Rust 侧会用同一 fixture 验签），且改 payload / 改签名都会导致 token 变化。

import { readFileSync, writeFileSync, mkdtempSync, rmSync } from 'node:fs'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'
import { tmpdir } from 'node:os'
import { createPrivateKey, createPublicKey, generateKeyPairSync, verify } from 'node:crypto'
import { describe, expect, test } from 'vitest'
import { CapabilitySigner, signCapability, CAPABILITY_DOMAIN, CAPABILITY_PREFIX } from '../capability-signer.ts'
import type { Config } from '../config.ts'

const __dirname = dirname(fileURLToPath(import.meta.url))
const CRYPTO_DIR = join(__dirname, '..', '..', '..', '..', 'fixtures', 'crypto')

// Ed25519 私钥 PKCS#8 DER 前缀（RFC 8410）：32 字节 seed + 前缀 = PKCS#8。固定测试密钥专用。
const ED25519_PKCS8_PREFIX = Buffer.from('302e020100300506032b657004220420', 'hex')

function privateKeyFromSeed(seedHex: string) {
  const seed = Buffer.from(seedHex, 'hex')
  return createPrivateKey({
    key: Buffer.concat([ED25519_PKCS8_PREFIX, seed]),
    format: 'der',
    type: 'pkcs8',
  })
}

function loadCryptoFixture(name: string): any {
  return JSON.parse(readFileSync(join(CRYPTO_DIR, name), 'utf8'))
}

describe('capability token 跨语言签名（Node 签 → Rust 验）', () => {
  test('Node 用固定测试密钥重签 → 与 fixture token 逐字符一致', () => {
    const fixture = loadCryptoFixture('capability-token.json')
    const privateKey = privateKeyFromSeed(fixture.secretKeyHex)
    const token = signCapability(fixture.payload, privateKey)
    expect(token).toBe(fixture.token)
  })

  test('token 前缀与格式正确', () => {
    const fixture = loadCryptoFixture('capability-token.json')
    const privateKey = privateKeyFromSeed(fixture.secretKeyHex)
    const token = signCapability(fixture.payload, privateKey)
    const parts = token.split('.')
    expect(parts).toHaveLength(3)
    expect(parts[0]).toBe(CAPABILITY_PREFIX)
    // payload 段是 base64url，签名段是 64 字节 Ed25519 签名的 base64url（86 字符）。
    expect(Buffer.from(parts[2]!, 'base64url').length).toBe(64)
  })

  test('改 payload 任一字段 → token 变化（签名输入依赖 payload 字节）', () => {
    const fixture = loadCryptoFixture('capability-token.json')
    const privateKey = privateKeyFromSeed(fixture.secretKeyHex)
    const tampered = { ...fixture.payload, project: 'forge-tampered' }
    const token = signCapability(tampered, privateKey)
    expect(token).not.toBe(fixture.token)
  })

  test('payload 经 zod 规范化后 key 顺序固定（确定性签名）', () => {
    // 两次签名同一 payload 必须得到同一 token——证明 JSON.stringify 的 key 顺序是确定的
    // （zod parse 按 schema 固定顺序返回对象），不是依赖输入对象的插入序。
    const fixture = loadCryptoFixture('capability-token.json')
    const privateKey = privateKeyFromSeed(fixture.secretKeyHex)
    // 打乱输入对象的字段顺序再签，结果应与 fixture 一致（zod 规范化抹平插入序）。
    const shuffled = {
      expiresAt: fixture.payload.expiresAt,
      version: fixture.payload.version,
      scope: fixture.payload.scope,
      issuer: fixture.payload.issuer,
      audience: fixture.payload.audience,
      capabilityId: fixture.payload.capabilityId,
      kid: fixture.payload.kid,
      projectId: fixture.payload.projectId,
      project: fixture.payload.project,
      workspaceTag: fixture.payload.workspaceTag,
      clientEndpointId: fixture.payload.clientEndpointId,
      runnerId: fixture.payload.runnerId,
      runnerEndpointId: fixture.payload.runnerEndpointId,
      jobId: fixture.payload.jobId,
      operations: fixture.payload.operations,
      limits: fixture.payload.limits,
      notBefore: fixture.payload.notBefore,
    }
    expect(signCapability(shuffled, privateKey)).toBe(fixture.token)
  })
})

// ─── D 档 T08：CapabilitySigner 类（load / issue / activePublicKey / key rotation）───

function newEd25519PemKey() {
  const { privateKey, publicKey } = generateKeyPairSync('ed25519')
  const pem = privateKey.export({ format: 'pem', type: 'pkcs8' }) as string
  const publicKeyHex = (publicKey.export({ format: 'der', type: 'spki' }) as Buffer).subarray(12).toString('hex')
  return { pem, publicKeyHex }
}

function writeTempFile(name: string, content: string): string {
  const dir = mkdtempSync(join(tmpdir(), 'cap-signer-'))
  const path = join(dir, name)
  writeFileSync(path, content)
  return path
}

function baseConfig(overrides: Partial<Config> = {}): Config {
  return {
    port: 0,
    dbPath: ':memory:',
    bootstrapKey: 'test',
    protocolCompatibility: 'observe',
    ...overrides,
  }
}

describe('CapabilitySigner.load：key 文件与 rotation', () => {
  test('key 文件缺失 → 抛错（启动失败）', () => {
    const config = baseConfig({
      capabilityPrivateKeyPath: '/nonexistent/key.pem',
      capabilityActiveKid: 'cap-key-0000000000000001',
    })
    expect(() => CapabilitySigner.load(config)).toThrow(/capability 私钥加载失败/)
  })

  test('FORGE_CAPABILITY_PRIVATE_KEY_PATH / ACTIVE_KID 未设置 → 抛错', () => {
    expect(() => CapabilitySigner.load(baseConfig())).toThrow(/FORGE_CAPABILITY_PRIVATE_KEY_PATH 未设置/)
    expect(() =>
      CapabilitySigner.load(baseConfig({ capabilityPrivateKeyPath: '/x.pem' })),
    ).toThrow(/FORGE_CAPABILITY_ACTIVE_KID 未设置/)
  })

  test('非 Ed25519 私钥 → 抛错', () => {
    // 一个 EC P-256 私钥（合法 PEM、createPrivateKey 能解析，但 asymmetricKeyType != ed25519）。
    const ecPem = `-----BEGIN PRIVATE KEY-----
MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgX+75Pk7H/3k/lvnj
v1JHhGz6bz7UL/2TSoyYDxepHwShRANCAAQ4ec78VJHqoWdAbIMeWlWPuCJEMvzm
aSrUhCCEIe3kzVjB9VBGnpI6YmXNDhhzT2/fOnVGncpURRVVTtZNvz61
-----END PRIVATE KEY-----
`
    const path = writeTempFile('ec.pem', ecPem)
    const config = baseConfig({ capabilityPrivateKeyPath: path, capabilityActiveKid: 'cap-key-0000000000000001' })
    expect(() => CapabilitySigner.load(config)).toThrow(/必须是 Ed25519/)
  })

  test('key 内容不出日志（加载失败的错误信息不含 PEM / 公钥）', () => {
    const { pem } = newEd25519PemKey()
    // 写一个「路径存在但内容不是合法 PEM」的文件，触发 createPrivateKey 抛错。
    const path = writeTempFile('bad.pem', `NOT-A-PEM-${pem}`)
    const config = baseConfig({ capabilityPrivateKeyPath: path, capabilityActiveKid: 'cap-key-0000000000000001' })
    let message = ''
    try {
      CapabilitySigner.load(config)
    } catch (e) {
      message = (e as Error).message
    }
    expect(message).toContain('capability 私钥加载失败')
    expect(message).not.toContain(pem) // PEM 内容不能出现在日志
  })

  test('active + previous keys 一起发布，active 排第一位', () => {
    const { pem, publicKeyHex } = newEd25519PemKey()
    const keyPath = writeTempFile('key.pem', pem)
    const prevPath = writeTempFile(
      'prev.json',
      JSON.stringify([
        { kid: 'cap-key-0000000000000002', publicKey: 'f'.repeat(64), notBefore: 1000, notAfter: 2000 },
      ]),
    )
    const config = baseConfig({
      capabilityPrivateKeyPath: keyPath,
      capabilityActiveKid: 'cap-key-0000000000000001',
      capabilityPreviousPublicKeysPath: prevPath,
    })
    const signer = CapabilitySigner.load(config)
    expect(signer.verificationKeys).toHaveLength(2)
    expect(signer.verificationKeys[0]).toEqual({
      kid: 'cap-key-0000000000000001',
      publicKey: publicKeyHex,
      notBefore: 0,
      notAfter: null,
    })
    expect(signer.verificationKeys[1]).toEqual({
      kid: 'cap-key-0000000000000002',
      publicKey: 'f'.repeat(64),
      notBefore: 1000,
      notAfter: 2000,
    })
    // activePublicKey 返回 active key。
    expect(signer.activePublicKey()).toEqual(signer.verificationKeys[0])
  })
})

describe('CapabilitySigner.issue：token 格式与字段', () => {
  test('issue 签出 fgc1.payload.sig，payload 是完整 DataCapabilityPayload', () => {
    const { pem } = newEd25519PemKey()
    const keyPath = writeTempFile('key.pem', pem)
    const signer = CapabilitySigner.load(
      baseConfig({ capabilityPrivateKeyPath: keyPath, capabilityActiveKid: 'cap-key-0000000000000001' }),
    )

    const issued = signer.issue(
      {
        scope: 'job',
        workspaceTag: null,
        projectId: 'prj_abc123xyz',
        clientEndpointId: '0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef',
        runnerId: 'run_xyz789abc',
        runnerEndpointId: 'fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210',
        project: 'forge-e2e',
        jobId: 'job_qwe456rty',
        operations: ['job.logs'],
        limits: { maxConcurrentStreams: 64, maxBulkStreams: 8, maxRequestBytes: 1048576 },
      },
      600,
      1785500000000,
    )

    const parts = issued.token.split('.')
    expect(parts).toHaveLength(3)
    expect(parts[0]).toBe(CAPABILITY_PREFIX)
    // payload 解出来是完整 DataCapabilityPayload，派生字段都被补上。
    const payload = issued.payload
    expect(payload.capabilityId).toMatch(/^cap_[A-Za-z0-9_-]{12}$/)
    expect(payload.kid).toBe('cap-key-0000000000000001')
    expect(payload.issuer).toBe('forge-manager')
    expect(payload.audience).toBe('forge-data')
    expect(payload.version).toBe(1)
    // notBefore 回拨 clockSkew（默认 30s），expiresAt = t + ttl。
    expect(payload.notBefore).toBe(1785500000000 - 30000)
    expect(payload.expiresAt).toBe(1785500000000 + 600000)
  })

  test('issue 出的 token 能被 active 公钥验签', () => {
    const { pem, publicKeyHex } = newEd25519PemKey()
    const keyPath = writeTempFile('key.pem', pem)
    const signer = CapabilitySigner.load(
      baseConfig({ capabilityPrivateKeyPath: keyPath, capabilityActiveKid: 'cap-key-0000000000000001' }),
    )
    const issued = signer.issue(
      {
        scope: 'workspace',
        workspaceTag: null,
        projectId: 'prj_abc123xyz',
        clientEndpointId: '0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef',
        runnerId: 'run_xyz789abc',
        runnerEndpointId: 'fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210',
        project: 'forge-e2e',
        jobId: null,
        operations: ['sync.manifest'],
        limits: { maxConcurrentStreams: 64, maxBulkStreams: 8, maxRequestBytes: 1048576 },
      },
      300,
      1785500000000,
    )
    // 用 active 公钥验签（复用 T04 的 signCapability 逻辑，这里解 token 再验）。
    const [_, payloadSeg, sigSeg] = issued.token.split('.')!
    const signingInput = Buffer.from(`${CAPABILITY_DOMAIN}${payloadSeg}`, 'utf8')
    const pub = createPublicKey({
      key: Buffer.concat([Buffer.from('302a300506032b6570032100', 'hex'), Buffer.from(publicKeyHex, 'hex')]),
      format: 'der',
      type: 'spki',
    })
    expect(verify(null, signingInput, pub, Buffer.from(sigSeg!, 'base64url'))).toBe(true)
  })
})
