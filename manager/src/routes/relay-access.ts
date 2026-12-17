// manager/src/routes/relay-access.ts
//
// D 档 T09：Relay 准入 callout（13-02 §6.5）。Relay 每收到一条 client 连接都 POST 到这里，
// 问「这个 Endpoint 还 active 吗」。严格返回字面小写 true/false（Relay 只接受 200 + body true）。

import { and, eq, isNull } from 'drizzle-orm'
import { Hono } from 'hono'
import { endpointId as endpointIdSchema } from '../../schema/network.ts'
import { networkEndpoints } from '../db/schema.ts'
import type { AppDeps } from '../deps.ts'
import { relayMachineAuth } from '../middleware/relay-auth.ts'

export function relayAccessRoute(deps: AppDeps) {
  const { db, config } = deps
  const app = new Hono()

  // POST /internal/iroh-relay/access：Relay callout，验 M2M token + Endpoint active。
  app.post('/access', relayMachineAuth(config), (c) => {
    const endpointId = c.req.header('x-iroh-endpoint-id')
    if (!endpointId || !endpointIdSchema.safeParse(endpointId).success) {
      return c.text('false')
    }
    const active = db
      .select({ endpointId: networkEndpoints.endpointId })
      .from(networkEndpoints)
      .where(and(eq(networkEndpoints.endpointId, endpointId), isNull(networkEndpoints.revokedAt)))
      .get()
    return c.text(active ? 'true' : 'false')
  })

  return app
}
