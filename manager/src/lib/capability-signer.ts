// manager/src/lib/capability-signer.ts
//
// D 档 T08：Manager 签发短期 capability 的 Ed25519 签名器（13-02 §4.1）。
// - 私钥是 PKCS#8 PEM Ed25519（13-02 §3.2），active kid 是当前签发用的 key id；
// - `verificationKeys` 是「active + previous」的公钥集合，供 parameters 发布给 runner
//   （key rotation 的时间窗：旧 key 在 notAfter 前仍要能被验证，13-02 §九）。
// - capability **不落库**（短期、离线验证），审计靠结构化日志，token 就是真相源。
//
// 签名输入不是解码后的 JSON，而是 `forge:capability:v1\0` + payload 的 base64url 段（13-01 §6.1）：
// 接收方不用重新序列化 JSON，也不存在 TS/Rust key 排序不一致。

import { createPrivateKey, createPublicKey, sign, type KeyObject } from 'node:crypto'
import { readFileSync } from 'node:fs'
import {
  capabilityVerificationKey,
  dataCapabilityPayload,
  type CapabilityVerificationKey,
  type DataCapabilityPayload,
} from '../../schema/network.ts'
import type { Config } from './config.ts'
import { newCapabilityId } from './id.ts'
import { now } from './time.ts'

export const CAPABILITY_PREFIX = 'fgc1'
export const CAPABILITY_DOMAIN = 'forge:capability:v1\0'

/** 用 Ed25519 私钥签一个 capability payload（T04 的跨语言签名核心，issue 内部复用）。 */
export function signCapability(payload: unknown, privateKey: KeyObject): string {
  const parsed = dataCapabilityPayload.parse(payload)
  const payloadBytes = Buffer.from(JSON.stringify(parsed), 'utf8')
  const payloadB64 = payloadBytes.toString('base64url')
  const signingInput = Buffer.from(`${CAPABILITY_DOMAIN}${payloadB64}`, 'utf8')
  const signature = sign(null, signingInput, privateKey).toString('base64url')
  return `${CAPABILITY_PREFIX}.${payloadB64}.${signature}`
}

export interface IssuedCapability {
  token: string
  payload: DataCapabilityPayload
}

export class CapabilitySigner {
  private constructor(
    private readonly kid: string,
    private readonly privateKey: KeyObject,
    readonly verificationKeys: CapabilityVerificationKey[],
    private readonly clockSkewMs: number,
  ) {}

  /**
   * 从 config 加载签名器。key 文件缺失 / 不是 Ed25519 / 私钥和 activeKid 对不上 → 抛错
   * （13-02 §3.1「active key 文件不存在/不是 Ed25519 ⇒ Manager 启动失败」）。key 内容不进
   * 日志——错误信息只带路径和异常类型，不打印 PEM / 公钥 hex。
   */
  static load(config: Config): CapabilitySigner {
    if (!config.capabilityPrivateKeyPath) {
      throw new Error('FORGE_CAPABILITY_PRIVATE_KEY_PATH 未设置——capability 签发需要 Ed25519 私钥')
    }
    if (!config.capabilityActiveKid) {
      throw new Error('FORGE_CAPABILITY_ACTIVE_KID 未设置——capability 签发需要 active key id')
    }

    let privateKey: KeyObject
    try {
      const pem = readFileSync(config.capabilityPrivateKeyPath, 'utf8')
      privateKey = createPrivateKey(pem)
    } catch (e) {
      // 只带路径，不带文件内容，满足「key 不出日志」。
      throw new Error(`capability 私钥加载失败（${config.capabilityPrivateKeyPath}）: ${(e as Error).message}`)
    }
    if (privateKey.asymmetricKeyType !== 'ed25519') {
      throw new Error('capability 私钥必须是 Ed25519（PKCS#8 PEM）')
    }

    const activePublicKeyHex = publicKeyHex(privateKey)

    // previous keys：可空（首个 key 没有历史）。非法 JSON 或字段缺 → 抛错（配置错误要 fail-fast）。
    const previousKeys: CapabilityVerificationKey[] = config.capabilityPreviousPublicKeysPath
      ? parsePreviousKeys(config.capabilityPreviousPublicKeysPath)
      : []

    const activeKey: CapabilityVerificationKey = {
      kid: config.capabilityActiveKid,
      publicKey: activePublicKeyHex,
      notBefore: 0,
      notAfter: null,
    }
    const verificationKeys = [activeKey, ...previousKeys]

    const clockSkewMs = (config.capabilityClockSkewSeconds ?? 30) * 1000

    return new CapabilitySigner(config.capabilityActiveKid, privateKey, verificationKeys, clockSkewMs)
  }

  /**
   * 签发一个 capability（13-02 §4.1）。`input` 是不含派生字段的 payload 主体，这里补
   * version/capabilityId/kid/issuer/audience/notBefore/expiresAt 后 zod parse + 签名。
   * notBefore 回拨 clockSkew，避免刚签发就因两端时钟小偏差被判失效。
   */
  issue(
    input: Omit<
      DataCapabilityPayload,
      'version' | 'capabilityId' | 'kid' | 'issuer' | 'audience' | 'notBefore' | 'expiresAt'
    >,
    ttlSeconds: number,
    t: number = now(),
  ): IssuedCapability {
    const payload = dataCapabilityPayload.parse({
      ...input,
      version: 1,
      capabilityId: newCapabilityId(),
      kid: this.kid,
      issuer: 'forge-manager',
      audience: 'forge-data',
      notBefore: t - this.clockSkewMs,
      expiresAt: t + ttlSeconds * 1000,
    })
    const token = signCapability(payload, this.privateKey)
    return { token, payload }
  }

  /** 当前 active key 的 verificationKey（parameters 发布时排第一位）。 */
  activePublicKey(): CapabilityVerificationKey {
    return this.verificationKeys[0]!
  }
}

/** 从 Ed25519 私钥推导 32-byte 公钥 hex（去掉 SPKI 前缀 12 字节）。 */
function publicKeyHex(privateKey: KeyObject): string {
  const spki = createPublicKey(privateKey).export({ format: 'der', type: 'spki' }) as Buffer
  return spki.subarray(12).toString('hex')
}

/** 解析 previous-public-keys.json（13-02 §3.2：`[{kid, publicKey, notBefore, notAfter}]`）。 */
function parsePreviousKeys(path: string): CapabilityVerificationKey[] {
  const raw = readFileSync(path, 'utf8')
  let parsed: unknown
  try {
    parsed = JSON.parse(raw)
  } catch (e) {
    throw new Error(`previous public keys 不是合法 JSON（${path}）: ${(e as Error).message}`)
  }
  if (!Array.isArray(parsed)) {
    throw new Error(`previous public keys 必须是数组（${path}）`)
  }
  return parsed.map((entry) => capabilityVerificationKey.parse(entry))
}
