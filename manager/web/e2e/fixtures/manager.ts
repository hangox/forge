// manager/web/e2e/fixtures/manager.ts —— manager 的直连 HTTP 客户端（API 侧取证用）
//
// 【设计意图】四条证据路径（19 §十：UI / API / 持久状态 / 磁盘事实）里，UI 由 Playwright 的
// page 负责，API 由这里负责——用 Node fetch 直连 manager（不经 vite 代理），配合 cookie 会话，
// 拿到的响应就是"真实 HTTP 事实"。它和 page 看到的 UI 走同一套后端、同一套鉴权，但互不干扰：
// 页面在 vite 代理后面，这里直连 manager 端口。
//
// 【为什么不 mock】mock 掉 manager 就抓不到路由未注册/鉴权/schema 漂移（19 §9.3）。这里的
// 每个方法都对应一个真实 endpoint；A/E 用例要断言的"API 侧事实"直接调它。

export interface SessionIdentity {
  kind: 'page' | 'device'
  name: string | null
  role: 'admin' | 'readonly'
}

export interface ReportItem {
  reportId: string
  jobId: string | null
  projectId: string
  clientEndpointId: string | null
  hostname: string | null
  sizeBytes: number
  createdAt: number
  expiresAt: number
}

export interface ReportsList {
  items: ReportItem[]
  storage: {
    configured: boolean
    clearable?: boolean
    usedBytes: number
    capBytes: number
    maxBytes: number
    retentionMs: number
  }
}

export interface CreatedProject {
  id: string
  name: string
  token: string
}

export interface CreatedToken {
  tokenId: string
  token: string
}

/** POST /api/reports/clear-preview 响应（manager/src/lib/report-cleanup.ts CleanupPreviewSnapshot）。 */
export interface CleanupPreview {
  previewId: string
  targetCount: number
  estimatedBytes: number
  confirmationPhrase: string
  expiresAt: number
}

export interface CleanupTargetOutcome {
  reportId: string
  result: 'succeeded' | 'already_absent' | 'failed'
  freedBytes: number
  error: string | null
}

/** POST /api/reports/clear-confirm 响应（CleanupRunResult）。 */
export interface CleanupRunResult {
  runId: string
  result: 'succeeded' | 'partial_failed'
  targetCount: number
  succeededCount: number
  alreadyAbsentCount: number
  failedCount: number
  freedBytes: number
  errorSummary: string | null
  targets: CleanupTargetOutcome[]
}

/** GET /api/reports/cleanup-runs 列表项（CleanupRunSummary）。 */
export interface CleanupRunSummary {
  runId: string
  requestedBy: string
  confirmedAt: number
  result: 'succeeded' | 'partial_failed'
  targetCount: number
  succeededCount: number
  alreadyAbsentCount: number
  failedCount: number
  freedBytes: number
  errorSummary: string | null
}

// ── 产物拉取观测（design/20 §4.1）类型。contract 依据 9d205d3 + manager/schema/api.ts。──

export type PullTrigger = 'auto' | 'manual'
export type PullSessionStatus = 'succeeded' | 'partial-failed' | 'failed'
export type PullMode = 'delta' | 'full' | 'fallback-full'
export type PullOutcome = 'succeeded' | 'failed'
export type PullFailureStage = 'transport_setup' | 'query' | 'snapshot' | 'network' | 'rejected' | 'local_io' | 'integrity'

/** POST /v1/builds/:jobId/artifact-pull-observations 的单个 item（客户端自报字段）。 */
export interface ArtifactPullItemPayload {
  id: string
  artifactIndex: number
  ordinal: number
  mode: PullMode
  outcome: PullOutcome
  transferredBytes: number
  durationMs: number
  fallbackReason: string | null
  failureStage: PullFailureStage | null
  failureCode: string | null
  entriesChanged: number | null
  entriesTotal: number | null
}

// ── 网络路径观测（design/20 §4.5）：session 级有界摘要。POST body 与 GET view 同形状，均
// optional + nullable（§6.4 兼容矩阵）。──

export interface PullNetworkPathSamplePayload {
  kind: string
  localIp: string | null
  remoteIp: string | null
  relayUrl: string | null
  interfaceName: string | null
  selected: boolean
  rttMs: number | null
}

export interface PullSelectedPathEventPayload {
  observedAtMs: number
  path: PullNetworkPathSamplePayload
}

export interface PullNetworkPathSummaryPayload {
  transportKind: string
  finalPaths: PullNetworkPathSamplePayload[]
  selectedHistory: PullSelectedPathEventPayload[]
  selectedChangeCount: number
  missedEventCount: number
  truncated: boolean
}

/** POST 的 session 外壳。§4.1 要求 transportSetupMs / lostObservationCount / clientInvocationId
 *  必须在（QA 已 flag——dev 的 schema 草稿三个都缺）。 */
export interface ArtifactPullSessionPayload {
  pullId: string
  clientInvocationId: string | null
  trigger: PullTrigger
  status: PullSessionStatus
  expectedCount: number | null
  attemptedCount: number
  succeededCount: number
  failedCount: number
  unattemptedCount: number
  durationMs: number
  transportSetupMs: number | null
  lostObservationCount: number
  failureStage: PullFailureStage | null
  failureCode: string | null
  clientStartedAt: number
  clientEndpointId: string | null
  hostname: string | null
  clientVersion: string
  items: ArtifactPullItemPayload[]
  networkPath?: PullNetworkPathSummaryPayload | null
}

/** GET /api/jobs/:jobId/artifact-pulls 的 item view——manager 派生 name/sha/size。 */
export interface ArtifactPullItemView extends ArtifactPullItemPayload {
  artifactName: string
  artifactSha256: string
  originalBytes: number
}

/** GET 的 session view。 */
export interface ArtifactPullSessionView {
  pullId: string
  clientInvocationId: string | null
  jobId: string
  projectId: string
  trigger: PullTrigger
  status: PullSessionStatus
  expectedCount: number | null
  attemptedCount: number
  succeededCount: number
  failedCount: number
  unattemptedCount: number
  durationMs: number
  transportSetupMs: number | null
  lostObservationCount: number
  failureStage: PullFailureStage | null
  failureCode: string | null
  clientStartedAt: number
  receivedAt: number
  clientEndpointId: string | null
  hostname: string | null
  clientVersion: string
  items: ArtifactPullItemView[]
  networkPath?: PullNetworkPathSummaryPayload | null
}

/** 统一错误：API 返回非 2xx 时抛出，附 status + 完整 body（§㊺：打印原始事实）。 */
export class ManagerApiError extends Error {
  constructor(
    public status: number,
    public body: unknown,
  ) {
    super(`manager API ${status}: ${JSON.stringify(body)}`)
  }
}

export class ManagerClient {
  private cookie: string | null = null

  constructor(
    readonly baseUrl: string,
    readonly bootstrapKey: string,
  ) {}

  /** 用 bootstrap key 走真实 POST /api/session，拿到签名 HttpOnly cookie（admin 会话）。 */
  async loginAsAdmin(): Promise<SessionIdentity> {
    return this.login(this.bootstrapKey)
  }

  /** 用任意 token（readonly page token 等）走真实登录，换 cookie。 */
  async login(token: string): Promise<SessionIdentity> {
    const res = await fetch(`${this.baseUrl}/api/session`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ token }),
    })
    const setCookies = res.headers.getSetCookie?.() ?? []
    const sessionCookie = setCookies.find((c) => c.startsWith('forge_session='))
    if (!sessionCookie) {
      throw new ManagerApiError(res.status, { hint: '登录响应没有 forge_session cookie', body: await res.text() })
    }
    this.cookie = sessionCookie.split(';')[0]
    const body = (await res.json()) as SessionIdentity
    if (!res.ok) throw new ManagerApiError(res.status, body)
    return body
  }

  /** 退出登录（清 cookie 会话）。 */
  async logout(): Promise<void> {
    await this.request('DELETE', '/api/session')
    this.cookie = null
  }

  async whoami(): Promise<SessionIdentity> {
    return this.request<SessionIdentity>('GET', '/api/session')
  }

  private async request<T = unknown>(method: string, path: string, body?: unknown): Promise<T> {
    const res = await fetch(`${this.baseUrl}${path}`, {
      method,
      headers: {
        ...(this.cookie ? { Cookie: this.cookie } : {}),
        ...(body !== undefined ? { 'Content-Type': 'application/json' } : {}),
      },
      body: body !== undefined ? JSON.stringify(body) : undefined,
    })
    const text = await res.text()
    let parsed: unknown = {}
    if (text.length > 0) {
      // 错误体可能是非 JSON（如 Hono 默认 404 "404 Not Found"、或未注册路由的裸文本），
      // 不假设一定是 JSON——解析失败就把原始文本原样带出去，不让 SyntaxError 盖过真正的
      // 业务错误（§㊺：探针自己别先崩，要崩的是被测对象的结论，不是探针的解析器）。
      try {
        parsed = JSON.parse(text)
      } catch {
        parsed = { error: text }
      }
    }
    if (!res.ok) throw new ManagerApiError(res.status, parsed)
    return parsed as T
  }

  // ── 领域方法（每个对应一个真实 endpoint）──

  reports(): Promise<ReportsList> {
    return this.request<ReportsList>('GET', '/api/reports')
  }

  relays(): Promise<{ items: Array<{ id: string; url: string }> }> {
    return this.request('GET', '/api/relays')
  }

  workspaces(): Promise<{ items: unknown[] }> {
    return this.request('GET', '/api/workspaces')
  }

  /** 新建 project 并签发 kind=project token（POST /api/projects），token 明文只在这一次返回。 */
  createProject(name: string): Promise<CreatedProject> {
    return this.request<CreatedProject>('POST', '/api/projects', { name })
  }

  /** 新建只读 page token（POST /api/tokens），供 readonly 场景登录用。 */
  createReadonlyToken(name: string): Promise<CreatedToken> {
    return this.request<CreatedToken>('POST', '/api/tokens', { role: 'readonly', name })
  }

  // ── Reports 清理：A 表目标 API（19 §5.1，developer 已落地步骤1-5，2026-08-30）──
  // 契约与 manager/src/lib/report-cleanup.ts 对齐：
  //   clear-preview  → { previewId, targetCount, estimatedBytes, confirmationPhrase, expiresAt }
  //   clear-confirm  → { runId, result, targetCount, succeededCount, alreadyAbsentCount,
  //                       failedCount, freedBytes, errorSummary, targets[] }

  clearPreview(): Promise<CleanupPreview> {
    return this.request<CleanupPreview>('POST', '/api/reports/clear-preview')
  }

  clearConfirm(previewId: string, confirmationPhrase: string): Promise<CleanupRunResult> {
    return this.request<CleanupRunResult>('POST', '/api/reports/clear-confirm', { previewId, confirmationPhrase })
  }

  cleanupRuns(): Promise<{ items: CleanupRunSummary[] }> {
    return this.request<{ items: CleanupRunSummary[] }>('GET', '/api/reports/cleanup-runs')
  }

  /** 下载一份报告的原样 gzip 内容（GET /api/reports/:id），返回 body 字节。 */
  async requestDownload(reportId: string): Promise<Buffer> {
    const res = await fetch(`${this.baseUrl}/api/reports/${reportId}`, {
      headers: this.cookie ? { Cookie: this.cookie } : {},
    })
    if (!res.ok) {
      const text = await res.text()
      throw new ManagerApiError(res.status, text.length > 0 ? JSON.parse(text) : {})
    }
    return Buffer.from(await res.arrayBuffer())
  }

  // ── 客户端日志上传（POST /v1/reports，project token 鉴权，body 是 gzip 包本身）──
  async uploadReport(projectToken: string, gzip: Uint8Array, opts: { hostname?: string; jobId?: string } = {}): Promise<{ reportId: string; sizeBytes: number }> {
    const res = await fetch(`${this.baseUrl}/v1/reports`, {
      method: 'POST',
      headers: {
        Authorization: `Bearer ${projectToken}`,
        'Content-Type': 'application/gzip',
        ...(opts.hostname ? { 'X-Forge-Client-Hostname': opts.hostname } : {}),
        ...(opts.jobId ? { 'X-Forge-Job-Id': opts.jobId } : {}),
      },
      body: gzip as BodyInit,
    })
    const text = await res.text()
    const parsed: unknown = text.length > 0 ? JSON.parse(text) : {}
    if (!res.ok) throw new ManagerApiError(res.status, parsed)
    return parsed as { reportId: string; sizeBytes: number }
  }

  // ── 产物拉取观测（design/20 §6.1）：POST 用 project token，GET 用 page session cookie ──
  // 契约依据 9d205d3 §4.1 + dev 工作区未提交的 manager/schema/api.ts（postArtifactPullObservations
  // / listArtifactPulls）。session 级 `transportSetupMs` / `lostObservationCount` /
  // `clientInvocationId` 三个字段按 design/20 §4.1 必须存在——dev 的未提交 schema 草稿里
  // **三个都缺**（QA 已 flag，dev 的草稿是旧版文档的化石，整份草稿都可能静默回退已改的决定），
  // 落地阶段2 前必须先对齐。缺这些字段时，下面类型会在运行时对不上，这正是要抓的漂移。

  /** POST /v1/builds/:jobId/artifact-pull-observations（project token）。幂等主键：pullId + item.id。 */
  async postArtifactPullObservations(
    jobId: string,
    projectToken: string,
    session: ArtifactPullSessionPayload,
  ): Promise<{ pullId: string; accepted: true; receivedCount: number }> {
    const res = await fetch(`${this.baseUrl}/v1/builds/${jobId}/artifact-pull-observations`, {
      method: 'POST',
      headers: { Authorization: `Bearer ${projectToken}`, 'Content-Type': 'application/json' },
      body: JSON.stringify(session),
    })
    const text = await res.text()
    const parsed: unknown = text.length > 0 ? JSON.parse(text) : {}
    if (!res.ok) throw new ManagerApiError(res.status, parsed)
    return parsed as { pullId: string; accepted: true; receivedCount: number }
  }

  /** GET /api/jobs/:jobId/artifact-pulls（page session cookie，按 receivedAt 倒序分页）。 */
  listArtifactPulls(jobId: string): Promise<{ items: ArtifactPullSessionView[]; nextCursor: string | null }> {
    return this.request<{ items: ArtifactPullSessionView[]; nextCursor: string | null }>('GET', `/api/jobs/${jobId}/artifact-pulls`)
  }
}

/** 一键造出"已登录 admin + 已创建 project"的客户端，返回 client 与 project token。 */
export async function makeAdminClient(managerUrl: string, bootstrapKey: string): Promise<ManagerClient> {
  const client = new ManagerClient(managerUrl, bootstrapKey)
  await client.loginAsAdmin()
  return client
}
