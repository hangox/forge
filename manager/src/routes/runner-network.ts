// manager/src/routes/runner-network.ts
//
// D 档 T07/T09：runner 的 Endpoint challenge/bind/地址上报（13-02 §6.3）。挂在 `/v1/runners`，
// 与 runners.ts（注册/心跳）同一 base path，路径不同（/me/network/...）。

import { eq } from 'drizzle-orm'
import { zValidator } from '@hono/zod-validator'
import { Hono } from 'hono'
import type { z } from 'zod'
import { bindNetworkEndpoint, networkChallenge, updateNetworkAddress } from '../../schema/network.ts'
import { runners } from '../db/schema.ts'
import type { AppDeps } from '../deps.ts'
import { ApiError, invalidBody } from '../lib/errors.ts'
import { bindEndpoint, createChallenge } from '../lib/network-endpoints.ts'
import { sameRelaySetOrSubset } from '../lib/network-policy.ts'
import { activeRelayUrls } from '../lib/relay-list.ts'
import { now } from '../lib/time.ts'
import { runnerAuth, type AuthVariables } from '../middleware/auth.ts'
import { networkParameters } from './network.ts'

export function runnerNetworkRoute(deps: AppDeps) {
  const { db, config } = deps
  const app = new Hono<{ Variables: AuthVariables }>()

  // GET /v1/runners/me/network-parameters：network parameters（capability keys + relay + ttl）。
  app.get('/me/network-parameters', runnerAuth(db), (c) => {
    return c.json(networkParameters(deps))
  })

  // POST /v1/runners/me/network/challenge：给 runner 一个绑定 challenge。
  app.post('/me/network/challenge', runnerAuth(db), (c) => {
    const { runnerId } = c.get('runner')
    const res: z.infer<typeof networkChallenge.res> = createChallenge(db, 'runner', runnerId)
    return c.json(res)
  })

  // PUT /v1/runners/me/network-endpoint：验 proof 并绑定 Endpoint。
  app.put(
    '/me/network-endpoint',
    runnerAuth(db),
    zValidator('json', bindNetworkEndpoint.req, invalidBody),
    (c) => {
      const { runnerId } = c.get('runner')
      const body = c.req.valid('json')
      const result = bindEndpoint(db, {
        kind: 'runner',
        runnerId,
        label: null,
        endpointId: body.endpointId,
        challengeId: body.challengeId,
        signatureB64: body.signature,
        replace: body.replace,
      })
      return c.json(result)
    },
  )

  // PUT /v1/runners/me/network-address：地址上报（13-02 §6.3）。
  app.put(
    '/me/network-address',
    runnerAuth(db),
    zValidator('json', updateNetworkAddress.req, invalidBody),
    (c) => {
      const { runnerId } = c.get('runner')
      const descriptor = c.req.valid('json')
      const row = db.select().from(runners).where(eq(runners.id, runnerId)).get()
      if (!row?.irohEndpointId) throw new ApiError('ENDPOINT_NOT_BOUND', 'runner Endpoint 未绑定')
      if (descriptor.endpointId !== row.irohEndpointId) throw new ApiError('ENDPOINT_MISMATCH', 'endpointId 与已绑定不符')
      // 子集校验的"Manager 发布的 Relay 列表"自 2026-08-28 起来自 relays 表（docs/manager/08
      // 方案①a）——本路由每次上报都查表，POST/DELETE /api/relays 即热生效。⚠️ 这也是 DELETE
      // 防线存在的理由（08 §1.3）：删掉一个仍被 runner 挂着的 relay，这里下一次上报就 409，
      // 上报 loop 退避重试永远失败 → endpoint 地址过期 → capability 503 → 静默降级 HTTP。
      if (!sameRelaySetOrSubset(descriptor.relayUrls, activeRelayUrls(db))) {
        throw new ApiError('INVALID_RELAY_URL', 'relayUrls 不属于 Manager 发布的 Relay 列表')
      }
      // TODO(v2)：descriptor.dataPlaneVersions 目前未校验——当前 version 恒为 1，能上报地址的
      // runner 必支持 v1，不检查不出错；将来升 v2 时要补「上报的 dataPlaneVersions 含当前版本」。
      db.update(runners)
        .set({ irohEndpointAddr: descriptor, irohEndpointUpdatedAt: now() })
        .where(eq(runners.id, runnerId))
        .run()
      return c.json({})
    },
  )

  return app
}

