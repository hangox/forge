// manager/src/routes/api-jobs.ts —— GET /api/jobs、GET /api/jobs/:id、DELETE /api/jobs/:id、
// POST /api/jobs/:id/force-release、POST /api/jobs/hide、POST /api/jobs/unhide、
// GET /api/jobs/:id/events（SSE）、GET /api/jobs/:id/logs（旧 SSE 代理）、GET /api/jobs/:id/log-view（有界 SSE 代理）
//
// 跟 /v1/builds 的核心区别：这里是 admin 视角，**不做 project 归属过滤**——任何一个已登录的
// 管理会话能看到/操作任何 job（readonly 会话仍然只能看，写操作被 requireAdmin() 挡在门外）。

import { and, desc, eq, isNotNull, isNull, sql } from 'drizzle-orm'
import { zValidator } from '@hono/zod-validator'
import { Hono } from 'hono'
import { streamSSE } from 'hono/streaming'
import { z } from 'zod'
import { JOB_STATUSES, type JobStatus } from '../core/model/types.ts'
import { loadModelSlice, persistTransition } from '../db/model-bridge.ts'
import { jobs as jobsTable, runners as runnersTable, workspaces as workspacesTable } from '../db/schema.ts'
import type { AppDeps } from '../deps.ts'
import { hideJobs, listArtifactPulls, unhideJobs } from '../../schema/api.ts'
import { buildSnapshotJson } from '../lib/build-snapshot.ts'
import { listPullObservations } from '../lib/pull-observations.ts'
import { LIST_JOBS_DEFAULT_PAGE_SIZE, LIST_JOBS_MAX_PAGE_SIZE, SSE_KEEPALIVE_MS } from '../lib/constants.ts'
import type { JobEventBus } from '../lib/job-event-bus.ts'
import { ApiError, invalidBody } from '../lib/errors.ts'
import type { ParsedHttpResponse } from '../lib/http-response-parser.ts'
import { performCancel, performForceRelease } from '../lib/job-actions.ts'
import { performJobHide, performJobUnhide } from '../lib/job-hide.ts'
import { jobRowToSummary } from '../lib/job-summary.ts'
import { now } from '../lib/time.ts'
import { newRequestId } from '../lib/id.ts'
import { requireAdmin, sessionAuth, type SessionVariables } from '../middleware/session-auth.ts'
import { classifyLogsAbsence, fetchLogsViaTunnel, LOGS_GONE_MESSAGE, NEVER_RAN_MESSAGE, proxyRunnerRawDownload, readParsedBodyText } from '../lib/log-proxy.ts'
import { TunnelRequestFailedError, TunnelUnavailableError } from '../lib/tunnel-registry.ts'
import { requestId as requestIdSchema } from '../../schema/network.ts'
import {
  LOG_VIEW_MAX_BYTES,
  LOG_VIEW_MAX_CURSOR_BYTES,
  LOG_VIEW_MAX_LINES,
  LOG_VIEW_MAX_MESSAGE_BYTES,
  logViewQuery,
  utf8ByteLength,
  type LogViewUnavailableReason,
} from '../../schema/log-view.ts'

/** `?page=`/`?pageSize=` 的宽松解析——跟 routes/builds.ts 的 `resolveLimit` 同一个风格
 *（非法输入回退默认值 + warn 日志，不是 400），因为 listApiJobs 同样没有 `req` schema
 * （schema/api.ts 只定了 `res`），查询参数没有协议层约束。 */
function resolvePage(raw: string | undefined): number {
  if (raw === undefined) return 1
  const parsed = Number(raw)
  if (!Number.isInteger(parsed) || parsed <= 0) {
    console.warn(`[manager] GET /api/jobs 收到非法 page=${JSON.stringify(raw)}，回退默认值 1`)
    return 1
  }
  return parsed
}

function resolvePageSize(raw: string | undefined): number {
  if (raw === undefined) return LIST_JOBS_DEFAULT_PAGE_SIZE
  const parsed = Number(raw)
  if (!Number.isInteger(parsed) || parsed <= 0) {
    console.warn(`[manager] GET /api/jobs 收到非法 pageSize=${JSON.stringify(raw)}，回退默认值 ${LIST_JOBS_DEFAULT_PAGE_SIZE}`)
    return LIST_JOBS_DEFAULT_PAGE_SIZE
  }
  return Math.min(parsed, LIST_JOBS_MAX_PAGE_SIZE)
}

function resolveStatus(raw: string | undefined): JobStatus | undefined {
  if (raw === undefined) return undefined
  if ((JOB_STATUSES as readonly string[]).includes(raw)) return raw as JobStatus
  console.warn(`[manager] GET /api/jobs 收到非法 status=${JSON.stringify(raw)}，忽略这个筛选条件`)
  return undefined
}

/** `?includeHidden=` 的宽松解析——跟上面几个同一个风格（非法值回退默认值 + warn，不是 400），
 * 因为 listApiJobs 只有 `res` 契约、查询参数没有协议层约束（见文件头那段说明）。
 *
 * 🔴 **只有字面 `true` 才算打开，别的任何值（含 `1`/`yes`/拼错的 `ture`）都落到 `false`**。
 * 这个方向的默认值是刻意的：`includeHidden` 打开意味着"把合成测试构建又放回列表里"，
 * 拼错时宁可少看见几条也不要静默地把污染放回来。⚠️ 但代价是"拼错了不报错"——所以每次
 * 回退都打一行 warn（`grep includeHidden` 能看到到底发生过没有）。 */
function resolveIncludeHidden(raw: string | undefined): boolean {
  if (raw === undefined || raw === 'false') return false
  if (raw === 'true') return true
  console.warn(`[manager] GET /api/jobs 收到非法 includeHidden=${JSON.stringify(raw)}，按默认值 false 处理（被隐藏的 job 仍然不显示）`)
  return false
}

/** 新 log-view 端点的 query 是窄合同：Web 只能选择是否 follow 和历史游标，预算由 manager
 * 固定注入。未知参数、重复参数和超长游标都拒绝，避免一个看似无害的 query 被静默忽略后
 * 变成未受限的 runner 请求。现有 `/logs` 的宽松 query 语义不外溢到这个新端点。 */
function boundedLogViewMessage(message: string): string {
  const bytes = new TextEncoder().encode(message)
  if (bytes.byteLength <= LOG_VIEW_MAX_MESSAGE_BYTES) return message
  // 不能直接 decode 截断字节：若切在中文续字节中间，replacement character 可能让结果
  // 反而超过上限。fatal decoder 从上限向前退到完整 UTF-8 边界，保证输出重新编码后仍有界。
  const decoder = new TextDecoder('utf-8', { fatal: true })
  for (let end = LOG_VIEW_MAX_MESSAGE_BYTES; end >= 0; end -= 1) {
    try {
      return decoder.decode(bytes.subarray(0, end))
    } catch {
      // 只会在边界切入多字节字符时发生，继续退一个字节。
    }
  }
  return ''
}

function resolveLogViewQuery(rawUrl: string) {
  const params = new URL(rawUrl).searchParams
  const allowed = new Set(['follow', 'before'])
  for (const key of params.keys()) {
    if (!allowed.has(key)) {
      throw new ApiError('INVALID_BODY', `log-view 不支持查询参数 ${JSON.stringify(key)}`)
    }
  }
  for (const key of ['follow', 'before']) {
    if (params.getAll(key).length > 1) {
      throw new ApiError('INVALID_BODY', `log-view 查询参数 ${key} 不能重复`)
    }
  }
  const parsed = logViewQuery.safeParse({
    follow: params.get('follow') ?? undefined,
    before: params.get('before') ?? undefined,
    limitLines: LOG_VIEW_MAX_LINES,
    maxBytes: LOG_VIEW_MAX_BYTES,
  })
  if (!parsed.success) {
    throw new ApiError('INVALID_BODY', `log-view 查询参数非法: ${parsed.error.message}`)
  }
  return parsed.data
}

function waitForJobEventOrTimeout(
  bus: JobEventBus,
  jobId: string,
  timeoutMs: number,
  signal: AbortSignal,
): Promise<void> {
  if (signal.aborted) return Promise.resolve()
  return new Promise<void>((resolve) => {
    let settled = false
    const finish = () => {
      if (settled) return
      settled = true
      clearTimeout(timer)
      unsubscribe()
      signal.removeEventListener('abort', finish)
      resolve()
    }
    const unsubscribe = bus.subscribe(jobId, finish)
    const timer = setTimeout(finish, timeoutMs)
    signal.addEventListener('abort', finish, { once: true })
  })
}

export function apiJobsRoute(deps: AppDeps) {
  const { db, config } = deps
  const app = new Hono<{ Variables: SessionVariables }>()

  app.get('/', sessionAuth(db, config), (c) => {
    const status = resolveStatus(c.req.query('status'))
    const projectId = c.req.query('projectId')
    const project = c.req.query('project')
    // `clientEndpointId`——管理页「机器」下拉的筛选条件（web/src/pages/jobs.tsx 的
    // `clientEndpointId` state）。**这个分支是补上的，不是一直都有**：前端从一开始就把它拼进
    // 了 querystring，后端却从来没读，于是「选了某台机器」跟「全部机器」返回完全一样的结果，
    // 而且**不报错**——管理员会以为筛选生效了，实际看到的是全量。2026-08-26 e2e 实测发现。
    // 教训跟 #41/#54 那条是同一个：**一个被静默忽略的筛选条件，比一个报错的筛选条件危险得多**，
    // 因为它伪装成"筛选结果恰好就是这些"。前端不做防御性校验挡不住这类问题，唯一的解法是
    // 后端把契约补齐。值是完整的 64-hex endpointId（下拉 option 的 value 就是 `ep.endpointId`
    // 全量，只有显示时才 slice(0,8)），所以这里是精确相等，不是前缀匹配。
    const clientEndpointId = c.req.query('clientEndpointId')
    const page = resolvePage(c.req.query('page'))
    const pageSize = resolvePageSize(c.req.query('pageSize'))
    const includeHidden = resolveIncludeHidden(c.req.query('includeHidden'))

    const conditions = [
      status ? eq(jobsTable.status, status) : undefined,
      projectId ? eq(jobsTable.projectId, projectId) : undefined,
      project ? eq(jobsTable.project, project) : undefined,
      clientEndpointId ? eq(jobsTable.clientEndpointId, clientEndpointId) : undefined,
      // 🔴 **过滤点之一**（另外两处在 `api-dashboard.ts` 的统计与 `api-projects.ts` 的工程维度
      // 构建计数，一共三处，见 docs/design/38 §5.4）：
      // 默认把被隐藏的 job 排除在列表之外——管理页的「机器」下拉用的就是这个 query
      // （web/src/pages/jobs.tsx），所以这一处同时解决"列表里混着合成构建"与"下拉里挂着
      // 那台测试机"两个问题。`?includeHidden=true` 是留出来的逃生口（排障时要能看见它们，
      // 而"用 API 操作"正是不做管理界面那份需求（38 号 §5.5）里保留的入口）。
      // ⚠️ 调度层**绝不**加这个过滤：`db/model-bridge.ts` 的四个装载器 / `lib/queue.ts` /
      // `lib/heartbeat.ts` 必须照常看见全部 job。⚠️ 但**别写成"否则被隐藏那台机器上的测试构建
      // 自己就跑不了了"——那条路径不存在**（2026-09-16 审查 F8，`busyWithProject` /
      // `findActiveJob` 只看非终态）；真实后果是「**落哪台机器变了**」，见 `db/schema.ts` 的
      // `hiddenAt` 列注释（那里是这条理由的单一出处，别在四处各写一版）。
      includeHidden ? undefined : isNull(jobsTable.hiddenAt),
    ].filter((cond) => cond !== undefined)
    const where = conditions.length > 0 ? and(...conditions) : undefined

    const totalRow = db.select({ n: sql<number>`count(*)` }).from(jobsTable).where(where).get()
    const total = totalRow?.n ?? 0

    const rows = db
      .select()
      .from(jobsTable)
      .where(where)
      .orderBy(desc(jobsTable.createdAt), desc(jobsTable.id))
      .limit(pageSize)
      .offset((page - 1) * pageSize)
      .all()

    return c.json({ items: rows.map(jobRowToSummary), total })
  })

  // ─────────── 隐藏 / 恢复合成测试构建（docs/design/38 §5.2）───────────
  //
  // 这两条是**纯展示层**操作：不删行、不影响调度——被隐藏的 job 照常能被 `forge pull`、
  // 详情页照常打得开（`GET /:id` **刻意不过滤** hidden，见 38 号 §5.4）。实现见
  // `lib/job-hide.ts`；三个计数各自的含义写在它的响应契约里（`schema/api.ts` 的 jobHideResult）。
  //
  // 「至少要有一个条件」被拦两次：这里的 zod `.refine`（→ 400 INVALID_BODY）与
  // `lib/job-hide.ts` 里 `criteriaWhere()` 的 throw。**刻意重复**——那个函数会被脚本直接调用。
  app.post('/hide', sessionAuth(db, config), requireAdmin(), zValidator('json', hideJobs.req, invalidBody), (c) => {
    const body = c.req.valid('json')
    const result = performJobHide(db, body, now())
    return c.json(result satisfies z.infer<typeof hideJobs.res>)
  })

  app.post('/unhide', sessionAuth(db, config), requireAdmin(), zValidator('json', unhideJobs.req, invalidBody), (c) => {
    const body = c.req.valid('json')
    const result = performJobUnhide(db, body)
    return c.json(result satisfies z.infer<typeof unhideJobs.res>)
  })

  // 轻量筛选元数据端点：替代 Web Jobs 页首屏并发拉取 pageSize=100 全量摘要 + 全量 workspaces + 全量 runners N+1。
  // 必须注册在 `/:id` 之前以免被当作 jobId 解析。
  app.get('/filter-options', sessionAuth(db, config), (c) => {
    const projectRows = db.selectDistinct({ project: workspacesTable.project }).from(workspacesTable).all()
    const projects = projectRows.map((r) => r.project).sort()

    // 最近 100 条可见构建里的去重客户端 endpoint（沿用原下拉“最近 100 条出现过的机器”语义但仅取 2 个窄列）。
    const recentEndpoints = db
      .select({
        clientEndpointId: jobsTable.clientEndpointId,
        submittedByHostname: jobsTable.submittedByHostname,
      })
      .from(jobsTable)
      .where(and(isNull(jobsTable.hiddenAt), isNotNull(jobsTable.clientEndpointId)))
      .orderBy(desc(jobsTable.createdAt), desc(jobsTable.id))
      .limit(100)
      .all()

    const endpointMap = new Map<string, string | null>()
    for (const row of recentEndpoints) {
      if (row.clientEndpointId && !endpointMap.has(row.clientEndpointId)) {
        endpointMap.set(row.clientEndpointId, row.submittedByHostname)
      }
    }
    const endpoints = [...endpointMap.entries()]
      .sort((a, b) => a[0].localeCompare(b[0]))
      .map(([id, hostname]) => ({ id, hostname }))

    const runnerRows = db
      .select({ id: runnersTable.id, name: runnersTable.name })
      .from(runnersTable)
      .orderBy(runnersTable.name)
      .all()

    return c.json({ projects, endpoints, runners: runnerRows })
  })

  app.get('/:id', sessionAuth(db, config), (c) => {
    const jobId = c.req.param('id')
    const t = now()

    // 不做归属过滤——admin 视角能看任何 job，唯一的边界是"存在与否"。
    const before = loadModelSlice(db, { kind: 'byJobId', jobId }, t, deps.telemetrySampleStore)
    if (!before.jobs.get(jobId)) throw new ApiError('JOB_NOT_FOUND')

    // 惰性过期同 GET /v1/builds/{id}（routes/builds.ts 同一段注释）：这也是一条"观察状态
    // 的路径"，必须先跑一遍 AdvanceTime，否则读到的可能是过期未落库的旧状态。
    const result = deps.reduce(before, { type: 'AdvanceTime', to: t })
    persistTransition(db, before, result)

    const row = db.select().from(jobsTable).where(eq(jobsTable.id, jobId)).get()
    if (!row) throw new Error(`GET /api/jobs/${jobId}：存在性校验通过后查不到这一行了（不应该发生）`)

    // 【已定，不可动】BuildSnapshot 经 /api 返回时不带 jobSecret（docs/manager/02 第三组）——
    // includeJobSecret 不传即默认 false。
    return c.json(buildSnapshotJson(db, row))
  })

  // GET /api/jobs/:id/artifact-pulls —— 产物拉取观测列表（design/20 §6.1）。admin 视角，
  // 不做归属过滤；按 session receivedAt 倒序游标分页，返回分组结构（session + items），
  // 不让 Web 自己从扁平行猜部分成功。
  app.get('/:id/artifact-pulls', sessionAuth(db, config), (c) => {
    const jobId = c.req.param('id')
    const exists = db.select({ id: jobsTable.id }).from(jobsTable).where(eq(jobsTable.id, jobId)).get()
    if (!exists) throw new ApiError('JOB_NOT_FOUND')

    const cursor = c.req.query('cursor')
    const pageSize = Math.min(resolvePageSize(c.req.query('pageSize')), LIST_JOBS_MAX_PAGE_SIZE)
    const result = listPullObservations(db, jobId, cursor, pageSize)
    return c.json(result satisfies z.infer<typeof listArtifactPulls.res>)
  })

  app.delete('/:id', sessionAuth(db, config), requireAdmin(), (c) => {
    const jobId = c.req.param('id')
    const before = loadModelSlice(db, { kind: 'byJobId', jobId }, now(), deps.telemetrySampleStore)
    if (!before.jobs.get(jobId)) throw new ApiError('JOB_NOT_FOUND')

    // 取消发起方（迁移 0017）。`name ?? kind` 照抄 routes/api-relays.ts 的 `operator` 写法
    // （§67：已经做对的那一处就是参照实现，不发明第二种）——sessionAuth 在没有 name 的
    // 会话上会放 `name: null`，那时退回 kind 至少还能说清"是管理页来的"。
    // ⚠️ 当前只有一个管理账号 ⇒ 这一侧的 id 很可能是常量；**入口维（admin-session）才是
    // 这里真正的区分度**，不要因为 id 不区分就以为记了个寂寞。
    const operator = c.get('session').name ?? c.get('session').kind
    const result = performCancel(deps, jobId, { kind: 'admin-session', id: operator })
    return c.json({ ...result, jobId })
  })

  app.post('/:id/force-release', sessionAuth(db, config), requireAdmin(), (c) => {
    const jobId = c.req.param('id')
    const before = loadModelSlice(db, { kind: 'byJobId', jobId }, now(), deps.telemetrySampleStore)
    if (!before.jobs.get(jobId)) throw new ApiError('JOB_NOT_FOUND')

    // 强制释放同样落 canceled ⇒ 同样要记发起方。少记它的话，force-release 出来的 job 会是
    // 「canceled 但 canceledBy 为 NULL」，跟改动之前的历史行同形（§㉟）。
    const forceOperator = c.get('session').name ?? c.get('session').kind
    const result = performForceRelease(deps, jobId, { kind: 'admin-session', id: forceOperator })
    return c.json(result)
  })

  // GET /api/jobs/:id/events（SSE）—— 改用进程内 JobEventBus 事件驱动唤醒，
  // 彻底消除原 1Hz 空转轮询 DB；仅在首帧、租约到期边界或 15s keepalive 时查库/推进。
  app.get('/:id/events', sessionAuth(db, config), async (c) => {
    const jobId = c.req.param('id')
    const exists = db.select({ id: jobsTable.id }).from(jobsTable).where(eq(jobsTable.id, jobId)).get()
    if (!exists) throw new ApiError('JOB_NOT_FOUND')

    const reqSignal = c.req.raw.signal
    return streamSSE(c, async (stream) => {
      let lastSnapshot: ReturnType<typeof buildSnapshotJson> | null = null
      let lastKeepaliveAt = now()

      while (!stream.closed && !stream.aborted && !reqSignal.aborted) {
        const t = now()
        const before = loadModelSlice(db, { kind: 'byJobId', jobId }, t, deps.telemetrySampleStore)
        if (before.jobs.get(jobId)) {
          // 惰性过期：SSE 建连/唤醒时按需推进 AdvanceTime（design/03 不变量 3）。
          const result = deps.reduce(before, { type: 'AdvanceTime', to: t })
          persistTransition(db, before, result)
        }

        const row = db.select().from(jobsTable).where(eq(jobsTable.id, jobId)).get()
        if (!row) break

        const snapshot = buildSnapshotJson(db, row)

        if (lastSnapshot === null) {
          await stream.writeSSE({ event: 'snapshot', data: JSON.stringify(snapshot) })
        } else {
          if (snapshot.status !== lastSnapshot.status) {
            await stream.writeSSE({
              event: 'status',
              data: JSON.stringify({ jobId, status: snapshot.status, at: t, errorCode: snapshot.errorCode }),
            })
          }
          if (
            snapshot.workspaceQueuePosition !== lastSnapshot.workspaceQueuePosition ||
            snapshot.runnerQueuePosition !== lastSnapshot.runnerQueuePosition
          ) {
            await stream.writeSSE({
              event: 'queue',
              data: JSON.stringify({
                jobId,
                workspaceQueuePosition: snapshot.workspaceQueuePosition,
                runnerQueuePosition: snapshot.runnerQueuePosition,
                etaSeconds: snapshot.etaSeconds,
              }),
            })
          }
          if (snapshot.uncertainSince !== null && lastSnapshot.uncertainSince === null) {
            await stream.writeSSE({ event: 'uncertain', data: JSON.stringify({ jobId, uncertainSince: snapshot.uncertainSince }) })
          }
        }
        lastSnapshot = snapshot

        if (['succeeded', 'failed', 'expired', 'canceled'].includes(snapshot.status)) {
          await stream.writeSSE({ event: 'done', data: JSON.stringify({ jobId, status: snapshot.status, errorCode: snapshot.errorCode }) })
          break
        }

        if (t - lastKeepaliveAt >= SSE_KEEPALIVE_MS) {
          await stream.write(': ping\n\n')
          lastKeepaliveAt = t
        }

        // 计算下次唤醒上限：leased/syncing 精确对齐到租约到期点，其余最长等 SSE_KEEPALIVE_MS 发心跳。
        let waitMs = SSE_KEEPALIVE_MS
        if ((row.status === 'leased' || row.status === 'syncing') && row.leaseExpiresAt !== null) {
          waitMs = Math.min(SSE_KEEPALIVE_MS, Math.max(50, row.leaseExpiresAt - t + 50))
        }
        await waitForJobEventOrTimeout(deps.jobEventBus, jobId, waitMs, reqSignal)
      }
    })
  })

  // GET /api/jobs/:id/logs（SSE，日志代理）—— docs/manager/02「日志代理」：manager 从 runner
  // 拉日志流转发，纯转发不落盘，浏览器不直连 runner（跨源 + 不把 jobSecret 交给浏览器 JS）。
  //
  // runner 侧 `GET /v1/jobs/:id/logs`（docs/runner/02「日志」节，`crates/forge-runner/src/
  // api/logs.rs`）——事件命名（`log`/`done`）、seq 语义（1 起行号）、`Last-Event-ID` 续传
  // 语义与这里/`schema/events.ts` 完全一致，逐字节透传即可，不需要在这一层重新解析/改写
  // 事件内容。header 名沿用 runner 现有 artifact 下载端点的约定（`X-Forge-Job-Secret`），
  // 保持两处一致。`?raw=1`（05 篇"下载日志"按钮的上游）单独一个非 SSE 分支，见下方。
  //
  // 【runner↔manager 反向隧道（#54），本节改动的核心】以前这里直接 `fetch(runner.httpUrl)`
  // ——`runner.httpUrl` 注册时填的是 runner 自己认为"别人应该怎么连我"的地址，manager 那台
  // 机器不一定真的连得到（#51 的真实症状：`runner-linux-1`/`runner-linux-2` 注册的是
  // `http://127.0.0.1:7979`，manager 那边这就是它自己的 localhost，永远连不上）。现在
  // **优先走隧道**（`fetchLogsViaTunnel`，manager 借道 runner 自己已经建立的出站连接反向
  // 访问它），隧道不存在时 **fallback 到原来的直连**——不是删掉旧逻辑，是保留成"过渡期
  // 兼容路径"：三台生产 runner 逐台升级到支持隧道的版本期间，还没升级的那些继续用直连，
  // 行为跟改动前完全一样，哪台升级完哪台立刻切到隧道，不需要三台同时切换（#54 设计里的
  // 灰度要求）。
  //
  // 失败语义特意分两种、不是合并成一种（#54 的核心要求，呼应 #41 的教训——不要把"连不上"
  // 静默退化成一个看起来像"没有日志"的结果）：
  //   - `tunnelUnavailable`：runner 没有活跃隧道**且**直连 fallback 也失败——runner 大概率
  //     真的离线，前端应该渲染成"等它上线"，不是一直转圈的"等待日志…"。
  //   - `tunnelRequestFailed`：隧道是通的（或者直连本身是通的），但这次具体请求失败了——
  //     前端应该渲染成"这次请求失败，考虑重试/报障"，跟上面那种传达的信息完全不同。
  app.get('/:id/logs', sessionAuth(db, config), async (c) => {
    const jobId = c.req.param('id')
    const row = db.select().from(jobsTable).where(eq(jobsTable.id, jobId)).get()
    if (!row) throw new ApiError('JOB_NOT_FOUND')
    if (!row.runnerId) throw new ApiError('JOB_NOT_FOUND', '这个 job 还没有分配 runner，没有日志可看')
    const runner = db.select().from(runnersTable).where(eq(runnersTable.id, row.runnerId)).get()
    if (!runner) throw new Error(`GET /api/jobs/${jobId}/logs：runnerId=${row.runnerId} 但 runners 表查不到`)

    // `?raw=1`：非 SSE，整文件下载代理（05 篇"下载"按钮的上游，runner 侧
    // `crates/forge-runner/src/api/logs.rs` 已经实现这个查询参数）。跟下面的 SSE 分支共用
    // 同一套归属/存在性校验，唯一区别是不建 SSE 流，直接把 runner 的响应体透传回去——
    // 同样不落盘（不在 manager 进程内缓冲整份日志），流式转发。
    if (c.req.query('raw') !== undefined) {
      // 非 SSE 的 raw 下载代理——隧道优先、直连兜底，成功返回 text/plain 流式 Response，
      // 失败抛对应 ApiError。这份隧道/兜底/响应转换逻辑已经从本文件抽到
      // `lib/log-proxy.ts` 的 `proxyRunnerRawDownload`，跟新端点 `/v1/builds/:id/logs`
      // （projectAuth，`forge logs` CLI）共用，不各复制一份容易分叉的判断。
      // `job` 传入 status+startedAt，让三支判定（log-proxy.ts classifyLogsAbsence）在
      // raw 这条路径上跟下面 SSE 分支出同一套结论（§㉞）。
      return proxyRunnerRawDownload(
        deps,
        { id: runner.id, httpUrl: runner.httpUrl },
        jobId,
        `/v1/jobs/${jobId}/logs?raw=1`,
        { 'X-Forge-Job-Secret': row.jobSecret },
        { status: row.status, startedAt: row.startedAt },
      )
    }

    const lastEventId = c.req.header('last-event-id')
    const sseHeaders = { 'X-Forge-Job-Secret': row.jobSecret, ...(lastEventId ? { 'Last-Event-ID': lastEventId } : {}) }

    return streamSSE(c, async (stream) => {
      const writeTunnelUnavailable = (message: string) => stream.writeSSE({ event: 'tunnelUnavailable', data: JSON.stringify({ jobId, runnerId: runner.id, message }) })
      const writeTunnelRequestFailed = (message: string) => stream.writeSSE({ event: 'tunnelRequestFailed', data: JSON.stringify({ jobId, runnerId: runner.id, message }) })
      // 【2026-08-26 补】404 单独一个事件，不能并进 tunnelRequestFailed。
      // runner 对「这个 job 在我这儿没有可翻查的日志」回 404 —— 这是**终态**，重试一万次
      // 也不会变。而 tunnelRequestFailed 的语义是「这次请求出了问题，可以重试」，前端据此
      // 给的提示就是"可以重试"。两者混在一起 = **让管理员去重试一件永远不会成功的事**。
      // `?raw=1` 那条分支（lib/log-proxy.ts）一直是分开的、翻译成专门的错误码，只有 SSE
      // 这条漏了 —— 2026-08-26 e2e 实测撞见：一条 expired job 的 raw 下载回 404，而 SSE 这边
      // 把它渲染成了「runner 可达，但这次日志请求失败」，**同一件事两条路给出两种诊断**。
      //
      // 【2026-08-28 再补：404 本身有歧义，logsGone 只该留三分之一】只看 runner 返不返
      // 404 判 logsGone，会把「还没开始执行」（waiting/leased/syncing/ready/queued/assigned，
      // runner 上从来没有过日志文件，404 是预期正常态）和「开始执行前就终态」也写成
      // 「日志已经不在了——重试没有用」。生产实测：syncing 中的 job 被渲染成红框"日志没了"。
      // 现在在发起 runner 请求**之前**先用 manager 自己记的 startedAt 做判定
      // （lib/log-proxy.ts classifyLogsAbsence，与 raw 下载路径共用同一实现）：
      //   - 还没开始执行（非终态）→ `notStartedYet`（前端不闭流，随状态推进自愈）
      //   - 开始执行前就终态 → **问 runner**：有日志就转发（pre-container 失败的 job
      //     自 08-27 起也有日志——探针/镜像拉取失败会写 job 日志，QA 实测 614 字节探针
      //     错误日志被说成"从头到尾没有产生过日志"，就是这个前提没跟上）；回 404 才是
      //     `neverRan`（终态：重试也不会有，需要就重新提交）
      //   - 真的跑过、runner 回 404 → `logsGone`（终态，文案不变）
      const writeLogsGone = (message: string) => stream.writeSSE({ event: 'logsGone', data: JSON.stringify({ jobId, runnerId: runner.id, message }) })
      const writeNeverRan = (message: string) => stream.writeSSE({ event: 'neverRan', data: JSON.stringify({ jobId, runnerId: runner.id, status: row.status, message }) })
      // runner 回 404 之后才调用的翻译：按 startedAt 选事件（与 raw 下载路径的
      // logsGoneApiErrorAfterRunner404 同一判据，§㉞ 两条路径结论一致）。
      const writeAbsenceAfterRunner404 = () => (row.startedAt === null ? writeNeverRan(NEVER_RAN_MESSAGE) : writeLogsGone(LOGS_GONE_MESSAGE))

      // notStartedYet 从 manager 自己的记录就能定论，不去问 runner——顺带避免"job 还没
      // 开始 + runner 离线"时把 tunnelUnavailable（"等它上线后即可翻查"，对这个 job 是
      // 误导）顶在最前面。终态 + startedAt 为 null **不**短路（见上），要去问 runner。
      const absence = classifyLogsAbsence(row)
      if (absence) {
        await stream.writeSSE({
          event: absence.kind,
          data: JSON.stringify({ jobId, runnerId: runner.id, status: absence.status, message: absence.message }),
        })
        // notStartedYet 发完就闭流（这条响应里没有别的内容可发了）；浏览器 EventSource
        // 会自动重连，重连后按推进后的状态重新分类——job 一旦开始跑，下一次重连就直接
        // 进入真正的日志转发。前端收到 notStartedYet 也不会把流当终态关掉（见
        // web/src/lib/use-job-events.ts），所以这个"自愈"不需要用户刷新。
        return
      }

      let parsed: ParsedHttpResponse
      try {
        parsed = await fetchLogsViaTunnel(deps, runner.id, runner.httpUrl, `/v1/jobs/${jobId}/logs`, sseHeaders)
      } catch (err) {
        if (err instanceof TunnelRequestFailedError) {
          await writeTunnelRequestFailed(err.message)
          return
        }
        if (!(err instanceof TunnelUnavailableError)) {
          await writeTunnelRequestFailed(err instanceof Error ? err.message : String(err))
          return
        }
        // fallback：没有隧道，退回直连（过渡期兼容路径，见本端点文件头注释）。
        console.warn(`[manager] runner ${runner.id} 没有活跃隧道，日志 SSE fallback 到直连 ${runner.httpUrl}（三台生产 runner 都升级到支持隧道之后，这条日志应该再也不会出现——留意它确认可以安全删掉 fallback 分支）`)
        let upstream: Response
        try {
          const url = new URL(`${runner.httpUrl}/v1/jobs/${jobId}/logs`)
          upstream = await fetch(url, { headers: sseHeaders })
        } catch (fallbackErr) {
          // 【#54 要堵的那个口子】以前这里 fallback 失败只发一个浏览器 EventSource 会
          // 直接吞掉的 `: warning ...` 注释帧——灰度期间只要 fallback 也失败，用户看到的
          // 还是那个永远转圈的"等待日志…"，等于这次改动白做。现在跟"隧道压根不存在"走
          // 同一套具名事件语义，不能有第二条"看起来像没有隧道、但其实是走了 fallback 才
          // 失败"的隐藏路径。
          await writeTunnelUnavailable(`没有活跃隧道，直连也失败: ${fallbackErr instanceof Error ? fallbackErr.message : String(fallbackErr)}`)
          return
        }
        if (upstream.status === 404) {
          // 跟隧道分支同一个"404 → 按 startedAt 翻译"，不因为走了直连就把「日志没了」
          // 说成「请求失败」。startedAt 为 null 时是 neverRan（runner 亲自确认没日志），
          // 非 null 时是 logsGone——见上方三支判定注释。
          await writeAbsenceAfterRunner404()
          return
        }
        if (!upstream.ok || !upstream.body) {
          await writeTunnelRequestFailed(`runner 直连响应异常（status=${upstream.status}）`)
          return
        }
        await stream.pipe(upstream.body)
        return
      }

      if (parsed.statusCode === 404) {
        // 前置分类（上方 classifyLogsAbsence）只拦「还没开始执行」——终态 + startedAt
        // 为 null 的 job 也走到这里（pre-container 失败可能有日志），404 的含义按
        // startedAt 翻译：null ⇒ neverRan，非 null ⇒ logsGone。
        await writeAbsenceAfterRunner404()
        return
      }
      if (parsed.statusCode < 200 || parsed.statusCode >= 300) {
        await writeTunnelRequestFailed(`runner 拒绝了日志请求（status=${parsed.statusCode}）`)
        return
      }

      // 纯转发，不解析、不落盘（docs/manager/02「代理是纯转发不落盘」）——`parsed.body`
      // 已经是 `parseHttpResponse` 拆出来的 text/event-stream 内容字节，逐块写出去即可，
      // 不需要在这里重新拼 event/data 帧（`stream.write` 写的是原始字节，不是
      // `stream.writeSSE` 那种会再包一层 event 帧的调用，两者不能混用）。
      for await (const chunk of parsed.body) {
        await stream.write(chunk)
      }
    })
  })

  // GET /api/jobs/:id/log-view —— Web 日志按需浏览代理。它是独立能力，不改变上面的旧
  // `/logs` SSE 默认全文语义：历史按有界窗口读取，follow 在同一条 SSE 内先快照后实时，
  // manager 不落盘也不重新 JSON 化成功事件。预算由 manager 固定注入，Web 不能把它扩大。
  //
  // 旧 runner 的确定未实现响应（axum 默认 404/405 空 body + 无 Content-Type 指纹）转成 `unavailable:upgrade_required`；绝不退回
  // `/logs` 的全量 SSE，因为那会把旧的无界读取重新伪装成新接口成功。没有隧道时也只报
  // `runner_unreachable`，新端点不走旧直连 fallback。
  app.get('/:id/log-view', sessionAuth(db, config), async (c) => {
    const jobId = c.req.param('id')
    const query = resolveLogViewQuery(c.req.url)
    const lastEventId = c.req.header('last-event-id')
    if (lastEventId !== undefined && query.follow === '0') {
      throw new ApiError('INVALID_BODY', 'follow=0 不接受 Last-Event-ID；需要续传时必须使用 follow=1')
    }
    if (lastEventId !== undefined && utf8ByteLength(lastEventId) > LOG_VIEW_MAX_CURSOR_BYTES) {
      throw new ApiError('INVALID_BODY', `Last-Event-ID 超过 ${LOG_VIEW_MAX_CURSOR_BYTES} bytes 上限`)
    }
    const row = db.select().from(jobsTable).where(eq(jobsTable.id, jobId)).get()
    if (!row) throw new ApiError('JOB_NOT_FOUND')
    if (!row.runnerId) throw new ApiError('JOB_NOT_FOUND', '这个 job 还没有分配 runner，没有可按需浏览的日志')
    const runner = db.select().from(runnersTable).where(eq(runnersTable.id, row.runnerId)).get()
    if (!runner) throw new Error(`GET /api/jobs/${jobId}/log-view：runnerId=${row.runnerId} 但 runners 表查不到`)

    const requestSignal = c.req.raw.signal
    const inboundRequestId = c.req.header('x-forge-request-id')
    const requestId =
      inboundRequestId !== undefined &&
      utf8ByteLength(inboundRequestId) <= 128 &&
      requestIdSchema.safeParse(inboundRequestId).success
        ? inboundRequestId
        : newRequestId()
    c.header('X-Forge-Request-Id', requestId)
    const pathQuery = new URLSearchParams({
      follow: query.follow,
      limitLines: String(LOG_VIEW_MAX_LINES),
      maxBytes: String(LOG_VIEW_MAX_BYTES),
    })
    if (query.before !== undefined) pathQuery.set('before', query.before)
    const runnerPath = `/v1/jobs/${jobId}/log-view?${pathQuery.toString()}`
    const runnerHeaders = {
      Accept: 'text/event-stream',
      'X-Forge-Request-Id': requestId,
      'X-Forge-Job-Secret': row.jobSecret,
      ...(lastEventId === undefined ? {} : { 'Last-Event-ID': lastEventId }),
    }

    return streamSSE(c, async (stream) => {
      // Request.signal 能覆盖 Hono/Node 请求取消；stream.onAbort 额外覆盖写端在中间设备
      // 主动断开而 request signal 尚未传播的窗口。两个信号合流到同一个 controller，确保
      // tunnel registry 的 finally 发送 close、清理上游 stream。
      const proxyController = new AbortController()
      const abortProxy = () => proxyController.abort()
      stream.onAbort(abortProxy)
      if (requestSignal.aborted) proxyController.abort()
      else requestSignal.addEventListener('abort', abortProxy, { once: true })

      const writeUnavailable = async (
        reason: LogViewUnavailableReason,
        retryable: boolean,
        message: string,
      ) => {
        if (stream.closed || stream.aborted) return
        await stream.writeSSE({
          event: 'unavailable',
          data: JSON.stringify({ jobId, runnerId: runner.id, reason, retryable, message: boundedLogViewMessage(message) }),
        })
      }

      const absenceReason: Partial<Record<string, { reason: LogViewUnavailableReason; retryable: boolean }>> = {
        LOGS_NOT_STARTED: { reason: 'not_started', retryable: true },
        LOGS_NEVER_PRODUCED: { reason: 'never_produced', retryable: false },
        LOGS_GONE: { reason: 'gone', retryable: false },
      }
      const readRunnerError = async (response: ParsedHttpResponse) => {
        const bodyText = await readParsedBodyText(response)
        let code: string | undefined
        try {
          const body = JSON.parse(bodyText) as { code?: unknown }
          if (typeof body.code === 'string') code = body.code
        } catch {
          // 非 JSON body 不自动等同旧 runner；下面只接受 axum 默认未实现响应指纹。
        }
        const contentType = response.headers.get('content-type')?.split(';', 1)[0]?.trim().toLowerCase() ?? ''
        const allow = response.headers.get('allow') ?? ''
        return { bodyText, code, contentType, allow, mapped: code === undefined ? undefined : absenceReason[code] }
      }

      const isLegacyUnsupported = (status: number, contentType: string, bodyText: string, allow: string): boolean => {
        // axum 0.8 的 Router fallback 是空 body/无 Content-Type；MethodRouter 额外带
        // Allow: GET,HEAD。把 Allow 一并纳入指纹，避免代理伪造一个裸 405 被误判为旧 runner。
        if (status === 404 && contentType === '' && bodyText === '' && allow === '') return true
        if (status === 405 && contentType === '' && bodyText === '' && allow === 'GET,HEAD') return true
        // 501 不是当前 axum 默认 fallback；仅保留一个有明确文本指纹的显式旧实现兼容口。
        return status === 501 && contentType === 'text/plain' && bodyText.trim() === 'Not Implemented'
      }

      // 和旧日志代理相同的本地短路：非终态且还没开始执行时，不反复打 runner 请求；
      // 这条只是明确说"新视图暂时不可用"，不是伪造空快照。
      const absence = classifyLogsAbsence(row)
      if (absence) {
        await writeUnavailable('not_started', true, absence.message)
        return
      }

      let parsed: ParsedHttpResponse
      try {
        parsed = await fetchLogsViaTunnel(deps, runner.id, runner.httpUrl, runnerPath, runnerHeaders, proxyController.signal)
      } catch (err) {
        if (err instanceof Error && err.name === 'AbortError') return
        if (err instanceof TunnelUnavailableError) {
          await writeUnavailable('runner_unreachable', true, err.message)
          return
        }
        if (err instanceof TunnelRequestFailedError) {
          await writeUnavailable('request_failed', true, err.message)
          return
        }
        await writeUnavailable('request_failed', true, err instanceof Error ? err.message : String(err))
        return
      }

      if (parsed.statusCode === 404) {
        // 只有 404 承载新 runner 的 LOGS_* body code；无机器码时还必须匹配旧 axum Router
        // 的空 body + 无 Content-Type 指纹，HTML/JSON/其它未知代理响应都不能猜成升级。
        const { bodyText, contentType, allow, mapped } = await readRunnerError(parsed)
        if (mapped) {
          await writeUnavailable(mapped.reason, mapped.retryable, bodyText || 'runner 返回 log-view 404')
        } else if (isLegacyUnsupported(parsed.statusCode, contentType, bodyText, allow)) {
          await writeUnavailable('upgrade_required', false, `runner ${runner.id} 不支持 log-view，请升级 runner 后重试`)
        } else {
          await writeUnavailable('request_failed', true, `runner log-view 返回意外 404: ${bodyText || 'empty body'}`)
        }
        return
      }

      if (parsed.statusCode === 405 || parsed.statusCode === 501) {
        // Method Not Allowed / Not Implemented 只有在匹配旧 router 的确定指纹时才是升级；
        // 任意 HTML/JSON/空体都保留为 request_failed，不能把代理异常伪装成旧 runner。
        const { bodyText, contentType, allow } = await readRunnerError(parsed)
        if (isLegacyUnsupported(parsed.statusCode, contentType, bodyText, allow)) {
          await writeUnavailable('upgrade_required', false, `runner ${runner.id} 不支持 log-view，请升级 runner 后重试`)
        } else {
          await writeUnavailable('request_failed', true, `runner log-view 返回意外 ${parsed.statusCode}: ${bodyText || 'empty body'}`)
        }
        return
      }

      if (parsed.statusCode === 410) {
        const { bodyText, code, mapped } = await readRunnerError(parsed)
        await writeUnavailable(
          mapped?.reason ?? 'request_failed',
          mapped?.retryable ?? true,
          bodyText || `runner 返回 log-view 410（code=${code ?? 'unknown'}）`,
        )
        return
      }

      if (parsed.statusCode < 200 || parsed.statusCode >= 300) {
        const bodyText = await readParsedBodyText(parsed)
        await writeUnavailable('request_failed', true, bodyText || `runner 拒绝 log-view 请求（status=${parsed.statusCode}）`)
        return
      }

      const contentType = parsed.headers.get('content-type')?.toLowerCase() ?? ''
      if (!contentType.includes('text/event-stream')) {
        await parsed.body.return(undefined)
        await writeUnavailable('request_failed', true, 'runner 的 log-view 响应不是 text/event-stream')
        return
      }

      // 成功响应必须保持原始 SSE 帧，避免 manager 重新解析/重编码造成事件边界、UTF-8
      // 或未知未来事件丢失；客户端断开由 requestSignal 贯穿到 tunnel stream 清理。
      try {
        for await (const chunk of parsed.body) {
          if (stream.closed || stream.aborted) break
          await stream.write(chunk)
        }
      } catch (err) {
        if (!(err instanceof Error && err.name === 'AbortError')) throw err
      }
    })
  })

  // GET /api/jobs/:id/sync-files —— #52，用户直接提的需求："我希望可以显示每次 job 都
  // 修改了哪些文件……现在没有文件改动的显示，我不知道每个 job 是什么情况"。纯代理 runner
  // 侧 `GET /v1/jobs/:id/sync-files`（`crates/forge-runner/src/api/jobs.rs::get_sync_files`），
  // manager 这一层不存储任何同步文件数据、只转发一次性 JSON 响应，不是 SSE/流式。
  //
  // 走隧道（`fetchLogsViaTunnel`——名字带"Logs"是历史原因，函数体本身跟日志无关，是
  // #54 要求的"通过隧道代理一次 HTTP 请求"的通用实现，这里是它的第二个真实调用方），不
  // 直连 `runner.httpUrl`（#51：那个地址在 manager 视角下网络不一定可达）。
  //
  // 【不像 `/logs` 那样做直连 fallback】`GET /v1/jobs/:id/sync-files` 是这次（#52）才新增
  // 的 runner 端点，不存在"旧版本 runner 只支持直连"这回事——没有隧道就是真的连不上，没有
  // 一条"旧行为"可以退回去，`TunnelUnavailableError` 直接翻译成 `RUNNER_UNREACHABLE` 即可。
  //
  // 【错误码翻译，不原样透传 runner 的 JSON body】runner 侧 `SyncError` 用的是它自己的
  // 错误码空间（`SYNC_FILES_GONE`/`BAD_JOB_SECRET`……），不在这个文件顶部 `schema/errors.ts`
  // 治理的 `ErrorCode` 集合里——跟上面 `/logs` 的 `?raw=1` 分支同一个既有约定：manager 把
  // 代理失败翻译成自己空间里的码，不是把对端的原始错误码不加转换地灌进响应体。
  app.get('/:id/sync-files', sessionAuth(db, config), async (c) => {
    const jobId = c.req.param('id')
    const row = db.select().from(jobsTable).where(eq(jobsTable.id, jobId)).get()
    if (!row) throw new ApiError('JOB_NOT_FOUND')
    if (!row.runnerId) throw new ApiError('JOB_NOT_FOUND', '这个 job 还没有分配 runner，没有同步文件信息可看')
    const runner = db.select().from(runnersTable).where(eq(runnersTable.id, row.runnerId)).get()
    if (!runner) throw new Error(`GET /api/jobs/${jobId}/sync-files：runnerId=${row.runnerId} 但 runners 表查不到`)

    let upstream: ParsedHttpResponse
    try {
      upstream = await fetchLogsViaTunnel(deps, runner.id, runner.httpUrl, `/v1/jobs/${jobId}/sync-files`, {
        'X-Forge-Job-Secret': row.jobSecret,
      })
    } catch (err) {
      if (err instanceof TunnelUnavailableError) throw new ApiError('RUNNER_UNREACHABLE', err.message)
      if (err instanceof TunnelRequestFailedError) throw new ApiError('RUNNER_REQUEST_FAILED', err.message)
      throw err
    }

    const chunks: Buffer[] = []
    for await (const chunk of upstream.body) chunks.push(chunk)
    const bodyText = Buffer.concat(chunks).toString('utf8')

    if (upstream.statusCode === 404) {
      // runner 侧 `SYNC_FILES_GONE`：这个 job 从没走到 `reserve` 那一步，或者 job_id 本身
      // 不存在——对前端来说就是"这个 job 没有同步文件信息"，复用已有的 `JOB_NOT_FOUND`，
      // 不新开一个专门的码。
      throw new ApiError('JOB_NOT_FOUND', '该 job 没有同步文件信息（还没有走到 reserve 那一步，或 workspace 已被回收）')
    }
    if (upstream.statusCode !== 200) {
      // 包括理论上不该发生的 401 BAD_JOB_SECRET（secret 由 manager 自己持有，不应该对不上）
      // ——都是"代理这次请求本身失败了"，不是"确定没有这个资源"。
      throw new ApiError('RUNNER_REQUEST_FAILED', `runner 返回意外状态码 ${upstream.statusCode}: ${bodyText.slice(0, 200)}`)
    }

    let parsedBody: unknown
    try {
      parsedBody = JSON.parse(bodyText)
    } catch (err) {
      throw new ApiError('RUNNER_REQUEST_FAILED', `runner 响应不是合法 JSON: ${err instanceof Error ? err.message : String(err)}`)
    }
    return c.json(parsedBody)
  })

  return app
}
