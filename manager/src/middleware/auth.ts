// manager/src/middleware/auth.ts
//
// 四类凭据鉴权（docs/manager/01-数据模型.md「tokens」+ docs/manager/02-API设计.md 总则）：
//   - bootstrap key：来自 FORGE_BOOTSTRAP_KEY 环境变量，不落库，只用于 runner 注册和管理页直登。
//   - project token：绑定 project，client 的构建、报告和网络参数请求使用，鉴权时查 tokens 表按 hash 比对。
//   - runner token（fgr_ 前缀）：绑定 runner，runner 的心跳、领活和回报使用，kind='runner'。
//   - release token（fgk_ 前缀，2026-09-04 docs/design/24 §6.5 改稿）：CLI 发布凭据，
//     kind='release'，**查表**而不是比环境变量——见下面 releaseAuth 的注释。
// 各类鉴权失败按端点返回对应的 401 code（BAD_BOOTSTRAP / BAD_TOKEN / BAD_RELEASE_KEY）。
// project token 的 role/actionScopes 随 project context 传递；page token 只用于管理页会话，
// 不要把管理页的 role 门槛与 runner/project 的 Bearer 鉴权混成一套。

import { and, eq, isNull } from 'drizzle-orm'
import { createMiddleware } from 'hono/factory'
import type { Config } from '../lib/config.ts'
import { ApiError } from '../lib/errors.ts'
import { observeRunnerProtocol, readRunnerCapabilities, readRunnerProtocol, readRunnerTunnelWireVersion } from '../lib/protocol.ts'
import { now } from '../lib/time.ts'
import { hashToken, safeEqual } from '../lib/token.ts'
import type { Db } from '../db/client.ts'
import { tokens } from '../db/schema.ts'

export interface AuthedProject {
  tokenId: string
  projectId: string
  role: 'admin' | 'readonly'
  actionScopes: string[]
}

export interface AuthedRunner {
  runnerId: string
}

export interface AuthedReleaseToken {
  tokenId: string
  name: string | null
}

export type AuthVariables = {
  project: AuthedProject
  runner: AuthedRunner
  /** releaseAuth 命中后挂上的发布凭据身份（供审计日志用，绝不含明文）。 */
  releaseToken: AuthedReleaseToken
}

// 节流写 tokens.lastUsedAt：manager/01 两处注释都是 ">60s 才写"，量级对不上没关系，
// 这条路径 QPS 接近零（manager/00「不为吞吐优化」），这里只是避免热路径上的 long-poll
// 把 tokens 表写爆。
//
// 【提成共享函数，不只是共享常量，reviewer 指出】三个鉴权入口（projectAuth/runnerAuth/
// `POST /v1/auth/verify`）都要做同一件事——2026-08-18 当天 `TOUCH_THROTTLE_MS` 就在新增的
// `routes/auth.ts` 里重新长出过一份同名同值、但没有导入的私有常量，证明"共享一个常量"防不住
// "下一个人重新实现一遍这段逻辑"，只有让"调用现成的 `touchTokenUsage()`"比"自己抄一遍
// if/update"更省事，这个坑才不会一直被重新踩。project/runner token 都没有对应的 device 行，
// `touchTokenUsage()` 只更新 tokens.lastUsedAt；`/v1/auth/verify` 对 page token 也只更新这列，
// 不再尝试写已经删除的 devices 表。
export const TOUCH_THROTTLE_MS = 60_000

export function touchTokenUsage(db: Db, tokenId: string, lastUsedAt: number | null): void {
  const t = now()
  if (!lastUsedAt || t - lastUsedAt > TOUCH_THROTTLE_MS) {
    db.update(tokens).set({ lastUsedAt: t }).where(eq(tokens.id, tokenId)).run()
  }
}

function extractBearer(authHeader: string | undefined): string {
  if (!authHeader || !authHeader.startsWith('Bearer ')) {
    throw new ApiError('BAD_TOKEN', '缺少 Authorization: Bearer <token>')
  }
  const token = authHeader.slice('Bearer '.length).trim()
  if (token.length === 0) throw new ApiError('BAD_TOKEN', 'token 为空')
  return token
}

export function bootstrapAuth(config: Config) {
  return createMiddleware(async (c, next) => {
    const token = extractBearerOrBootstrap(c.req.header('authorization'))
    if (!safeEqual(token, config.bootstrapKey)) {
      throw new ApiError('BAD_BOOTSTRAP', 'bootstrap key 不匹配')
    }
    await next()
  })
}

// ─────────────────────────────────────────────
// CLI 发布凭据（docs/design/24 §6.5 改稿版）
// ─────────────────────────────────────────────
//
// 形态与 runnerAuth/projectAuth 并列：**查 tokens 表**，不跟环境变量比。
// 改这一处的理由不是"env 不方便"，是 env 给不了三件凭据必需的能力——轮换、撤销、
// 看到最后一次使用时间（§二.3 通用原则"能在管理页配置的东西一律不用 env"）。
// env 版本里"FORGE_RELEASE_KEY 未配置就每请求拒绝"那一整段防御，在这里由
// "表里没有有效的 kind='release' 行 ⇒ 一律 401" 自然覆盖，而且更强：
// 撤销单个 token 不需要重启容器，也不影响其它 token。
//
// ⚠️ 错误码沿用 `BAD_RELEASE_KEY`（不是 BAD_TOKEN）：这把钥匙的权限是"向全公司开发机
// 推送可执行代码"，与 project/runner token 的失败必须在协议层可区分——运维看到
// BAD_RELEASE_KEY 知道要去管理页查发布凭据，看到 BAD_TOKEN 会去查项目配置。
export function releaseAuth(db: Db) {
  return createMiddleware<{ Variables: AuthVariables }>(async (c, next) => {
    // 🔴 不用共享的 extractBearer：它在"没有 Authorization 头"时抛 BAD_TOKEN。那条路径是给
    // project/runner token 用的，而这里"缺头"的准确含义是"没带发布凭据"，报 BAD_TOKEN 会让
    // 运维去查项目配置而不是查发布凭据（§㉞：说了但说错了，比什么都不说更坏）。
    // 写这条测试时才注意到：带会话 cookie 打发布端点，原来会拿到 BAD_TOKEN。
    const authHeader = c.req.header('authorization')
    if (!authHeader || !authHeader.startsWith('Bearer ')) {
      throw new ApiError('BAD_RELEASE_KEY', '缺少 Authorization: Bearer <release token>')
    }
    const token = authHeader.slice('Bearer '.length).trim()
    if (token.length === 0) throw new ApiError('BAD_RELEASE_KEY', 'release token 为空')
    const row = db
      .select()
      .from(tokens)
      .where(and(eq(tokens.hash, hashToken(token)), eq(tokens.kind, 'release'), isNull(tokens.revokedAt)))
      .get()
    if (!row) {
      // 🔴 不区分"这个 token 不存在"与"存在但已撤销"——两者给同一个响应。发布凭据的
      // 探测面比 project token 更大（这条路径公开可达、错误码独立），把"已撤销"说出来
      // 等于给持有旧值的人一个免费的存在性预言机。
      throw new ApiError('BAD_RELEASE_KEY', 'release token 无效或已撤销（管理页 /api/release-tokens 可查）')
    }
    touchTokenUsage(db, row.id, row.lastUsedAt)
    // 审计用（§6.5 要求记录 version/platform/digest/size/commit/pipeline，且"不记录凭据
    // 本身"）——路由把 tokenId/name 写进日志，永远不写明文。
    c.set('releaseToken', { tokenId: row.id, name: row.name })
    await next()
  })
}

// bootstrap key 校验失败的语义是 BAD_BOOTSTRAP 而不是 BAD_TOKEN——单独包一层，避免复用
// extractBearer 时把 401 code 弄混（两个 code 的 HTTP status 恰好都是 401，容易被误判成
// "反正一样"而合并，但 code 是协议的一部分，见 schema/errors.ts 文件头）。
function extractBearerOrBootstrap(authHeader: string | undefined): string {
  if (!authHeader || !authHeader.startsWith('Bearer ')) {
    throw new ApiError('BAD_BOOTSTRAP', '缺少 Authorization: Bearer <bootstrap key>')
  }
  return authHeader.slice('Bearer '.length).trim()
}

export function projectAuth(db: Db) {
  return createMiddleware<{ Variables: AuthVariables }>(async (c, next) => {
    const token = extractBearer(c.req.header('authorization'))
    const hash = hashToken(token)
    const row = db
      .select()
      .from(tokens)
      .where(and(eq(tokens.hash, hash), eq(tokens.kind, 'project'), isNull(tokens.revokedAt)))
      .get()
    if (!row || !row.projectId) {
      throw new ApiError('BAD_TOKEN', 'project token 无效或已吊销')
    }

    // project 是长期身份，不维护机器在线状态；这里只写 tokens.lastUsedAt。
    touchTokenUsage(db, row.id, row.lastUsedAt)

    c.set('project', { tokenId: row.id, projectId: row.projectId, role: row.role, actionScopes: row.actionScopes ?? [] })
    await next()
  })
}

export function runnerAuth(db: Db, options: { observeDockerProtocol?: boolean } = {}) {
  return createMiddleware<{ Variables: AuthVariables }>(async (c, next) => {
    const token = extractBearer(c.req.header('authorization'))
    const hash = hashToken(token)
    const row = db
      .select()
      .from(tokens)
      .where(and(eq(tokens.hash, hash), eq(tokens.kind, 'runner'), isNull(tokens.revokedAt)))
      .get()
    if (!row || !row.runnerId) {
      throw new ApiError('BAD_TOKEN', 'runner token 无效或已吊销')
    }

    // runners 表没有 lastSeenAt 这种字段（心跳自己维护 lastHeartbeatAt），
    // touchTokenUsage 只写 tokens.lastUsedAt，不会尝试更新已经删除的 device 行。
    touchTokenUsage(db, row.id, row.lastUsedAt)

    c.set('runner', { runnerId: row.runnerId })
    // native v2 有独立版本协商，不能让它缺省的 Docker v1 headers 覆盖 runners 表上的 v1
    // protocol observation；否则仅 native runner 在线就会污染 /v1 enforce 的错误分类。
    if (options.observeDockerProtocol !== false) {
      observeRunnerProtocol(
        db,
        row.runnerId,
        readRunnerProtocol((name) => c.req.header(name)),
        readRunnerTunnelWireVersion((name) => c.req.header(name)),
        readRunnerCapabilities((name) => c.req.header(name)),
      )
    }
    await next()
  })
}
