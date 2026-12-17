// manager/src/middleware/session-auth.ts
//
// /api/* 管理页专用的鉴权中间件——跟 middleware/auth.ts 的 projectAuth/runnerAuth（project
// token / runner token，走 `Authorization: Bearer`）是两套完全独立的机制，唯一的公共部分是
// touchTokenUsage()（节流写 lastUsedAt）。这条边界是文档明确要求的："页面永远不直接调 /v1/*，
// 两套鉴权不混用"（docs/manager/02-API设计.md 第三组开头）。
//
// 会话身份的"kind"决定了它背后有没有一个真实的 tokens 表行（详见 lib/session.ts 顶部注释）：
//   - bootstrap key 登录：无背书 token，身份写死 `{ kind:'page', role:'admin', name:null }`——
//     它不代表任何具体 project 或 runner，是管理员直登；`createSession.res` 的 kind 只有 `page`。
//   - page token 登录：每次请求都回查 tokens 表，吊销立即生效（lib/session.ts 顶部注释已经讲过
//     为什么不能信 cookie 里的旧值）。

import { and, eq, inArray, isNull } from 'drizzle-orm'
import { createMiddleware } from 'hono/factory'
import { getCookie } from 'hono/cookie'
import type { Config } from '../lib/config.ts'
import type { Db } from '../db/client.ts'
import { tokens } from '../db/schema.ts'
import { ApiError } from '../lib/errors.ts'
import { SESSION_COOKIE_NAME, verifySessionCookieValue } from '../lib/session.ts'
import { touchTokenUsage } from './auth.ts'

export interface SessionIdentity {
  kind: 'page'
  role: 'admin' | 'readonly'
  name: string | null
}

export type SessionVariables = { session: SessionIdentity }

export function sessionAuth(db: Db, config: Config) {
  return createMiddleware<{ Variables: SessionVariables }>(async (c, next) => {
    const raw = getCookie(c, SESSION_COOKIE_NAME)
    if (!raw) throw new ApiError('BAD_TOKEN', '未登录（缺少会话 cookie）')

    const payload = verifySessionCookieValue(raw, config.bootstrapKey)
    if (!payload) throw new ApiError('BAD_TOKEN', '会话无效或已过期，请重新登录')

    if (payload.tokenId === null) {
      // bootstrap key 登录：见文件头注释，身份固定，没有 tokens 行可回查/可吊销。
      c.set('session', { kind: 'page', role: 'admin', name: null })
      await next()
      return
    }

    const row = db
      .select()
      .from(tokens)
      .where(and(eq(tokens.id, payload.tokenId), inArray(tokens.kind, ['page']), isNull(tokens.revokedAt)))
      .get()
    // 找不到这一行的两种情况——token 被吊销、或者（理论上不会发生但不假设）id 被删——
    // 对外表现完全一致：会话失效，要求重新登录。跟 projectAuth/runnerAuth 的 BAD_TOKEN 同一个码，
    // 不单开更精确的错误信息（同样的"不泄露区分信号"考量，见 routes/auth.ts 头部注释）。
    if (!row) throw new ApiError('BAD_TOKEN', '会话对应的凭据已吊销或不存在，请重新登录')

    // kind=page 时展示名是创建 token 时给的 name（比如"分享给同事"）。
    const name: string | null = row.name

    touchTokenUsage(db, row.id, row.lastUsedAt)
    c.set('session', { kind: 'page', role: row.role, name })
    await next()
  })
}

/**
 * 危险操作的角色门槛（docs/manager/02:473）：readonly 会话调用一律 403 ROLE_FORBIDDEN。
 * 必须挂在 sessionAuth 之后——依赖 `c.get('session')`。
 */
export function requireAdmin() {
  return createMiddleware<{ Variables: SessionVariables }>(async (c, next) => {
    const { role } = c.get('session')
    if (role !== 'admin') throw new ApiError('ROLE_FORBIDDEN', 'readonly 会话不能执行这个操作')
    await next()
  })
}
