// manager/src/routes/api-session.ts —— POST /api/session、DELETE /api/session
//
// 管理页登录（docs/manager/02-API设计.md 第三组）：贴一个 page token（tokens 表 kind=page、未吊销），
// 或者 bootstrap key，换一个签名 HttpOnly cookie（lib/session.ts）。project/runner/release token
// 不属于管理页登录凭据。
// `DELETE /api/session` 是"退出登录"（05 篇线框："点击弹出'退出登录'"）——文档没有单独给出
// 这个 endpoint 的形状，是个显而易见要补的小缺口（标准登出语义：清 cookie，不做别的），
// 不属于"设计有矛盾要先确认"的范畴，直接补。
//
// `GET /api/session`（whoami）同理是补的：cookie 是 HttpOnly，前端 JS 读不到里面的身份，
// 登录响应体的 `{kind,name,role}` 只在登录那一刻返回一次——SPA 刷新页面后要重新知道"我是谁"
// （05 篇线框："底部固定显示当前会话身份"、危险按钮要不要渲染都靠 role），但前端没有 token
// 可以再 POST 一次（httpOnly 本来就是为了让 JS 拿不到 token）。这条 endpoint 复用
// `sessionAuth` 中间件已经算好的身份，原样吐出来，不做任何写操作。

import { and, eq, inArray, isNull } from 'drizzle-orm'
import { zValidator } from '@hono/zod-validator'
import { deleteCookie, setCookie } from 'hono/cookie'
import { Hono } from 'hono'
import { createSession } from '../../schema/api.ts'
import { tokens } from '../db/schema.ts'
import type { AppDeps } from '../deps.ts'
import { ApiError, invalidBody } from '../lib/errors.ts'
import { createSessionCookieValue, SESSION_COOKIE_NAME } from '../lib/session.ts'
import { hashToken, safeEqual } from '../lib/token.ts'
import { touchTokenUsage } from '../middleware/auth.ts'
import { sessionAuth, type SessionVariables } from '../middleware/session-auth.ts'

export function apiSessionRoute(deps: AppDeps) {
  const { db, config } = deps
  const app = new Hono<{ Variables: SessionVariables }>()

  app.get('/', sessionAuth(db, config), (c) => {
    const { kind, name, role } = c.get('session')
    return c.json({ kind, name, role })
  })

  app.post('/', zValidator('json', createSession.req, invalidBody), (c) => {
    const { token } = c.req.valid('json')

    // bootstrap key 登录：见 lib/session.ts 文件头——没有背书 token，身份固定 admin/page。
    if (safeEqual(token, config.bootstrapKey)) {
      const cookie = createSessionCookieValue({ tokenId: null }, config.bootstrapKey)
      setCookie(c, SESSION_COOKIE_NAME, cookie, { httpOnly: true, sameSite: 'Lax', path: '/' })
      return c.json({ kind: 'page' as const, name: null, role: 'admin' as const })
    }

    const row = db
      .select()
      .from(tokens)
      .where(and(eq(tokens.hash, hashToken(token)), inArray(tokens.kind, ['page']), isNull(tokens.revokedAt)))
      .get()
    // 同一个 BAD_TOKEN，不区分"不存在"与"类型不对"——跟 routes/auth.ts 的 POST /v1/auth/verify
    // 同一条安全论证（该文件头部注释），这里是同一枚举空间的同一条码，不重复展开。
    if (!row) throw new ApiError('BAD_TOKEN', 'token 无效、已吊销，或不是 page 类型')

    let name: string | null = row.name

    touchTokenUsage(db, row.id, row.lastUsedAt)

    const cookie = createSessionCookieValue({ tokenId: row.id }, config.bootstrapKey)
    setCookie(c, SESSION_COOKIE_NAME, cookie, { httpOnly: true, sameSite: 'Lax', path: '/' })
    return c.json({ kind: row.kind as 'device' | 'page', name, role: row.role })
  })

  app.delete('/', (c) => {
    deleteCookie(c, SESSION_COOKIE_NAME, { path: '/' })
    return c.json({})
  })

  return app
}
