// manager/src/lib/session.ts
//
// /api/* 的会话 cookie：签名、不落库（docs/manager/01-数据模型.md 只定了五张表，没有
// sessions 表——这批实现不新开一张表存会话）。
//
// cookie 只携带一个"引用"——`{ tokenId, exp }`（bootstrap key 登录时 tokenId 为 null，
// 见下方 `SessionPayload` 注释）——不携带 role/name 等展示字段。这些字段每次请求
// 都从 `tokens` 表现查现拼，不信 cookie 里的旧值：
//   1. **吊销立即生效**：page token 被撤销后，即使旧 cookie 签名仍然有效，middleware 也会在
//      tokens 表里查不到未吊销的这一行，当场 401——如果 role/name 之类字段直接从 cookie 读，
//      吊销后这些"僵尸会话"还能继续访问到吊销前的身份信息。
//   2. 单一事实来源：跟 projectAuth/runnerAuth（middleware/auth.ts）同一个原则——鉴权信息只有
//      一处真相（DB），cookie 只是"我是谁"的指针，不是"我是谁"本身。
//
// 签名密钥复用 `config.bootstrapKey`：manager 目前没有专门的"会话签名密钥"这个配置项，
// bootstrapKey 是唯一一个只有服务端知道、注册时才会比对的秘密，拿它做 HMAC key 有一个额外
// 好处——运维想让所有已签发的管理页会话集体失效时，只需要轮换 FORGE_BOOTSTRAP_KEY（本来就是
// 一个受控操作），不需要为"踢掉所有会话"专门做一个新接口。

import { createHmac, timingSafeEqual } from 'node:crypto'
import { SESSION_TTL_MS } from './constants.ts'
import { now } from './time.ts'

export const SESSION_COOKIE_NAME = 'forge_session'

/**
 * `tokenId: null` 表示这个会话不对应 tokens 表里的任何一行——来自 bootstrap key 直接登录
 * （bootstrap key 本身"比对后即用即弃，不落库"，见 db/schema.ts 的 token 注释同一原则）。
 * 这种会话的身份固定为 `{ kind: 'page', role: 'admin', name: null }`——
 * 详见 middleware/session-auth.ts 对这个字段的解释。
 */
export interface SessionPayload {
  tokenId: string | null
  exp: number
}

function sign(payloadB64: string, secret: string): string {
  return createHmac('sha256', secret).update(payloadB64).digest('base64url')
}

export function createSessionCookieValue(payload: Omit<SessionPayload, 'exp'>, secret: string): string {
  const full: SessionPayload = { ...payload, exp: now() + SESSION_TTL_MS }
  const payloadB64 = Buffer.from(JSON.stringify(full), 'utf8').toString('base64url')
  const sig = sign(payloadB64, secret)
  return `${payloadB64}.${sig}`
}

/** 校验签名 + 有效期，两者任一失败返回 null（调用方一律按"未登录"处理，不区分具体原因）。 */
export function verifySessionCookieValue(value: string, secret: string): SessionPayload | null {
  const dot = value.lastIndexOf('.')
  if (dot < 0) return null
  const payloadB64 = value.slice(0, dot)
  const sig = value.slice(dot + 1)

  const expected = sign(payloadB64, secret)
  const sigBuf = Buffer.from(sig, 'utf8')
  const expectedBuf = Buffer.from(expected, 'utf8')
  if (sigBuf.length !== expectedBuf.length || !timingSafeEqual(sigBuf, expectedBuf)) return null

  let parsed: unknown
  try {
    parsed = JSON.parse(Buffer.from(payloadB64, 'base64url').toString('utf8'))
  } catch {
    return null
  }
  if (
    typeof parsed !== 'object' ||
    parsed === null ||
    !('exp' in parsed) ||
    typeof (parsed as { exp: unknown }).exp !== 'number' ||
    !('tokenId' in parsed) ||
    !(typeof (parsed as { tokenId: unknown }).tokenId === 'string' || (parsed as { tokenId: unknown }).tokenId === null)
  ) {
    return null
  }
  const payload = parsed as SessionPayload
  if (payload.exp < now()) return null
  return payload
}
