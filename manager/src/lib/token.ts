// manager/src/lib/token.ts
//
// token 只存 hash（manager/01「为什么 job_secret 存明文而 token 存 hash」）：
// sha256(明文)，鉴权就是等值查 tokens_hash_uq 索引。job_secret 是唯一的例外——它必须能被
// 取回下发，见 id.ts 的 newJobSecret，本文件不涉及它的存储形态（明文列，schema.ts 已定）。

import { createHash, timingSafeEqual } from 'node:crypto'

export function hashToken(token: string): string {
  return createHash('sha256').update(token, 'utf8').digest('hex')
}

/** 防时序攻击的等值比较，专供 bootstrap key 用（它不落库、没有索引可以代劳等值查询）。 */
export function safeEqual(a: string, b: string): boolean {
  const bufA = Buffer.from(a, 'utf8')
  const bufB = Buffer.from(b, 'utf8')
  if (bufA.length !== bufB.length) return false
  return timingSafeEqual(bufA, bufB)
}
