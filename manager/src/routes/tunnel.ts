// manager/src/routes/tunnel.ts —— GET /v1/runners/:id/tunnel（runner↔manager 反向隧道，
// #54）的协议接线：真正的会话管理/字节分发逻辑在 `lib/tunnel-registry.ts`，这里只做
// "WS 升级请求 → 鉴权 → 交给 TunnelRegistry" 这一层，跟 forge-runner `api/relay.rs` 之于
// `relay/mod.rs` 是同一个分工，也是本仓库 `routes/*.ts` 一贯"协议接线不重实现"的风格。
//
// 【为什么单独一个文件，不挂进 routes/runners.ts】`runners.ts` 已有的三个端点
// （register/heartbeat/jobs/next）全是"请求-响应"语义，跟这里"升级成常驻 WS 连接"的
// 生命周期完全不同，混在一起会让 runners.ts 同时承担两种心智模型。

import { upgradeWebSocket } from '@hono/node-server'
import { Hono } from 'hono'
import { createMiddleware } from 'hono/factory'
import type { AppDeps } from '../deps.ts'
import { ApiError } from '../lib/errors.ts'
import type { TunnelSocket } from '../lib/tunnel-registry.ts'
import { now } from '../lib/time.ts'
import { runnerAuth, type AuthVariables } from '../middleware/auth.ts'

export function tunnelRoute(deps: AppDeps) {
  const app = new Hono<{ Variables: AuthVariables }>()

  app.get(
    '/:id/tunnel',
    runnerAuth(deps.db),
    // runnerAuth 只校验"这是一个有效的 runner_token"、把 token 绑定的 runnerId 塞进
    // `c.get('runner')`——它不知道、也不该知道 URL 路径里的 `:id` 是什么。这里额外核对
    // 两者一致，堵住"用 A 的合法 token 冒充给 B 建隧道"这条路：拿到的是真实凭据，但
    // 凭据的归属跟它想代表的身份对不上，同样不该放行。
    createMiddleware<{ Variables: AuthVariables }>(async (c, next) => {
      const { runnerId } = c.get('runner')
      const pathRunnerId = c.req.param('id')
      if (pathRunnerId !== runnerId) {
        throw new ApiError('BAD_TOKEN', 'runner_token 与路径里的 runner_id 不匹配')
      }
      await next()
    }),
    upgradeWebSocket((c) => {
      const runnerId = c.req.param('id')
      if (!runnerId) {
        // `upgradeWebSocket` 的回调签名里 `c: Context` 是不带路径类型信息的泛化类型，
        // `param('id')` 因此推断成 `string | undefined`——但这条路由本身就是 `/:id/tunnel`，
        // 挂载它的路径段本来就要求这一段存在，运行时走到这个分支意味着路由配置本身被
        // 破坏了，不是正常输入会触发的情况。防御性地直接关闭连接，不是留一个永远不会
        // 命中但类型检查过不去的裸 `!` 断言。
        return { onOpen: (_evt, ws) => ws.close(1011, 'internal routing error: missing :id') }
      }
      // 这条连接对应的 `TunnelSession`——在 `onOpen` 里才真正创建（`register()` 调用点），
      // `onClose` 时用它来源 `unregister()`。声明在闭包里，三个回调共享同一个引用。
      let session: ReturnType<AppDeps['tunnelRegistry']['register']> | undefined

      return {
        onOpen(_evt, ws) {
          const socket: TunnelSocket = {
            send: (bytes) => ws.send(new Uint8Array(bytes)),
            close: () => ws.close(),
          }
          session = deps.tunnelRegistry.register(runnerId, socket)
          deps.alertWatcher.onTunnelConnected(runnerId, now())
          console.log(`[tunnel] runner ${runnerId} 隧道已连接`)
        },
        onMessage(evt) {
          if (!session) return // 理论上不会发生——onOpen 先于 onMessage，防御性判断
          const { data } = evt
          // 协议只用 WS 二进制帧（跟 forge-runner/forge-client 两侧的约定一致）；Node
          // 适配层对文本帧会把 `data` 转成 `string`，不是我们的协议消息，忽略即可，不是
          // 需要报错的异常输入（可能是某个调试工具手滑发了一帧文本探测）。
          if (!(data instanceof ArrayBuffer)) return
          session.handleInbound(new Uint8Array(data))
        },
        onClose() {
          if (session) {
            deps.tunnelRegistry.unregister(runnerId, session)
          }
          console.log(`[tunnel] runner ${runnerId} 隧道已断开`)
        },
        onError(evt) {
          console.warn(`[tunnel] runner ${runnerId} 隧道出错: ${evt instanceof Error ? evt.message : String(evt)}`)
        },
      }
    }),
  )

  return app
}
