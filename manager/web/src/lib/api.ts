// manager/web/src/lib/api.ts
//
// 薄封装：fetch(..., {credentials:'include'})（cookie 会话）+ 用 @schema 的 zod schema 校验响应
// （04 篇「与后端共享 schema」）。401 时跳 /login —— 但 whoami（GET /api/session）本身用于
// 判断"我是否已登录"，不能在它自己身上做自动跳转（否则未登录访问会先打一次死循环式的
// location.href），所以拆成 request()（会自动跳转）与 requestNoRedirect()（把 401 当成正常
// 返回值交给调用方处理）两条路径。

import { z } from 'zod'
import {
  createSession,
  dashboard,
  listApiJobs,
  buildSnapshot,
  listApiRunners,
  listApiRunnerTelemetry,
  loadAwareSchedulingSetting,
  listApiWorkspaces,
  createToken as createTokenSchema,
  createProject as createProjectSchema,
  patchProject as patchProjectSchema,
  listApiRelays as listApiRelaysSchema,
  createRelay as createRelaySchema,
  deleteRelay as deleteRelaySchema,
  updateRelay as updateRelaySchema,
  relayDeployTemplate as relayDeployTemplateSchema,
  patchRunner as patchRunnerSchema,
  deleteRunner as deleteRunnerSchema,
  reclaimWorkspace as reclaimWorkspaceSchema,
  cancelBuild,
  forceRelease,
  errorResponse,
  artifactPullSessionView,
  artifactPullItemView,
  listArtifactPulls,
  listClientReleases,
  activateClientRelease as activateClientReleaseSchema,
  yankClientRelease as yankClientReleaseSchema,
  restoreClientRelease as restoreClientReleaseSchema,
  createReleaseToken as createReleaseTokenSchema,
  listReleaseTokens as listReleaseTokensSchema,
  revokeReleaseToken as revokeReleaseTokenSchema,
  listApiWebhooks as listApiWebhooksSchema,
  createWebhook as createWebhookSchema,
  updateWebhook as updateWebhookSchema,
  testWebhook as testWebhookSchema,
  listWebhookDeliveries as listWebhookDeliveriesSchema,
  listActiveAlerts as listActiveAlertsSchema,
  alertSettingsSchema,
  listAlertSubscriptions as listAlertSubscriptionsSchema,
  createAlertSubscription as createAlertSubscriptionSchema,
  updateAlertSubscription as updateAlertSubscriptionSchema,
  publicSubscriptionMeta as publicSubscriptionMetaSchema,
  requestSubscriptionLink as requestSubscriptionLinkSchema,
  publicSubscriptionMe as publicSubscriptionMeSchema,
  updatePublicSubscriptionMe as updatePublicSubscriptionMeSchema,
  testPublicSubscriptionMe as testPublicSubscriptionMeSchema,
  removePublicSubscriptionMe as removePublicSubscriptionMeSchema,
} from '@schema'
import type { JobStatus } from '@schema'
import { redirectToLogin } from './auth-redirect.ts'
import { localizedApiError, runtimeLocale, type Locale } from './i18n'

type TokenRole = 'admin' | 'readonly'

export class ApiError extends Error {
  code: string
  status: number
  rawMessage: string

  constructor(status: number, code: string, message: string) {
    super(message)
    this.name = 'ApiError'
    this.status = status
    this.code = code
    this.rawMessage = message
    // Error.message 由读取时的 locale 决定，避免每个页面都复制同一份错误分支；原始诊断仍保存在 rawMessage。
    Object.defineProperty(this, 'message', {
      configurable: true,
      enumerable: false,
      get: () => localizedApiError(this.code, this.rawMessage, runtimeLocale()),
    })
  }

  get message(): string {
    return localizedApiError(this.code, this.rawMessage, runtimeLocale())
  }

  localizedMessage(locale: Locale): string {
    return localizedApiError(this.code, this.rawMessage, locale)
  }

  static async from(res: Response): Promise<ApiError> {
    try {
      const body = errorResponse.parse(await res.json())
      return new ApiError(res.status, body.code, body.error)
    } catch {
      return new ApiError(res.status, 'UNKNOWN', `HTTP ${res.status}`)
    }
  }
}

// 默认值会让 schema 的输入和输出类型不同；返回的是 parse 后的 output，不能推成 input。
async function requestNoRedirect<S extends z.ZodTypeAny>(schema: S, url: string, init?: RequestInit): Promise<z.output<S>> {
  const res = await fetch(url, {
    ...init,
    credentials: 'include',
    headers: { 'Content-Type': 'application/json', ...init?.headers },
  })
  if (!res.ok) throw await ApiError.from(res)
  // 空响应体的判据不能只靠 `content-length`——manager 侧 `POST /api/workspaces/reclaim`
  // 用 `c.body(null, 202)`（Hono/Node 对 null body 走 chunked transfer，根本不带
  // `Content-Length` 头，实测确认过：`curl -i` 看到的是 `Transfer-Encoding: chunked`，没有
  // `content-length: 0`）。204/202 这两个状态码本身就是"这个 endpoint 约定不返回内容"的
  // 协议信号（manager/schema/api.ts 里 `reclaimWorkspace.res`/相关 endpoint 的响应体都是
  // `z.object({})`），直接按状态码短路，不依赖头是否存在这种服务器实现细节。
  if (res.status === 204 || res.status === 202) return schema.parse({})
  const text = await res.text()
  if (text.length === 0) return schema.parse({})
  return schema.parse(JSON.parse(text))
}

async function request<S extends z.ZodTypeAny>(schema: S, url: string, init?: RequestInit): Promise<z.output<S>> {
  try {
    return await requestNoRedirect(schema, url, init)
  } catch (err) {
    if (err instanceof ApiError && err.status === 401) {
      // 401 的跳转**只有这一处实现**（`lib/auth-redirect.ts`）——SSE 那条路径
      // （`use-job-events.ts`）将来也要用同一个函数，不能再写第二份。
      redirectToLogin()
    }
    throw err
  }
}

function qs(params: Record<string, string | number | undefined>): string {
  const sp = new URLSearchParams()
  for (const [k, v] of Object.entries(params)) {
    if (v !== undefined && v !== '') sp.set(k, String(v))
  }
  const s = sp.toString()
  return s ? `?${s}` : ''
}

const jobsFilterOptionsSchema = z.object({
  projects: z.array(z.string()),
  endpoints: z.array(z.object({ id: z.string(), hostname: z.string().nullable() })),
  runners: z.array(z.object({ id: z.string(), name: z.string() })),
})

export type JobsFilterOptions = z.infer<typeof jobsFilterOptionsSchema>

export interface JobsQuery {
  status?: JobStatus
  projectId?: string
  clientEndpointId?: string
  project?: string
  page?: number
  pageSize?: number
}

// #52：`GET /api/jobs/:id/sync-files` 是纯代理 runner 侧新端点（`crates/forge-runner/src/
// api/jobs.rs::get_sync_files`）——manager 这一层不落库，也没有走 zod/typify 那条治理协议的
// 生成管线（跟 /logs、产物下载一样，是"job 运行时事后自查"这一类运维向端点，不是 job 生命
// 周期主协议的一部分），所以这里本地手写一份 zod schema 校验形状，不从 `@schema` 里导入。
// `added`/`modified`/`deletes` 用 `.optional()` 而不是 `.default([])`：runner 侧对空列表
// 用 `skip_serializing_if` 整个省略掉这个 key（不是发一个 `[]`），而 `.default()` 会让 zod
// object 的 Output/Input 类型分叉（默认值只在 Output 里补全）——传进 `request<T>(schema:
// z.ZodType<T>)` 时 T 会按 Input 推导，产出 `deletes?: string[]` 这种"可能没有"的类型，
// 反而跟这里想要的"读的时候一定有 string[]"背道而驰——不如保持 schema Output===Input
// （单纯 `.optional()`），把"没有就当空数组"这个兜底放到消费的地方（组件里 `?? []`）。
const syncFilesSummarySchema = z.object({
  mode: z.enum(['changeset', 'full', 'git_base']),
  manifestVersion: z.number(),
  totalFiles: z.number(),
  added: z.array(z.string()).optional(),
  modified: z.array(z.string()).optional(),
  deletes: z.array(z.string()).optional(),
  truncated: z.boolean(),
})
// `steps` 是**有序数组**，不是单个对象——同一次构建可能累积多个同步步骤（比如 git-base
// 对齐 + 紧接着一次 changeset 推未提交差异），每一步的参照系不同，不能合并成一个扁平列表
// 冒充"一次同步"（runner 侧 `sync::workspace_meta::WorkspaceMeta::pending_sync_steps` 文档
// 注释——第一版是覆盖语义的 `Option`，team-lead + reviewer 定的修复：git-base 对齐后紧接着
// 一次 changeset 会把 git-base 那一步的全部变化整个吃掉，改成 `Vec` 之后两步都保留）。
const syncFilesResponseSchema = z.object({
  unchangedSinceLastBuild: z.boolean(),
  steps: z.array(syncFilesSummarySchema).optional(),
  // #64：`pending_sync_steps` 曾经没有步数上限，长会话（daemon 后台持续预同步、迟迟不
  // 触发真正构建）下会无限累积。runner 侧现在有 `MAX_PENDING_SYNC_STEPS` 硬上限，超限后
  // 丢最老的几步、置位这个字段——跟 `syncFilesSummarySchema.truncated`（单步内部文件列表
  // 被截断）是两个独立维度，不要混淆：这个字段说的是"步骤本身丢了几步"。响应体一定会带
  // 这个字段（runner 侧没有 `skip_serializing_if`），不用 `.optional()`。
  stepsTruncated: z.boolean(),
})
// 客户端日志上传（2026-08-27）：跟 `syncFilesSummarySchema` 同一个理由本地手写 zod——
// `/api/reports` 是运维向端点（"事后自查"这一类），不属于 job 生命周期主协议，没有走
// zod/typify 那条治理管线，所以不从 `@schema` 导入。
const reportItemSchema = z.object({
  reportId: z.string(),
  jobId: z.string().nullable(),
  projectId: z.string(),
  clientEndpointId: z.string().nullable(),
  hostname: z.string().nullable(),
  sizeBytes: z.number(),
  // 包内 `meta.json.network_diagnosis`（T5，2026-09-14）——客户端那台机器当时的连通性自诊断
  // 结论，由 manager 在上传落盘后解出来单独存一列，页面因此不必下载整个包就能看到它。
  //
  // **null 有确切含义**：这份包是更早版本的 CLI 打的、里面根本没有这个字段（写入侧把"空串"
  // 也规范化成 null，所以 null 一定是"没有可展示的结论"）。页面必须把这一档单独说，
  // 不能显示成"暂无诊断"——那会让人以为是诊断跑了但没结论。
  //
  // `.optional()` 是给部署顺序留余地：web 早于 manager 上线时旧后端不返回这个键，不加它整个
  // 列表请求会被 zod 判为非法（同下面 `storage.clearable` 的先例）。
  networkDiagnosis: z.string().nullable().optional(),
  createdAt: z.number(),
  expiresAt: z.number(),
})
const reportsResponseSchema = z.object({
  items: z.array(reportItemSchema),
  storage: z.object({
    // manager 没配 FORGE_REPORTS_DIR 时为 false——页面必须把这条说出来，否则"一条都没有"
    // 会被读成"大家都没传"，而真实原因是这台 manager 压根没开这个功能。
    configured: z.boolean(),
    // 清空开关（FORGE_REPORTS_ALLOW_CLEAR）——2026-08-30 起前端**不再**据此门控按钮
    // （新的 preview/confirm 是常驻入口，只按 configured + admin 门控），该字段仍在响应里
    // 供后端在阶段 1 步骤 8 之前保持旧路由语义，前端不读。保留 optional 以免旧后端不返回。
    clearable: z.boolean().optional(),
    usedBytes: z.number(),
    capBytes: z.number(),
    maxBytes: z.number(),
    retentionMs: z.number(),
  }),
})
export type ReportItem = z.infer<typeof reportItemSchema>
export type ReportsResponse = z.infer<typeof reportsResponseSchema>

// Reports 同步清理（docs/design/19 阶段 1）：preview 冻结快照 → confirm 按快照逐条删。
// 同 reports 一组：运维向端点，不走 zod/typify 治理管线，本地手写 zod。
const cleanupPreviewSchema = z.object({
  previewId: z.string(),
  targetCount: z.number(),
  estimatedBytes: z.number(),
  confirmationPhrase: z.string(),
  expiresAt: z.number(),
})
export type CleanupPreview = z.infer<typeof cleanupPreviewSchema>

const cleanupTargetSchema = z.object({
  reportId: z.string(),
  result: z.enum(['succeeded', 'already_absent', 'failed']),
  freedBytes: z.number(),
  error: z.string().nullable(),
})
const cleanupConfirmSchema = z.object({
  runId: z.string(),
  result: z.enum(['succeeded', 'partial_failed']),
  targetCount: z.number(),
  succeededCount: z.number(),
  alreadyAbsentCount: z.number(),
  failedCount: z.number(),
  freedBytes: z.number(),
  errorSummary: z.string().nullable(),
  targets: z.array(cleanupTargetSchema),
})
export type CleanupConfirm = z.infer<typeof cleanupConfirmSchema>

const cleanupRunsSchema = z.object({
  items: z.array(
    z.object({
      runId: z.string(),
      requestedBy: z.string(),
      confirmedAt: z.number(),
      result: z.enum(['succeeded', 'partial_failed']),
      targetCount: z.number(),
      succeededCount: z.number(),
      alreadyAbsentCount: z.number(),
      failedCount: z.number(),
      freedBytes: z.number(),
      errorSummary: z.string().nullable(),
    }),
  ),
})
export type CleanupRuns = z.infer<typeof cleanupRunsSchema>

// ── CLI 发布管理（docs/design/24 §五.2/§六.4）───────────────────────────
// 形状一律从 @schema 导入（listClientReleases / clientReleaseRecord / activateClientRelease…），
// **不在这里再写一份**：Domain A 已把这组契约落进 manager/schema/api.ts，两处各写一份就是
// 真实的漂移来源（本文件里 reports / sync-files 那几处本地手写 zod 的理由是"schema 里没有"，
// 这里不成立）。响应里 latest / stagedCount 由服务端算，页面不自己重算，理由见
// lib/client-releases.ts 文件头。

export type SyncFilesSummary = z.infer<typeof syncFilesSummarySchema>
export type SyncFilesResponse = z.infer<typeof syncFilesResponseSchema>

// ── 产物拉取观测（docs/design/20 §4.1/§6.1）：GET /api/jobs/:jobId/artifact-pulls ──
// 【结构单一真相源】session/item 视图形状一律从 @schema 导入（artifactPullSessionView /
// artifactPullItemView / listArtifactPulls.res），不在这里另写一份——两个定义各自演化是
// 真实漂移来源（2026-08-31 team-lead 复核指出：clientInvocationId 曾一侧 min(1)、一侧没有）。
// 【诊断词条放宽】仅 failureCode / fallbackReason 两个**诊断展示**字段用 z.string() 覆盖
// schema 里的 enum：manager 未来新增一个诊断词条时，旧前端用 enum 会整段 parse 失败、整个
// 区块显示"加载失败"——一个新增的词条不该击穿整页（§52 前向兼容；旧 client 遇新错误码
// serde 硬崩的真实事故同族）。结构字段（status/trigger/mode/outcome/failureStage）保持
// schema 的 enum 收紧：它们是布局分支的依据。
const artifactPullItemViewSchema = artifactPullItemView.extend({
  failureCode: z.string().nullable(),
  fallbackReason: z.string().nullable(),
})
export type ArtifactPullItemView = z.infer<typeof artifactPullItemViewSchema>

const artifactPullSessionViewSchema = artifactPullSessionView.extend({
  failureCode: z.string().nullable(),
  items: z.array(artifactPullItemViewSchema),
})
export type ArtifactPullSessionView = z.infer<typeof artifactPullSessionViewSchema>

const artifactPullsResponseSchema = listArtifactPulls.res.extend({
  items: z.array(artifactPullSessionViewSchema),
})
export type ArtifactPullsResponse = z.infer<typeof artifactPullsResponseSchema>

// ── `GET /healthz`（2026-09-15）：管理页 `manager <version> · <commit>` 的数据源 ──
// 【为什么本地手写 schema】跟上面的 syncFilesSummary / reportItem 同一个理由：`/healthz` 是
// 运维向的探测端点，不属于 job 生命周期主协议，没有走 zod→JSON Schema→typify 那条治理管线
// （manager/schema/api.ts 里本来就没有它），所以不从 `@schema` 导入。
// 【`.optional()` 是给部署顺序留余地】web 早于 manager 上线时，旧后端只回 status/db 两个键；
// 不加 optional 会让整页的版本行 parse 失败（同 reportItem.networkDiagnosis 那处先例）。
// 【status/db 用 enum 收紧】它们是布局分支的依据（degraded 时不该显示成正常），与上面的口径一致。
const healthResponseSchema = z.object({
  status: z.enum(['ok', 'degraded']),
  db: z.enum(['ok', 'error']),
  version: z.string().optional(),
  commit: z.string().optional(),
})
export type ManagerHealth = z.infer<typeof healthResponseSchema>

export const api = {
  session: {
    /** 应用启动/刷新时用来判断登录态；401 视为"未登录"，不自动跳转（避免死循环）。 */
    whoami: async () => {
      try {
        return await requestNoRedirect(createSession.res, '/api/session')
      } catch (err) {
        if (err instanceof ApiError && err.status === 401) return null
        throw err
      }
    },
    login: (token: string) =>
      requestNoRedirect(createSession.res, '/api/session', {
        method: 'POST',
        body: JSON.stringify({ token }),
      }),
    logout: () => requestNoRedirect(z.object({}), '/api/session', { method: 'DELETE' }),
  },

  /**
   * `GET /healthz` —— 只取 version/commit 两个字段，供管理页显示
   * `manager <version> · <commit>`（侧边栏底部 + job 详情页头部）。
   *
   * 【为什么不走 `requestNoRedirect`】那个包装的语义是"非 2xx 就是错误"（会 throw ApiError）。
   * 而这个端点**降级时返回 503，body 形状与 200 完全一样**（`app.ts` 两支都带 version/commit）。
   * 用包装的话，manager 数据库出问题那一刻版本行会从页面上消失——而那正是最需要知道
   * "线上跑的是哪个版本"的时刻。这里要的是那两行元信息，不是健康结论，因此状态码不参与判断
   * （健康结论由页面别处承担，不要把这条读成"没人管 healthz 的 503"）。
   *
   * 失败一律 `null`（网络不通、旧 manager 不返回这两个键、dev 下代理没接住 /healthz…）：
   * 调用方据此**不显示**，而不是显示 "manager 未知"——后者会让人以为 manager 坏了。
   */
  health: async (): Promise<ManagerHealth | null> => {
    try {
      const res = await fetch('/healthz', { credentials: 'include' })
      const parsed = healthResponseSchema.safeParse(await res.json())
      return parsed.success ? parsed.data : null
    } catch {
      return null
    }
  },

  dashboard: () => request(dashboard.res, '/api/dashboard'),

  jobs: (query: JobsQuery) => request(listApiJobs.res, `/api/jobs${qs({ ...query })}`),
  jobsFilterOptions: () => request(jobsFilterOptionsSchema, '/api/jobs/filter-options'),
  job: (id: string) => request(buildSnapshot, `/api/jobs/${id}`),
  cancelJob: (id: string) => request(cancelBuild.res, `/api/jobs/${id}`, { method: 'DELETE' }),
  forceReleaseJob: (id: string) => request(forceRelease.res, `/api/jobs/${id}/force-release`, { method: 'POST' }),
  /**
   * #52：`null` 专门表示"这个 job 还没有同步文件信息"（runner 侧 404 SYNC_FILES_GONE 被
   * manager 翻译成的 JOB_NOT_FOUND）——这是一个正常状态（job 还没走到 reserve 那一步），
   * 不是异常，调用方应该展示成"暂无"而不是错误提示；`RUNNER_UNREACHABLE`/
   * `RUNNER_REQUEST_FAILED` 这类真正的失败原样抛出，调用方要能区分"还没有"和"连不上/失败了"
   * 这两种完全不同的状态（呼应 #54 的核心要求）。
   */
  jobSyncFiles: async (id: string): Promise<SyncFilesResponse | null> => {
    try {
      return await request(syncFilesResponseSchema, `/api/jobs/${id}/sync-files`)
    } catch (err) {
      if (err instanceof ApiError && err.code === 'JOB_NOT_FOUND') return null
      throw err
    }
  },

  /**
   * #20 产物拉取观测：GET /api/jobs/:jobId/artifact-pulls（page session cookie）。
   * 按 session receivedAt 倒序分页；cursor 传上次响应的 nextCursor。返回分组结构（§6.1），
   * 不让 Web 从扁平行猜部分成功。
   */
  artifactPulls: (id: string, cursor?: string) =>
    request(artifactPullsResponseSchema, `/api/jobs/${id}/artifact-pulls${qs({ cursor })}`),

  // 客户端日志（gzip 包）：列表走 JSON，下载**不走这里**——直接用 <a href="/api/reports/:id">
  // 让浏览器自己下（同源 + cookie 会话，不需要在 JS 里把几十 MB 的包读成 blob）。
  reports: (query: { jobId?: string; projectId?: string } = {}) =>
    request(reportsResponseSchema, `/api/reports${qs({ ...query })}`),
  deleteReport: (id: string) => request(z.object({}), `/api/reports/${id}`, { method: 'DELETE' }),
  // 一键清空（2026-08-30 docs/design/19 阶段 1，替换旧 clearReports）：两阶段——
  // preview 冻结快照拿确认短语 → confirm 回传短语执行删除，响应带逐 target 结果。
  clearPreview: () =>
    request(cleanupPreviewSchema, '/api/reports/clear-preview', { method: 'POST' }),
  clearConfirm: (body: { previewId: string; confirmationPhrase: string }) =>
    request(cleanupConfirmSchema, '/api/reports/clear-confirm', { method: 'POST', body: JSON.stringify(body) }),
  cleanupRuns: () => request(cleanupRunsSchema, '/api/reports/cleanup-runs'),

  runners: () => request(listApiRunners.res, '/api/runners'),
  runnersIncludingRetired: () => request(listApiRunners.res, '/api/runners?includeRetired=true'),
  patchRunner: (
    id: string,
    body: {
      state?: 'active' | 'disabled'
      name?: string
      reason?: string
      // 🔴 2026-09-18（docs/design/39 阶段 1）：tags 的【唯一写入点】——传这个字段就是
      // "把它设成这个值"。曾经的 `releaseTagsToRunner`（交还给 runner 自报）已删除：
      // runner 侧不再持有 tags，"交还"这个动作没有对象了。schema/api.ts 同名字段有完整说明。
      tags?: string[]
      // 设空（tags:[]）默认被拒绝（EMPTY_TAGS_REQUIRES_CONFIRMATION）——阶段 1 之后
      // 只剩这一条路径了（原来"接管设空"与"交还到空"共用这个确认字段）。传 true 表示
      // 调用方已确认这就是想要的结果，schema/api.ts 同名字段有完整说明。
      confirmEmptyTags?: boolean
    },
  ) => request(patchRunnerSchema.res, `/api/runners/${id}`, { method: 'PATCH', body: JSON.stringify(body) }),

  // T7：runner 资源视图，独立路由（不复用 /api/runners，见 schema/api.ts 文件头）。
  runnerTelemetry: () => request(listApiRunnerTelemetry.res, '/api/runner-telemetry'),

  loadAwareScheduling: {
    get: () => request(loadAwareSchedulingSetting.res, '/api/settings/load-aware-scheduling'),
    set: (body: { enabled?: boolean; threshold?: number }) =>
      request(loadAwareSchedulingSetting.res, '/api/settings/load-aware-scheduling', {
        method: 'PATCH',
        body: JSON.stringify(body),
      }),
  },

  deleteRunner: (id: string, confirmFreshHeartbeat = false) =>
    request(deleteRunnerSchema.res, '/api/runners/' + id + (confirmFreshHeartbeat ? '?confirmFreshHeartbeat=true' : ''), { method: 'DELETE' }),

  workspaces: () => request(listApiWorkspaces.res, '/api/workspaces'),
  reclaimWorkspace: (body: { runnerId: string; projectId: string; workspaceTag: string }) =>
    request(reclaimWorkspaceSchema.res, '/api/workspaces/reclaim', { method: 'POST', body: JSON.stringify(body) }),

  createToken: (body: { role: TokenRole; name: string }) =>
    request(createTokenSchema.res, '/api/tokens', { method: 'POST', body: JSON.stringify(body) }),

  // 「新建 project + 签发 kind='project' token」（docs/design/15 §五 决策 D）：token 明文只在
  // 创建响应里返回一次，用户要写进 <项目>/.forge/config.toml 提交。description 可选——建项目
  // 时就给个入口（用户追加需求，2026-09-04），比"建完再回来补"更容易被填。
  createProject: (body: { name: string; description?: string | null }) =>
    request(createProjectSchema.res, '/api/projects', { method: 'POST', body: JSON.stringify(body) }),

  // 项目列表 + token 元信息（2026-08-29）：**不含 hash/明文**——明文只在创建响应里出现过
  // 一次。本地手写 zod，同 reports 那组：运维向端点，不走 zod/typify 治理管线。
  projects: () =>
    request(
      z.object({
        items: z.array(
          z.object({
            id: z.string(),
            name: z.string(),
            // 'archived'（docs/design/23 §五 A）：归档,不是删除——行保留、全部 token 已撤销,
            // 默认列表视图应过滤掉,但字段本身仍如实返回,前端"显示已归档"开关据此渲染。
            state: z.enum(['active', 'archived']),
            // 项目说明（用户追加需求，2026-09-04）：null = 还没人填,不是"没有这个字段"。
            description: z.string().nullable(),
            createdAt: z.number(),
            // 最近构建时间 / 构建次数——两张表（jobs + native_jobs）都算过的合计，读取时
            // 现算、不落库。归档确认框要用它回答"这个项目现在还在不在用"（docs/design/23
            // 追加需求）：null = 从来没有过构建（无论 docker 还是 native）。
            lastBuildAt: z.number().nullable(),
            buildCount: z.number().int().nonnegative(),
            tokens: z.array(
              z.object({
                id: z.string(),
                name: z.string().nullable(),
                createdAt: z.number(),
                lastUsedAt: z.number().nullable(),
                revokedAt: z.number().nullable(),
              }),
            ),
          }),
        ),
      }),
      '/api/projects',
    ),
  revokeProjectToken: (projectId: string, tokenId: string) =>
    request(z.object({ revokedAt: z.number() }), `/api/projects/${projectId}/tokens/${tokenId}/revoke`, {
      method: 'POST',
    }),
  // 归档 / 恢复 / 改说明（docs/design/23 §五 A）——state 与 description 都是可选、互相独立。
  // 归档时项目仍有非终态构建会 409 PROJECT_HAS_ACTIVE_JOBS，error 消息里带清单——调用方
  // 直接把 ApiError.message 展示给用户（跟 RELAY_IN_USE 同一形态，不需要解析结构化字段）。
  patchProject: (id: string, body: { state?: 'archived' | 'active'; description?: string | null }) =>
    request(patchProjectSchema.res, `/api/projects/${id}`, { method: 'PATCH', body: JSON.stringify(body) }),

  // ── Relay 列表热更新（docs/manager/08 ①a+②+§3.4）。DELETE 带回 409 RELAY_IN_USE 时
  // error 消息里含占用 runner 清单与下一步动作（§㉞：API/UI 两路同一答案）。──
  relays: () => request(listApiRelaysSchema.res, '/api/relays'),
  createRelay: (url: string) =>
    request(createRelaySchema.res, '/api/relays', { method: 'POST', body: JSON.stringify({ url }) }),
  deleteRelay: (id: string, force = false) =>
    request(deleteRelaySchema.res, `/api/relays/${id}${force ? '?force=true' : ''}`, { method: 'DELETE' }),
  // name=null 清空（回到只看 suggestedNames/URL）；空字符串在 manager 侧 zod 已经拒绝。
  updateRelay: (id: string, name: string | null) =>
    request(updateRelaySchema.res, `/api/relays/${id}`, { method: 'PATCH', body: JSON.stringify({ name }) }),
  // §3.4 部署模板：token 明文返回（四轮定稿：WebUI 能拿到不是问题；红线是"只在这个出口出现"）。
  relayDeployTemplate: () => request(relayDeployTemplateSchema.res, '/api/relays/deploy-template'),

  // ── CLI 发布闸门（docs/design/24 §六.4）────────────────────────────────
  // 三条动作都带 `expectedCurrentVersion` 做乐观锁（CAS，§5.2）：传"我看到的那一条 latest"，
  // 后端发现已经不是它就 409，而不是两个人各点一次、后那个把前一个的判定基础静默覆盖掉。
  // 传 null 表示"我确认当前没有任何已发布版本"——这跟"我没看见/没查"不同，所以字段必须显式
  // 带上，不能省略（省略会被后端理解成"没做 CAS"，那正是这里最容易出错的地方）。
  clientReleases: () => request(listClientReleases.res, '/api/client-releases'),
  // activate / restore 带 CAS（expectedCurrentVersion：我此刻看到的 latest，一条 published 都没有
  // 时传 null——这个字段是必填的，省略就等于放弃乐观锁，第一次发布也就没有守卫了）。
  activateClientRelease: (version: string, expectedCurrentVersion: string | null) =>
    request(activateClientReleaseSchema.res, `/api/client-releases/${version}/activate`, {
      method: 'POST',
      body: JSON.stringify({ expectedCurrentVersion }),
    }),
  // yank 服务端**刻意不收 CAS**：下线坏版本是"现在就要生效"的动作（schema/api.ts 的
  // yankClientRelease 注释）。这里就不该塞一个 expectedCurrentVersion 进去——多传的那个字段
  // 会被 zod 剥掉、看上去人畜无害，但它会让读代码的人以为下线也有乐观锁。
  yankClientRelease: (version: string) => request(yankClientReleaseSchema.res, `/api/client-releases/${version}/yank`, { method: 'POST' }),
  restoreClientRelease: (version: string, expectedCurrentVersion: string | null) =>
    request(restoreClientReleaseSchema.res, `/api/client-releases/${version}/restore`, {
      method: 'POST',
      body: JSON.stringify({ expectedCurrentVersion }),
    }),

  // ── 发布凭据（docs/design/24 §六.5 改稿：凭据落 tokens 表 kind='release'，管理页创建）──
  // 明文只在创建这一次返回，之后库里只有 hash——与 project token 同一套设计，不另开一份。
  releaseTokens: () => request(listReleaseTokensSchema.res, '/api/release-tokens'),
  createReleaseToken: (name: string) =>
    request(createReleaseTokenSchema.res, '/api/release-tokens', { method: 'POST', body: JSON.stringify({ name }) }),
  // 撤销是软删（revokedAt 置位），幂等：重复撤销返回原有 revokedAt（照 api-projects 的 revoke 语义）
  revokeReleaseToken: (id: string) =>
    request(revokeReleaseTokenSchema.res, `/api/release-tokens/${id}/revoke`, { method: 'POST' }),

  // ── Runner 告警与 Webhook 通知（docs/design/46 §七）────────────────────
  webhooks: {
    list: () => request(listApiWebhooksSchema.res, '/api/webhooks'),
    create: (body: z.input<typeof createWebhookSchema.req>) =>
      request(createWebhookSchema.res, '/api/webhooks', { method: 'POST', body: JSON.stringify(body) }),
    update: (id: string, body: z.input<typeof updateWebhookSchema.req>) =>
      request(updateWebhookSchema.res, `/api/webhooks/${id}`, { method: 'PATCH', body: JSON.stringify(body) }),
    remove: (id: string) => request(z.object({}), `/api/webhooks/${id}`, { method: 'DELETE' }),
    test: (id: string) => request(testWebhookSchema.res, `/api/webhooks/${id}/test`, { method: 'POST' }),
    deliveries: (params: {
      targetId?: string
      status?: 'pending' | 'succeeded' | 'failed'
      eventType?: string
      runnerId?: string
      limit?: number
      offset?: number
    } = {}) =>
      request(
        listWebhookDeliveriesSchema.res,
        `/api/webhooks/deliveries${qs({
          targetId: params.targetId || undefined,
          status: params.status || undefined,
          eventType: params.eventType || undefined,
          runnerId: params.runnerId || undefined,
          limit: params.limit,
          offset: params.offset,
        })}`,
      ),
    subscriptions: {
      list: () => request(listAlertSubscriptionsSchema.res, '/api/webhooks/subscriptions'),
      create: (body: z.input<typeof createAlertSubscriptionSchema.req>) =>
        request(createAlertSubscriptionSchema.res, '/api/webhooks/subscriptions', {
          method: 'POST',
          body: JSON.stringify(body),
        }),
      update: (id: string, body: z.input<typeof updateAlertSubscriptionSchema.req>) =>
        request(updateAlertSubscriptionSchema.res, `/api/webhooks/subscriptions/${id}`, {
          method: 'PATCH',
          body: JSON.stringify(body),
        }),
      test: (id: string) => request(testWebhookSchema.res, `/api/webhooks/subscriptions/${id}/test`, { method: 'POST' }),
      remove: (id: string) => request(z.object({}), `/api/webhooks/subscriptions/${id}`, { method: 'DELETE' }),
    },
  },
  publicSubscriptions: {
    meta: () => requestNoRedirect(publicSubscriptionMetaSchema.res, '/api/public/subscriptions/meta'),
    requestLink: (email: string) =>
      requestNoRedirect(requestSubscriptionLinkSchema.res, '/api/public/subscriptions/request-link', {
        method: 'POST',
        body: JSON.stringify({ email }),
      }),
    getMe: (token: string) =>
      requestNoRedirect(publicSubscriptionMeSchema.res, '/api/public/subscriptions/me', {
        headers: { 'X-Subscription-Token': token },
      }),
    saveMe: (token: string, body: z.input<typeof updatePublicSubscriptionMeSchema.req>) =>
      requestNoRedirect(updatePublicSubscriptionMeSchema.res, '/api/public/subscriptions/me', {
        method: 'PUT',
        headers: { 'X-Subscription-Token': token },
        body: JSON.stringify(body),
      }),
    sendTest: (token: string) =>
      requestNoRedirect(testPublicSubscriptionMeSchema.res, '/api/public/subscriptions/me/test', {
        method: 'POST',
        headers: { 'X-Subscription-Token': token },
      }),
    removeMe: (token: string) =>
      requestNoRedirect(removePublicSubscriptionMeSchema.res, '/api/public/subscriptions/me', {
        method: 'DELETE',
        headers: { 'X-Subscription-Token': token },
      }),
  },
  alerts: {
    active: () => request(listActiveAlertsSchema.res, '/api/alerts/active'),
  },
  alertSettings: {
    get: () => request(alertSettingsSchema.res, '/api/settings/alerts'),
    set: (body: z.input<typeof alertSettingsSchema.patchReq>) =>
      request(alertSettingsSchema.res, '/api/settings/alerts', { method: 'PATCH', body: JSON.stringify(body) }),
  },
}
