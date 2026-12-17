// manager/src/routes/auth.ts —— POST /v1/auth/verify
//
// runner 自己没有 token 表——runner 侧 HTTP 数据面兜底路径（sync.rs/git.rs 的
// `ProjectAuth`）与 `/debug/*` 鉴权（admin token）都要靠这个口回问 manager
// （docs/runner/02「鉴权模型」，manager/02:391）。这条端点本身走 runner token 鉴权
// （design/02 端点总览把它归在"runner → manager"一组，不是匿名开放——否则等于谁都能拿它
// 当 token 有效性探测器）。
//
// 【2026-08-25 加 kind='project'】身份模型改造（457fc96）把 client 发的 Bearer token 从
// device token 换成了 project token，但这个端点当时只改了 manager 侧路由的归属校验
// （builds.ts 等走 projectAuth），漏了这个端点本身——runner 拿 project token 来问这里，
// 一直只认 kind∈{device,page}，HTTP 数据面因此整条断掉（BAD_TOKEN）。见
// docs/testing/09-fast-follow-待办.md §⑫.2。

import { and, eq, inArray, isNull } from 'drizzle-orm'
import { zValidator } from '@hono/zod-validator'
import { Hono } from 'hono'
import { z } from 'zod'
import { authVerify } from '../../schema/api.ts'
import { tokens } from '../db/schema.ts'
import type { AppDeps } from '../deps.ts'
import { runnerAuth, touchTokenUsage, type AuthVariables } from '../middleware/auth.ts'
import { ApiError, invalidBody } from '../lib/errors.ts'
import { hashToken } from '../lib/token.ts'

export function authRoute(deps: AppDeps) {
  const { db } = deps
  const app = new Hono<{ Variables: AuthVariables }>()

  app.post('/verify', runnerAuth(db), zValidator('json', authVerify.req, invalidBody), (c) => {
    const body = c.req.valid('json')

    // hashToken 而不是 safeEqual 逐条比对：token 落库只存 hash（manager/01「为什么...
    // token 存 hash」），等值查询走 tokens_hash_uq 索引，跟 projectAuth/runnerAuth 同一套
    // 机制。只接受 kind=page/project——这条端点的协议契约（schema/AuthVerifyResponse.json
    // 的 kind 枚举）就只有这两种，bootstrap/runner/release 类型的 token 即使 hash 命中也不该被
    // 这个口认可（它们各自有专门的鉴权路径，不该被这里意外接受）。
    //
    // 【为什么下面统一报同一个 BAD_TOKEN，不为"类型不对"单开一个更精确的码——安全决定，
    // 不是偷懒，reviewer 的实现契约拍板】如果给"token 存在但类型不对"单独返回一个不同于
    // "token 根本不存在"的错误码，等于告诉调用方"这是一个真实存在、有效的 token，只是用
    // 错了地方"——对一个**泄露的 runner token**（比如从某台 runner 机器上偷到的）拿来
    // 试探这个 device/page/project 校验口的场景，这是一次实打实的信息泄露：区分开会让持有者
    // 知道"这串字符是伪造的垃圾"和"这是真实凭据、只是类型不匹配"，后者会告诉它往哪个方向
    // 继续试探更有价值。**统一成 BAD_TOKEN，几种情况对外表现完全相同，不泄露这个区分信号**——
    // 以后想把这里的错误提示改得更精确时，先回来看这段注释，不要把这条安全决定当成可以
    // 顺手优化掉的实现细节。
    const row = db
      .select()
      .from(tokens)
      .where(and(eq(tokens.hash, hashToken(body.token)), inArray(tokens.kind, ['page', 'project']), isNull(tokens.revokedAt)))
      .get()
    if (!row) {
      throw new ApiError('BAD_TOKEN', 'token 无效、已吊销，或不是 device/page/project 类型')
    }

    touchTokenUsage(db, row.id, row.lastUsedAt)

    // kind=project 时 row.projectId 非空，kind=page 时为空——这是数据模型的不变量（每种
    // token 创建时只填对应的外键列），不是这里现算的；schema 的 superRefine 也会在响应序列化前
    // 再校验一遍这条不变量，双重保险。
    return c.json({ kind: row.kind as 'page' | 'project', role: row.role, projectId: row.projectId } satisfies z.infer<typeof authVerify.res>)
  })

  return app
}
