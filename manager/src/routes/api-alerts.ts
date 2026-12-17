// manager/src/routes/api-alerts.ts —— GET /api/alerts/active（docs/design/46 §七）
//
// 返回当前处于 firing 状态的 runner 活跃告警列表，供管理页 Runners 页展示顶部警示条。

import { Hono } from 'hono'
import type { z } from 'zod'
import type { listActiveAlerts } from '../../schema/api.ts'
import type { AppDeps } from '../deps.ts'
import { sessionAuth, type SessionVariables } from '../middleware/session-auth.ts'

export function apiAlertsRoute(deps: AppDeps) {
  const { db, config, alertWatcher } = deps
  const app = new Hono<{ Variables: SessionVariables }>()

  app.get('/active', sessionAuth(db, config), (c) => {
    const items = alertWatcher.stateStore.listActiveFiringAlerts()
    return c.json({ items } satisfies z.infer<typeof listActiveAlerts.res>)
  })

  return app
}
