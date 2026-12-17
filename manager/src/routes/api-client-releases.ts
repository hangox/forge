// manager/src/routes/api-client-releases.ts
//
// 管理页那一组（docs/design/24 §四最后一条 / §6.4 入口 ②）：
//   GET  /api/client-releases                       全量列表（含未发布与已下线）
//   POST /api/client-releases/:version/activate     点按钮发布
//   POST /api/client-releases/:version/yank         紧急下线
//   POST /api/client-releases/:version/restore      把被撤下的版本放回发布流
//
// 【先讲意图】这一组与 `/v1/admin/client-releases/*` 是**同一批 service 函数的两个入口**，
// 区别只在凭据：管理页只认登录会话（`sessionAuth()+requireAdmin()`，挂法照抄
// `routes/api-tokens.ts`），**永远不认 `FORGE_RELEASE_KEY`**——24 §6.4 那句
// "FORGE_RELEASE_KEY 绝不能进浏览器"的实现方式就是把这两组端点的鉴权中间件彻底分开，
// 而不是"两组都接受两种凭据然后按角色放行"。§10 专门有一条测两个方向都被拒。
//
// ⚠️ 本文件注释里不出现 `bootstrapAuth` / `runnerAuth` 两个词，理由与
// `routes/admin-client-releases.ts` 文件头写的那条一样（protocol-coverage 是纯文本扫描）。

import { Hono } from 'hono'
import { zValidator } from '@hono/zod-validator'
import { casClientReleaseRequest, clientReleaseVersionParam, listClientReleases } from '../../schema/api.ts'
import type { z } from 'zod'

/** 响应形状的别名——用 `satisfies` 而不是 `as`：`as` 会把不匹配的字段静默放行，
 *  而这条响应正是前端渲染的依据，字段名写错时页面只会显示空，不会报错。 */
type ClientReleaseListResponse = z.infer<typeof listClientReleases.res>
import type { AppDeps } from '../deps.ts'
import { invalidBody } from '../lib/errors.ts'
import { requireAdmin, sessionAuth, type SessionVariables } from '../middleware/session-auth.ts'
import {
  activateClientRelease,
  clientReleaseStoreMetaExists,
  latestPublished,
  listReleases,
  restoreClientRelease,
  yankClientRelease,
} from '../lib/client-release-service.ts'
import { requireCanonicalVersion } from '../lib/client-release-store.ts'

export function apiClientReleasesRoute(deps: AppDeps) {
  const { db, config } = deps
  const app = new Hono<{ Variables: SessionVariables }>()

  // activatedBy 在这一组能记到**具体的人**（会话名），与 release-key 那组只有凭据类别不同
  // ——这正是两条入口分开存在的价值之一：事后能区分"谁在页面上点的"和"哪次运维命令推的"。
  const actor = (c: { get: (k: string) => unknown }): string => {
    const session = c.get('session') as { name?: string | null; kind?: string } | undefined
    return session?.name || `session:${session?.kind ?? 'unknown'}`
  }

  app.get('/', sessionAuth(db, config), requireAdmin(), (c) => {
    const items = listReleases(db)
    return c.json(
      {
        items,
        // 🔴 latest 由服务端算（compareVersions），**不要让前端自己排序**：
        // '0.10.0' 字典序小于 '0.9.0'，前端一算就会与公开端点 /v1/client/latest 给出不同的
        // "当前生效版本"，而这两个不一致时运维会信管理页那个。
        latest: latestPublished(db),
        stagedCount: items.filter((r) => r.state === 'staged').length,
        // 24 §6.4：闸门没人记得点就等于没有闸门，所以"有 staged 待发布"必须是页面上主动
        // 展示的计数，不是让人自己数表。
        seedImported: clientReleaseStoreMetaExists(db),
      } satisfies ClientReleaseListResponse,
    )
  })

  app.post(
    '/:version/activate',
    sessionAuth(db, config),
    requireAdmin(),
    zValidator('param', clientReleaseVersionParam, invalidBody),
    zValidator('json', casClientReleaseRequest, invalidBody),
    (c) => {
      const version = requireCanonicalVersion(c.req.valid('param').version)
      return c.json(activateClientRelease(db, version, c.req.valid('json').expectedCurrentVersion, actor(c)))
    },
  )

  app.post(
    '/:version/yank',
    sessionAuth(db, config),
    requireAdmin(),
    zValidator('param', clientReleaseVersionParam, invalidBody),
    (c) => {
      return c.json(yankClientRelease(db, requireCanonicalVersion(c.req.param('version')), actor(c)))
    },
  )

  app.post(
    '/:version/restore',
    sessionAuth(db, config),
    requireAdmin(),
    zValidator('param', clientReleaseVersionParam, invalidBody),
    zValidator('json', casClientReleaseRequest, invalidBody),
    (c) => {
      const version = requireCanonicalVersion(c.req.valid('param').version)
      return c.json(restoreClientRelease(db, version, c.req.valid('json').expectedCurrentVersion, actor(c)))
    },
  )

  return app
}
