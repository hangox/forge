// manager/src/routes/device-network.ts
//
// client 的 network parameters 端点（13-02 §6.1）。挂在 `/v1/devices/me/`。
// M1（docs/design/16 §三）：machine 的 challenge/bind 路由已删（身份层下线）。
// 保留这一个 GET——client 拿 relay/capability 公钥用。

import { Hono } from 'hono'
import type { AppDeps } from '../deps.ts'
import { projectAuth, type AuthVariables } from '../middleware/auth.ts'
import { networkParameters } from './network.ts'

export function deviceNetworkRoute(deps: AppDeps) {
  const { db } = deps
  const app = new Hono<{ Variables: AuthVariables }>()

  // GET /v1/devices/me/network-parameters：network parameters（capability keys + relay + ttl）。
  app.get('/me/network-parameters', projectAuth(db), (c) => {
    return c.json(networkParameters(deps))
  })

  return app
}
