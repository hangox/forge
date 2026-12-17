// manager/src/routes/api-tokens.ts —— POST /api/tokens
//
// 生成一个不绑定 project 或 runner 的 page 访问 token（docs/manager/02，典型用途：readonly token
// 分享给同事看 Dashboard）。kind 固定 'page'——这条 endpoint 不接受调用方指定 kind；管理页登录
// 只接受 page token 或 bootstrap key，project/runner/release token 不在这条登录路径上。

import { zValidator } from '@hono/zod-validator'
import { Hono } from 'hono'
import { createToken } from '../../schema/api.ts'
import { tokens as tokensTable } from '../db/schema.ts'
import type { AppDeps } from '../deps.ts'
import { invalidBody } from '../lib/errors.ts'
import { newPageToken, newTokenId } from '../lib/id.ts'
import { now } from '../lib/time.ts'
import { hashToken } from '../lib/token.ts'
import { requireAdmin, sessionAuth, type SessionVariables } from '../middleware/session-auth.ts'

export function apiTokensRoute(deps: AppDeps) {
  const { db, config } = deps
  const app = new Hono<{ Variables: SessionVariables }>()

  app.post('/', sessionAuth(db, config), requireAdmin(), zValidator('json', createToken.req, invalidBody), (c) => {
    const { role, name } = c.req.valid('json')
    const tokenId = newTokenId()
    const token = newPageToken()

    db.insert(tokensTable)
      .values({ id: tokenId, kind: 'page', role, hash: hashToken(token), runnerId: null, name, createdAt: now() })
      .run()

    return c.json({ tokenId, token })
  })

  return app
}
