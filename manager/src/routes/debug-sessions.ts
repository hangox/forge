// manager/src/routes/debug-sessions.ts —— 「forge debug 远程求助会话」的 manager 侧入口
// （docs/design/36 §7.1 的三个端点）。跟 `routes/tunnel.ts` 同一个分工：**这里只做
// "HTTP/WS 请求 → 鉴权 → 交给 DebugSessionRegistry"这一层**，会话状态、TTL、限流、字节
// 路由全在 `lib/debug-session-registry.ts` 里（文件头写了为什么那样分层）。
//
// 【三条端点的鉴权形状各不相同，这不是疏忽】
//   POST /            projectAuth（求助方是 forge client，带 project token）
//   GET  /:sid/host   projectAuth **且必须是创建它的同一个 token**（§7.1）
//   GET  /:sid/join   **无 token** ——协助方是"同事的 AI"，它手上只有一段求助文本，
//                     不可能有 project token。它带的凭据是配对码派生的 verifier（请求头）。
//                     §7.1 明写"升级前完成校验，失败直接回 HTTP 错误"：这条路径上的失败
//                     必须是一个**能读懂的状态码**（401/409/410/423），不能是"连接被关掉了"
//                     ——协助方那边最需要知道的是"码错了"还是"被别人先用了"。
//
// 【WS 升级前的校验 vs 升级后的登记】本文件里每个端点都分成两段，顺序不能换：
//   ① 升级前：所有**可能以失败告终、且失败要变成 HTTP 状态码**的判定
//   ② onOpen：登记（attach*）——它需要 socket，而 socket 升级成功之后才存在
// 两段之间有一个**真实的窗口**：① 通过了、② 还没发生。它带来的后果逐条写在
// `Registry.attach*` 的注释里（host 重连、join 的 bound 令牌），不要在这里重复。
//
// 🔴 **升级被拒时，客户端只能拿到 HTTP 状态码，拿不到响应体**——这不是本文件的选择，
// 是 `@hono/node-server` 的结构性行为：它把被拒的升级交给 `rejectUpgradeRequest(socket,
// status, responseHeaders)` 处理（`dist/index.mjs:1188`），那个函数只往裸 socket 上写状态行
// 与响应头，**body 整个丢掉**（实测：同一个中间件在普通 GET 上回的是带 `code` 的 JSON，
// 在带 `Upgrade: websocket` 的请求上回的是 `content-length: 0`）。
// ⇒ 因此本文件里那些 `ApiError` 的 message 只进 manager 自己的日志与测试，
// **协助方看到的是状态码**。这不构成信息损失，判据是"状态码到错误码是不是一对一"：
//   join 端点：401→DEBUG_CODE_INVALID、409→DEBUG_SESSION_TAKEN、410→DEBUG_CODE_EXPIRED、
//              423→DEBUG_SESSION_LOCKED、429→DEBUG_RATE_LIMITED —— **正好一一对应**（§7.4
//              给这五个码选 HTTP 状态时就是按"要能从状态码读出来"选的）。
//   host 端点同理（401 凭据 / 403 归属 / 410 会话不存在）。
// ⚠️ **给 client 的实现者**：照状态码映射，不要去找 body 里的 `code` 字段——它不存在。
// 有一条测试专门钉住这个行为（`debug-sessions-route.test.ts` 的「升级被拒时读不到响应体」），
// 哪天这个包改了行为，它会红，那时是**可以**让 client 用上 code 的时候。

import { upgradeWebSocket } from '@hono/node-server'
import { zValidator } from '@hono/zod-validator'
import { Hono } from 'hono'
import { createMiddleware } from 'hono/factory'
import { createDebugSession, debugConnId, debugJoinVerifier, debugSessionEndNotice } from '../../schema/api.ts'
import type { AppDeps } from '../deps.ts'
import { ApiError, invalidBody } from '../lib/errors.ts'
import { MAX_TTL_SECONDS, MIN_TTL_SECONDS } from '../lib/debug-session-registry.ts'
import { projectAuth, type AuthVariables } from '../middleware/auth.ts'

/** §7.1 里协助方带的三个请求头。名字写死在这里，是为了和 `crates/forge-client` 那侧能对上。 */
const HDR_VERIFIER = 'x-forge-debug-verifier'
const HDR_CONN = 'x-forge-debug-conn'
const HDR_JOINER = 'x-forge-debug-joiner'

export function debugSessionsRoute(deps: AppDeps) {
  const { db } = deps
  const app = new Hono<{ Variables: AuthVariables }>()

  // ─── POST /v1/debug/sessions（§7.1）───
  app.post('/', projectAuth(db), zValidator('json', createDebugSession.req, invalidBody), (c) => {
    const { projectId, tokenId } = c.get('project')
    const body = c.req.valid('json')

    // 范围校验在**这里**而不在 schema 里：越界要给出 `DEBUG_TTL_OUT_OF_RANGE` 这个具体码，
    // schema 层的失败只会变成一个泛化的 400（见 `schema/api.ts` 里 `createDebugSession.req`
    // 的同一条注释）。两个方向的越界给同一句文案但带上实际值——用户手上那个数是哪来的
    // （旧版 CLI 的默认值？手改的配置？）只有看到它才能判断。
    if (body.ttlSeconds < MIN_TTL_SECONDS || body.ttlSeconds > MAX_TTL_SECONDS) {
      throw new ApiError(
        'DEBUG_TTL_OUT_OF_RANGE',
        `求助时长必须在 ${MIN_TTL_SECONDS} 到 ${MAX_TTL_SECONDS} 秒之间，收到 ${body.ttlSeconds}`,
      )
    }

    const created = deps.debugSessionRegistry.create({
      projectId,
      createdByTokenId: tokenId,
      sid: body.sid,
      ttlSeconds: body.ttlSeconds,
      joinVerifier: body.joinVerifier,
      hostLabel: body.hostLabel,
      clientVersion: body.clientVersion,
    })
    // 🔴 **三种拒绝各自给一句话**：并发满了的下一步是"去结束一个"，频率满了的下一步是
    // "等一下"，而 sid 撞车的下一步是"换一个 sid 重发"（**不用等**——它是本地就能做的事）。
    // 合并成"操作太频繁"会让第一种情况的人一直重试，而**他重试多少次都不会成功**
    // （§㉞：说了但说错了比不说更糟）。
    if (created === 'too_many_concurrent') {
      throw new ApiError('DEBUG_RATE_LIMITED', '同一项目同时最多 3 个求助会话，请先结束一个再发起')
    }
    if (created === 'too_many_creations') {
      throw new ApiError('DEBUG_RATE_LIMITED', '同一项目每小时最多发起 20 次求助，请稍后再试')
    }
    // 🔴 **不能与上面两条共用 `DEBUG_RATE_LIMITED`，也不能与 join 那条 409 共用
    // `DEBUG_SESSION_TAKEN`**——三者的用户动作各不相同：这条要做的是"换一个 sid 立刻重发"
    // （本地动作、无需等待），而 `DEBUG_SESSION_TAKEN` 说的是"这个会话已经被别人用上了"
    // （换 sid 没用，得换个会话）。⚠️ **client 侧就是靠这个 code 决定"要不要重试"的**
    // （`crates/forge-client/src/cli/exit_codes.rs` 是穷尽 match，新码漏补分支会编译失败）。
    if (created === 'sid_taken') {
      throw new ApiError(
        'DEBUG_SESSION_ID_TAKEN',
        `sessionId ${body.sid} 已经被用过了（活跃会话或历史记录里都有），换一个重试`,
      )
    }
    return c.json(created, 201)
  })

  // ─── GET /v1/debug/sessions/:sid/host（§7.1）───
  app.get(
    '/:sid/host',
    projectAuth(db),
    // 升级前的两道判定：会话在不在（404）、是不是同一个 token（403）。两者都**不能**等
    // 到 onOpen 去判——那时只能关掉 WS，而"被关掉的 WS"在 daemon 日志里是一句没有 code
    // 的断开，排查时和"网络问题"完全同形。
    createMiddleware<{ Variables: AuthVariables }>(async (c, next) => {
      const sid = c.req.param('sid')
      const owner = sid ? deps.debugSessionRegistry.ownerTokenId(sid) : null
      if (!sid || owner === null) {
        throw new ApiError('DEBUG_CODE_EXPIRED', '求助会话不存在或已结束')
      }
      if (owner !== c.get('project').tokenId) {
        // 403（`OPERATION_FORBIDDEN`）而不是 404 **也不是 401**：**会话确实存在**，只是不归你。
        // 返回 404 会让人以为 sid 抄错了；返回 401（`BAD_TOKEN` 那个码）会说成"你的凭据无效"
        // ——而它明明有效，只是不是创建这个会话的那一个。这两种说法都会把人送到错误的下一步。
        throw new ApiError('OPERATION_FORBIDDEN', '这个求助会话是用另一个 project token 创建的')
      }
      await next()
    }),
    upgradeWebSocket((c) => {
      const sid = c.req.param('sid')
      const tokenId = c.get('project')?.tokenId
      if (!sid || !tokenId) {
        // 与 tunnel.ts 同一个防御分支：走到这里说明路由配置本身被破坏了，不是正常输入。
        return { onOpen: (_evt, ws) => ws.close(1011, 'internal routing error: missing :sid') }
      }
      // `onClose` 需要它来做身份比较（见 Registry.detachHost 的注释）——闭包共享同一个引用。
      let socket: Parameters<typeof deps.debugSessionRegistry.detachHost>[1] | undefined

      return {
        onOpen(_evt, ws) {
          const s = {
            send: (bytes: Uint8Array) => ws.send(new Uint8Array(bytes)),
            sendText: (text: string) => ws.send(text),
            close: () => ws.close(),
          }
          socket = s
          const attached = deps.debugSessionRegistry.attachHost(sid, tokenId, s)
          if (!attached.ok) {
            // 极窄：升级前刚检查过，只有"在这一瞬间会话被结束了"能走到这里。
            ws.close(1011, `debug session is no longer active (${attached.reason})`)
          }
        },
        onMessage(evt) {
          const { data } = evt
          if (data instanceof ArrayBuffer) {
            // 数据帧：`16B connId ‖ 8B 计数器 ‖ 密文`，manager 不解析（§7.3）。
            deps.debugSessionRegistry.routeFromHost(sid, new Uint8Array(data))
            return
          }
          if (typeof data !== 'string') return
          // 文本帧 = 求助方的控制帧（§7.2 只有一个：`ending`）。
          //
          // 🔴 **解析失败不是"忽略这一帧"，是按 `protocol_error` 结束会话。** 判据：
          // "听不懂但继续跑"会让求助方那边显示一个**已经死掉、却还挂在界面上直到 TTL**
          // 的会话（daemon 已经退出、不再执行任何命令），而两端都不响。反过来，"一个
          // 野生的文本帧把会话打死"的代价是可见且可恢复的（两端都收到 `closed` 与原因）。
          const parsed = debugSessionEndNotice.safeParse(safeJson(data))
          if (!parsed.success) {
            console.warn(`[debug-session] ${sid} 收到了无法解析的控制帧，按 protocol_error 结束`)
            deps.debugSessionRegistry.endSession(sid, 'protocol_error')
            return
          }
          deps.debugSessionRegistry.endByHost(sid, parsed.data.reason)
        },
        onClose() {
          // ⚠️ 传 socket：重连之后旧连接的 onClose 会迟到（见 detachHost 的注释）。
          if (socket) deps.debugSessionRegistry.detachHost(sid, socket)
        },
        onError(evt) {
          console.warn(
            `[debug-session] ${sid} 求助方连接出错: ${evt instanceof Error ? evt.message : String(evt)}`,
          )
        },
      }
    }),
  )

  // ─── GET /v1/debug/sessions/:sid/join（§7.1，无 token）───
  app.get(
    '/:sid/join',
    // ①+② 合成一个中间件：请求头形态、配对码、绑定状态、频率准入，四件事都是同一个决定
    // ——"这条连接许不许进来"——而且都必须在升级之前有答案（§7.1）。拆成多个中间件只是为了
    // 把 sid/connId 在它们之间传一趟，那需要给 Variables 加两个字段，而那两个字段的任何
    // 一个读错都只会表现为"某处判断莫名不生效"。
    createMiddleware(async (c, next) => {
      const sid = c.req.param('sid')
      if (!sid) throw new ApiError('DEBUG_CODE_EXPIRED', '求助会话不存在或已结束')

      // ⚠️ 请求头形态不对与配对码不对，对外**都回 `DEBUG_CODE_INVALID`**：从协助方的角度看
      // 它们是同一件事——"我手上这份求助信息用不了"，而它的下一步动作也一样（回去核对，
      // 或者升级 CLI）。区分开只会多出两个用户不知道该怎么处理的码。
      const verifierRaw = c.req.header(HDR_VERIFIER)
      const connRaw = c.req.header(HDR_CONN)
      if (!verifierRaw || !debugJoinVerifier.safeParse(verifierRaw).success) {
        throw new ApiError('DEBUG_CODE_INVALID', `请求头 ${HDR_VERIFIER} 缺失或形态非法`)
      }
      if (!connRaw || !debugConnId.safeParse(connRaw).success) {
        throw new ApiError('DEBUG_CODE_INVALID', `请求头 ${HDR_CONN} 缺失或形态非法（应为 32 位小写 hex）`)
      }
      // joinerToken 只在**已绑定之后**才有；未绑定时这个头必然缺失，而那是正常路径，
      // 所以它是"有就传进去比"，不是"没有就拒"。`null` 与"传了一个错的"在 joinSession
      // 里走的是同一条分支（都不等于 session.joinerToken）——区别只有求解方看得见。
      const joinerToken = c.req.header(HDR_JOINER) ?? null

      const joined = deps.debugSessionRegistry.joinSession(sid, verifierRaw, joinerToken)
      if (!joined.ok) throw new ApiError(JOIN_FAILURE_CODES[joined.reason], JOIN_FAILURE_MESSAGES[joined.reason])

      // §7.5 的"同一会话 120/分钟"：**必须在这里消费**，因为超出时要回 429（HTTP）。
      if (!deps.debugSessionRegistry.tryConsumeJoinerConn(sid)) {
        throw new ApiError('DEBUG_RATE_LIMITED', '这条求助会话的连接过于频繁，请稍后再试')
      }
      await next()
    }),
    upgradeWebSocket((c) => {
      const sid = c.req.param('sid')
      // 中间件已经校验过形态，这里只是取值（不再重复解析）。取不到 = 路由配置被破坏了。
      const connId = c.req.header(HDR_CONN)
      if (!sid || !connId) {
        return { onOpen: (_evt, ws) => ws.close(1011, 'internal routing error: missing :sid') }
      }
      return {
        onOpen(_evt, ws) {
          const attached = deps.debugSessionRegistry.attachJoiner(sid, connId, {
            send: (bytes) => ws.send(new Uint8Array(bytes)),
            sendText: (text) => ws.send(text),
            close: () => ws.close(),
          })
          if (!attached.ok) {
            // `too_many_connections`（§7.5 并发 4）只能在这里拒绝——它是"连接数"这件事本身，
            // 升级之前没有连接可数。1013 = "稍后再试"，与 1011（内部错误）区分开：
            // 前者协助方**应该重试**，后者重试没有意义。
            //
            // `duplicate_conn` 走 1011 一侧：它意味着**同一条 connId 已有连接活着**，
            // 而官方 client 每条连接都新生成随机 16 字节 ⇒ 出现它只可能是客户端有 bug
            // 或有人手工构造。这种"重试也没用"的情形与内部错误同类。
            const code = attached.reason === 'too_many_connections' ? 1013 : 1011
            ws.close(code, `debug join rejected: ${attached.reason}`)
          }
        },
        onMessage(evt) {
          const { data } = evt
          // 协助方只有数据帧（§7.3）：`8B 计数器 ‖ 密文`，manager 补上 connId 再转发。
          // 文本帧不在协议里——忽略，不结束会话（与求助方那条不同：那边的文本帧是**有定义** 的，
          // 解析失败说明它坏了；这边根本没有文本帧这个通道，收到只可能是中间设备塞进来的东西）。
          if (!(data instanceof ArrayBuffer)) return
          deps.debugSessionRegistry.routeFromJoiner(sid, connId, new Uint8Array(data))
        },
        onClose() {
          deps.debugSessionRegistry.detachJoiner(sid, connId)
        },
        onError(evt) {
          console.warn(
            `[debug-session] ${sid} 协助方连接 ${connId} 出错: ${evt instanceof Error ? evt.message : String(evt)}`,
          )
        },
      }
    }),
  )

  return app
}

/** `joinSession` 的五种失败各自对应的错误码（§7.4）。**穷尽映射写成表**：加一种失败时这里
 * 会因缺 key 而类型报错，不用指望"改了 registry 记得回来改路由"。 */
const JOIN_FAILURE_CODES: Record<
  'not_found' | 'invalid_verifier' | 'taken' | 'locked' | 'expired',
  'DEBUG_CODE_INVALID' | 'DEBUG_CODE_EXPIRED' | 'DEBUG_SESSION_TAKEN' | 'DEBUG_SESSION_LOCKED'
> = {
  not_found: 'DEBUG_CODE_EXPIRED',
  expired: 'DEBUG_CODE_EXPIRED',
  invalid_verifier: 'DEBUG_CODE_INVALID',
  taken: 'DEBUG_SESSION_TAKEN',
  locked: 'DEBUG_SESSION_LOCKED',
}

const JOIN_FAILURE_MESSAGES: Record<keyof typeof JOIN_FAILURE_CODES, string> = {
  not_found: '求助会话不存在或已结束',
  expired: '配对码已过期，或这次求助已经被使用过',
  invalid_verifier: '配对码不正确',
  // 这一句要能解释"我的码是对的为什么进不去"——只说"已被使用"会让人去怀疑自己抄错。
  taken: '这次求助已经被别人接手了（求助只能被第一个使用者占用）',
  locked: '配对码被多次输错，这次求助已锁定并结束。请确认码是否外泄，再重新发起一次',
}

/** JSON.parse 的失败路径返回 `null` 而不是抛出——控制帧的"坏"要和"会话坏了"分开处理。 */
function safeJson(text: string): unknown {
  try {
    return JSON.parse(text)
  } catch {
    return null
  }
}
