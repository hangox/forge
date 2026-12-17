// manager/src/lib/endpoint-proof.ts
//
// Endpoint 绑定签名的 Node 侧验签（13-01 §5.2）。与 Rust 侧
// `crates/forge-proto/src/capability.rs` 的 `endpoint_binding_message` 是同一套字节拼接的
// 两个语言实现——这里只验签，不签名（签名在 runner 侧，用它的 Iroh Endpoint key）。

import { createPublicKey, verify } from 'node:crypto'

// Ed25519 公钥的 SPKI DER 前缀（RFC 8410：32 字节 raw 公钥 + 前缀 = 完整 SPKI）。Node 的
// createPublicKey 需要 SPKI DER，而 Iroh EndpointId 只给 32 字节 raw hex，所以要补前缀。
const ED25519_SPKI_PREFIX = Buffer.from('302a300506032b6570032100', 'hex')

/** 把 64 位 hex 的 endpointId 转成 Node 可验签的 Ed25519 公钥（KeyObject）。 */
export function endpointPublicKey(endpointIdHex: string) {
  const raw = Buffer.from(endpointIdHex, 'hex')
  if (raw.length !== 32) throw new Error('endpoint id 长度错误')
  return createPublicKey({
    key: Buffer.concat([ED25519_SPKI_PREFIX, raw]),
    format: 'der',
    type: 'spki',
  })
}

/**
 * 验 endpoint 绑定签名。message 是字节串（`endpoint_binding_message` 构造的），signatureB64 是
 * 64 字节 Ed25519 签名的 base64url。签名长度不对直接 false，不抛异常。
 */
export function verifyEndpointProof(endpointId: string, message: Buffer, signatureB64: string): boolean {
  const signature = Buffer.from(signatureB64, 'base64url')
  if (signature.length !== 64) return false
  return verify(null, message, endpointPublicKey(endpointId), signature)
}

/** 构造 endpoint 绑定签名的输入字节串（与 Rust `endpoint_binding_message` 逐字节一致）。
 *  13-02 §4.2 的 `buildEndpointBindingMessage`——对象签名，调用方读起来更清晰。 */
export function buildEndpointBindingMessage(input: {
  entityKind: 'machine' | 'runner'
  entityId: string
  challengeId: string
  nonce: Buffer
}): Buffer {
  const { entityKind, entityId, challengeId, nonce } = input
  // 与 Rust 侧 `&[u8; 32]` 的编译期 32 字节保证对齐：nonce 固定 32 字节（13-01 §4.3）。
  if (nonce.length !== 32) throw new Error('nonce 必须为 32 字节')
  return Buffer.concat([
    Buffer.from('forge:endpoint-binding:v1\0', 'utf8'),
    Buffer.from(entityKind, 'utf8'),
    Buffer.from([0]),
    Buffer.from(entityId, 'utf8'),
    Buffer.from([0]),
    Buffer.from(challengeId, 'utf8'),
    Buffer.from([0]),
    nonce,
  ])
}
