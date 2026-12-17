// manager/src/routes/api-plugins.ts
//
// 远端插件中心管理页会话端点（docs/design/47 §3.3）：
//   GET  /api/plugins                                      全部插件摘要
//   GET  /api/plugins/:name/releases                       单个插件全量版本列表 + latest + stagedCount
//   POST /api/plugins/:name/releases/:version/activate     发布版本
//   POST /api/plugins/:name/releases/:version/yank         下线版本
//   POST /api/plugins/:name/releases/:version/restore      恢复已下线版本
//
// 鉴权严格限定为 `sessionAuth(db, config) + requireAdmin()`，不接受 Bearer token，
// readonly 会话返回 403 ROLE_FORBIDDEN。
// ⚠️ 本文件源码与注释严禁出现那两个构建机控制面鉴权中间件标识符（protocol-coverage 纯文本扫描）。

import { Hono } from 'hono'
import { zValidator } from '@hono/zod-validator'
import {
  casPluginReleaseRequest,
  listPluginReleases,
  listPluginsSummary,
  pluginNameParam,
  pluginReleaseVersionParam,
} from '../../schema/api.ts'
import type { z } from 'zod'
import type { AppDeps } from '../deps.ts'
import { invalidBody } from '../lib/errors.ts'
import { requireAdmin, sessionAuth, type SessionVariables } from '../middleware/session-auth.ts'
import {
  activatePluginRelease,
  latestPublishedPlugin,
  listAllPluginSummaries,
  listPluginReleasesForName,
  restorePluginRelease,
  yankPluginRelease,
} from '../lib/plugin-release-service.ts'
import { requireCanonicalVersion, requireValidPluginName } from '../lib/plugin-release-store.ts'

type PluginListResponse = z.infer<typeof listPluginReleases.res>
type PluginsSummaryResponse = z.infer<typeof listPluginsSummary.res>

export function apiPluginsRoute(deps: AppDeps) {
  const { db, config } = deps
  const app = new Hono<{ Variables: SessionVariables }>()

  const actor = (c: { get: (k: string) => unknown }): string => {
    const session = c.get('session') as { name?: string | null; kind?: string } | undefined
    return session?.name || `session:${session?.kind ?? 'unknown'}`
  }

  app.get('/', sessionAuth(db, config), requireAdmin(), (c) => {
    const items = listAllPluginSummaries(db)
    return c.json({ items } satisfies PluginsSummaryResponse)
  })

  app.get(
    '/:name/releases',
    sessionAuth(db, config),
    requireAdmin(),
    zValidator('param', pluginNameParam, invalidBody),
    (c) => {
      const name = requireValidPluginName(c.req.valid('param').name)
      const items = listPluginReleasesForName(db, name)
      return c.json({
        name,
        items,
        latest: latestPublishedPlugin(db, name),
        stagedCount: items.filter((r) => r.state === 'staged').length,
      } satisfies PluginListResponse)
    },
  )

  app.post(
    '/:name/releases/:version/activate',
    sessionAuth(db, config),
    requireAdmin(),
    zValidator('param', pluginReleaseVersionParam, invalidBody),
    zValidator('json', casPluginReleaseRequest, invalidBody),
    (c) => {
      const { name, version } = c.req.valid('param')
      return c.json(
        activatePluginRelease(
          db,
          requireValidPluginName(name),
          requireCanonicalVersion(version),
          c.req.valid('json').expectedCurrentVersion,
          actor(c),
        ),
      )
    },
  )

  app.post(
    '/:name/releases/:version/yank',
    sessionAuth(db, config),
    requireAdmin(),
    zValidator('param', pluginReleaseVersionParam, invalidBody),
    (c) => {
      const { name, version } = c.req.valid('param')
      return c.json(yankPluginRelease(db, requireValidPluginName(name), requireCanonicalVersion(version), actor(c)))
    },
  )

  app.post(
    '/:name/releases/:version/restore',
    sessionAuth(db, config),
    requireAdmin(),
    zValidator('param', pluginReleaseVersionParam, invalidBody),
    zValidator('json', casPluginReleaseRequest, invalidBody),
    (c) => {
      const { name, version } = c.req.valid('param')
      return c.json(
        restorePluginRelease(
          db,
          requireValidPluginName(name),
          requireCanonicalVersion(version),
          c.req.valid('json').expectedCurrentVersion,
          actor(c),
        ),
      )
    },
  )

  return app
}
