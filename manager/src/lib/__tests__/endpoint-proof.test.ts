// manager/src/lib/__tests__/endpoint-proof.test.ts
//
// 跨语言签名测试（Rust 侧 `crates/forge-proto/src/capability.rs` 的 endpoint_binding_message）：
// 用 `fixtures/crypto/endpoint-proof.json` 的固定测试密钥，验证 Rust 侧的签名产物能被 Node 验签
// 通过，且改 signature / 改消息任一字节都会失败。

import { readFileSync } from 'node:fs'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'
import { describe, expect, test } from 'vitest'
import { buildEndpointBindingMessage, verifyEndpointProof } from '../endpoint-proof.ts'

const __dirname = dirname(fileURLToPath(import.meta.url))
// manager/src/lib/__tests__ → 仓库根 fixtures/crypto
const CRYPTO_DIR = join(__dirname, '..', '..', '..', '..', 'fixtures', 'crypto')

function loadCryptoFixture(name: string): any {
  return JSON.parse(readFileSync(join(CRYPTO_DIR, name), 'utf8'))
}

describe('endpoint proof 跨语言验签（Rust 签 → Node 验）', () => {
  test('Rust 签的 endpoint proof 由 Node verify 通过', () => {
    const fixture = loadCryptoFixture('endpoint-proof.json')
    const message = buildEndpointBindingMessage({
      entityKind: fixture.entityKind,
      entityId: fixture.entityId,
      challengeId: fixture.challengeId,
      nonce: Buffer.from(fixture.nonceHex, 'hex'),
    })
    // 确认 message 与 fixture 的 messageHex 一致（字节拼接跨语言一致）。
    expect(message.toString('hex')).toBe(fixture.messageHex)
    // Node 验签通过。
    expect(verifyEndpointProof(fixture.endpointId, message, fixture.signatureB64)).toBe(true)
  })

  test('改 signature 任一字节 → 验签失败', () => {
    const fixture = loadCryptoFixture('endpoint-proof.json')
    const message = buildEndpointBindingMessage({
      entityKind: fixture.entityKind,
      entityId: fixture.entityId,
      challengeId: fixture.challengeId,
      nonce: Buffer.from(fixture.nonceHex, 'hex'),
    })
    const sig = Buffer.from(fixture.signatureB64, 'base64url')
    sig[0] = (sig[0] ?? 0) ^ 0x01 // 翻第一个字节
    expect(verifyEndpointProof(fixture.endpointId, message, sig.toString('base64url'))).toBe(false)
  })

  test('改消息（错误 entityId）→ 验签失败', () => {
    const fixture = loadCryptoFixture('endpoint-proof.json')
    const tampered = buildEndpointBindingMessage({
      entityKind: fixture.entityKind,
      entityId: 'run_wrong0001', // 与 fixture 的 run_test0001 不同
      challengeId: fixture.challengeId,
      nonce: Buffer.from(fixture.nonceHex, 'hex'),
    })
    expect(verifyEndpointProof(fixture.endpointId, tampered, fixture.signatureB64)).toBe(false)
  })

  test('签名长度不是 64 字节 → 直接 false，不抛异常', () => {
    const fixture = loadCryptoFixture('endpoint-proof.json')
    const message = Buffer.from(fixture.messageHex, 'hex')
    expect(verifyEndpointProof(fixture.endpointId, message, 'AA')).toBe(false)
  })
})
