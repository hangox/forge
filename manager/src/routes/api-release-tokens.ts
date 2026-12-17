// manager/src/routes/api-release-tokens.ts
//
// CLI 发布凭据的管理页入口（docs/design/24 §6.5 改稿）。三条路由逐条照抄既有先例：
//   POST /api/release-tokens            ← api-tokens.ts 的 page token 写法（明文只在这一次返回）
//   GET  /api/release-tokens            ← api-projects.ts 的项目 token 列表形状（不含明文/hash）
//   POST /api/release-tokens/:id/revoke ← api-projects.ts:172 的 revoke（含"重复撤销返回原
//                                         revokedAt"这条幂等语义与审计日志）
//
// 【先讲意图】这次改稿把发布凭据从环境变量搬进 tokens 表，为的是拿到 env 给不了的三件事：
// **轮换、撤销、看到最后一次使用时间**。所以这个文件里的每一条都是为了那三件事服务：
// 撤销必须是幂等的（管理页双击/重放是常态，报 409 只会让人以为没撤销成功而再点一次）；
// 列表必须给 lastUsedAt（否则"这个旧凭据还在不在被用"没人答得出，也就不敢撤）；
// 明文必须只在创建那一次返回（否则列表页就成了凭据仓库）。
//
// ⚠️ 与 `/v1/admin/client-releases/*` 那组的关系是**发行 vs 使用**：这个文件用登录会话
// 创建/撤销凭据，那条路径拿这些凭据推包。两条都不认对方的凭据，形状对齐
// `routes/api-client-releases.ts`（那里也写了为什么两组入口必须分开）。

import { eq } from 'drizzle-orm'
import { Hono } from 'hono'
import { zValidator } from '@hono/zod-validator'
import { createReleaseToken, listReleaseTokens } from '../../schema/api.ts'
import type { z } from 'zod'

/** 用 satisfies 而非 as：字段名写错时 as 会静默放行，而这条响应正是管理页渲染的依据。 */
type ListReleaseTokensResponse = z.infer<typeof listReleaseTokens.res>
import { tokens as tokensTable } from '../db/schema.ts'
import type { AppDeps } from '../deps.ts'
import { ApiError, invalidBody } from '../lib/errors.ts'
import { newReleaseToken, newTokenId } from '../lib/id.ts'
import { requireAdmin, sessionAuth, type SessionVariables } from '../middleware/session-auth.ts'
import { now } from '../lib/time.ts'
import { hashToken } from '../lib/token.ts'

export function apiReleaseTokensRoute(deps: AppDeps) {
  const { db, config } = deps
  const app = new Hono<{ Variables: SessionVariables }>()

  app.post('/', sessionAuth(db, config), requireAdmin(), zValidator('json', createReleaseToken.req, invalidBody), (c) => {
    const { name } = c.req.valid('json')
    const tokenId = newTokenId()
    const token = newReleaseToken()
    const t = now()
    db.insert(tokensTable)
      .values({
        id: tokenId,
        kind: 'release',
        // role 这一列 NOT NULL 且有默认值 'admin'，但**它对 release token 无意义**：
        // 鉴权走 middleware/auth.ts 的 releaseAuth（只按 kind + hash + 未撤销判），
        // 不看 role。显式写 'admin' 而不是留空，是为了不让"这个字段的值有什么含义"成为
        // 下一个人要猜的问题——它没有含义，但必须非空。
        role: 'admin',
        hash: hashToken(token),
        // projectId / runnerId 留 NULL，与 kind='page' 的既有形态一致（它不绑项目也不绑机器）。
        name,
        createdAt: t,
      })
      .run()
    const operator = c.get('session').name ?? c.get('session').kind
    // 审计日志里**没有明文、也没有 hash**（§6.5：不记录凭据本身）。
    console.log(JSON.stringify({ event: 'release_token_created', tokenId, name, operator, createdAt: t }))
    // 🔴 明文 token 只在这里出现这一次。之后库里只有 sha256，管理页再也拿不回来——
    // 这不是疏忽而是设计：拿不回来才意味着"泄漏了可以精确撤销这一个"。
    return c.json({ tokenId, token }, 201)
  })

  app.get('/', sessionAuth(db, config), requireAdmin(), (c) => {
    const items = db
      .select({
        id: tokensTable.id,
        name: tokensTable.name,
        createdAt: tokensTable.createdAt,
        lastUsedAt: tokensTable.lastUsedAt,
        revokedAt: tokensTable.revokedAt,
      })
      .from(tokensTable)
      .where(eq(tokensTable.kind, 'release'))
      .all()
    // 按创建时间倒序：最新创建的那条最可能是"刚配进 CI 的当前凭据"。
    items.sort((a, b) => b.createdAt - a.createdAt)
    return c.json({ items } satisfies ListReleaseTokensResponse)
  })

  app.post('/:id/revoke', sessionAuth(db, config), requireAdmin(), (c) => {
    const tokenId = c.req.param('id')
    const row = db.select().from(tokensTable).where(eq(tokensTable.id, tokenId)).get()
    // 不存在、或**存在但不是 release kind**，给同一个 NOT_FOUND：不通过响应差异泄露
    // "这个 id 是别种凭据"这种信息（管理页只该管自己这一族）。
    if (!row || row.kind !== 'release') throw new ApiError('NOT_FOUND', `release token 不存在: ${tokenId}`)
    if (row.revokedAt !== null) {
      // 幂等：已经撤销过的再撤销不是错误（重放/双击的常见形态），返回原 revokedAt。
      return c.json({ revokedAt: row.revokedAt })
    }
    const revokedAt = now()
    db.update(tokensTable).set({ revokedAt }).where(eq(tokensTable.id, tokenId)).run()
    const operator = c.get('session').name ?? c.get('session').kind
    console.log(JSON.stringify({ event: 'release_token_revoked', tokenId, name: row.name ?? null, revokedAt, operator }))
    return c.json({ revokedAt })
  })

  return app
}
