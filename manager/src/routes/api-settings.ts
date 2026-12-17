// manager/src/routes/api-settings.ts —— GET/PATCH /api/settings/*
//
// 运行时设置管理面。GET 对登录会话开放，PATCH 仅 admin；PATCH 先持久化 settings 表，
// 再同步 deps 里的进程内投影，因此下一次读取/后续调度决策无需重启 manager 即可看到新值。

import { Hono } from 'hono'
import { zValidator } from '@hono/zod-validator'
import { alertSettingsSchema, loadAwareSchedulingSetting } from '../../schema/api.ts'
import type { AppDeps } from '../deps.ts'
import { ApiError, invalidBody } from '../lib/errors.ts'
import { requireAdmin, sessionAuth, type SessionVariables } from '../middleware/session-auth.ts'

export function apiSettingsRoute(deps: AppDeps) {
  const { db, config, loadAwareSchedulingSettings, alertSettings } = deps
  const app = new Hono<{ Variables: SessionVariables }>()

  app.get('/load-aware-scheduling', sessionAuth(db, config), (c) => {
    return c.json(loadAwareSchedulingSetting.res.parse({ enabled: loadAwareSchedulingSettings.enabled, threshold: loadAwareSchedulingSettings.threshold }))
  })

  app.patch(
    '/load-aware-scheduling',
    sessionAuth(db, config),
    requireAdmin(),
    zValidator('json', loadAwareSchedulingSetting.patchReq, invalidBody),
    (c) => {
      const patch = c.req.valid('json')
      loadAwareSchedulingSettings.set(patch)
      return c.json(loadAwareSchedulingSetting.res.parse({ enabled: loadAwareSchedulingSettings.enabled, threshold: loadAwareSchedulingSettings.threshold }))
    },
  )

  app.get('/alerts', sessionAuth(db, config), (c) => {
    return c.json(alertSettingsSchema.res.parse(alertSettings.snapshot()))
  })

  app.patch(
    '/alerts',
    sessionAuth(db, config),
    requireAdmin(),
    zValidator('json', alertSettingsSchema.patchReq, invalidBody),
    (c) => {
      const patch = c.req.valid('json')
      try {
        const next = alertSettings.set(patch)
        return c.json(alertSettingsSchema.res.parse(next))
      } catch (err) {
        throw new ApiError('INVALID_BODY', err instanceof Error ? err.message : String(err))
      }
    },
  )

  return app
}
