// manager/src/middleware/relay-auth.ts
//
// D 档 T09：Relay callout 的 M2M 鉴权（13-02 §6.5）。Relay 每收到一条 client 连接都向
// Manager 的 /internal/iroh-relay/access 发起 callout，用共享 bearer token 鉴权。不复用
// 会抛 BAD_TOKEN 的私有 extractBearer（那是给 project/runner token 的），这里单独提。

import { timingSafeEqual } from 'node:crypto'
import { createMiddleware } from 'hono/factory'
import type { Config } from '../lib/config.ts'

export function relayMachineAuth(config: Config) {
  return createMiddleware(async (c, next) => {
    const auth = c.req.header('authorization') ?? ''
    const token = auth.startsWith('Bearer ') ? auth.slice('Bearer '.length).trim() : ''
    const expected = config.relayAccessBearerToken
    // fail-closed：未配置 M2M token 时一律 401，绝不能让「expected 为空串 + 空 token」恰好
    // 长度相等而放行（reviewer 抓到的 fail-open）。配置错误时宁可让合法 Relay 的 callout
    // 也被拒，也不能空 token 通过。
    if (!expected || expected.length === 0) return c.text('false', 401)
    // 常量时间比较，避免时序侧信道泄露 token 长度/内容。
    const a = Buffer.from(token, 'utf8')
    const b = Buffer.from(expected, 'utf8')
    const ok = a.length === b.length && timingSafeEqual(a, b)
    if (!ok) {
      // 401 而非 200+false：Relay 两者都会 deny，401 便于日志区分「M2M token 错」和「Endpoint 拒」。
      return c.text('false', 401)
    }
    await next()
  })
}
