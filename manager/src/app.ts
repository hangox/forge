// manager/src/app.ts —— Hono 装配（骨架），不含 listen()。拆出来是为了让 smoke 脚本/未来的
// 测试能拿到一个纯 app 实例直接喂请求，不需要真的起监听端口（docs/manager/00 §六 的
// src/index.ts 职责是"入口：Hono 装配 + 静态托管"，这里把"装配"单独分出来，"入口"留给 index.ts）。
//
// 路由划分对齐 docs/manager/00 §六「目录结构」：builds/runners/jobs 各一个文件；当前
// `device-network.ts` 只承载 `/v1/devices/me/network-parameters`，不代表旧 device 注册表。
// T9 范围内新增 reservations.ts（POST /v1/reservations/verify）不在文档给的目录清单里，
// 但它和 runners/jobs 一样是"runner → manager"的 endpoint，独立一个文件不算破坏约定；
// auth.ts（POST /v1/auth/verify，client/runner 骨架批次回补的缺口）同理。
// SSE（/v1/builds/{id}/events）与 /api/*（管理页）明确不在这批次——skeleton 里完全没有它们
// 的挂载点，不是"先占位"。

import { Hono } from 'hono'
import { bodyLimit } from 'hono/body-limit'
import { createReducer } from './core/model/reducer.ts'
import { createLoadAwarePickRunner } from './core/model/picker.ts'
import type { Db } from './db/client.ts'
import type { AppDeps } from './deps.ts'
import type { Config } from './lib/config.ts'
import { BUILD_INFO_FALLBACK } from './lib/config.ts'
import { CapabilitySigner } from './lib/capability-signer.ts'
import { errorJson, handleError } from './lib/errors.ts'
import { MAX_REQUEST_BODY_BYTES } from './lib/constants.ts'
import { managerProtocolHeaders } from './lib/protocol.ts'
import { TunnelRegistry } from './lib/tunnel-registry.ts'
import { DebugSessionRegistry } from './lib/debug-session-registry.ts'
import { TelemetrySampleStore } from './lib/telemetry-sample-store.ts'
import { LoadAwareSchedulingSettings } from './lib/load-aware-scheduling-settings.ts'
import { AlertSettings } from './lib/alert-settings.ts'
import { WebhookDispatcher } from './lib/webhook-dispatcher.ts'
import { AlertWatcher } from './lib/alert-watcher.ts'
import { JobEventBus } from './lib/job-event-bus.ts'
import { loadModelSlice, persistTransition, registerJobEventBus } from './db/model-bridge.ts'
import { jobs as jobsTable, runners as runnersTable } from './db/schema.ts'
import { and, eq, inArray, isNotNull, isNull, lt, sql } from 'drizzle-orm'
import { HEARTBEAT_OFFLINE_MS } from './core/model/reducer.ts'
import { now } from './lib/time.ts'
import { authRoute } from './routes/auth.ts'
import { buildsRoute } from './routes/builds.ts'
import { deviceNetworkRoute } from './routes/device-network.ts'
import { jobsRoute } from './routes/jobs.ts'
import { reservationsRoute } from './routes/reservations.ts'
import { buildNetworkRoute } from './routes/build-network.ts'
import { networkCapabilitiesRoute } from './routes/network-capabilities.ts'
import { relayAccessRoute } from './routes/relay-access.ts'
import { runnerNetworkRoute } from './routes/runner-network.ts'
import { runnerTelemetryRoute } from './routes/runner-telemetry.ts'
import { projectRunnersRoute, runnersRoute, workspacesReportRoute } from './routes/runners.ts'
import { tunnelRoute } from './routes/tunnel.ts'
import { debugSessionsRoute } from './routes/debug-sessions.ts'
import { apiSessionRoute } from './routes/api-session.ts'
import { apiDashboardRoute } from './routes/api-dashboard.ts'
import { apiJobsRoute } from './routes/api-jobs.ts'
import { apiRunnersRoute } from './routes/api-runners.ts'
import { apiRunnerTelemetryRoute } from './routes/api-runner-telemetry.ts'
import { apiSettingsRoute } from './routes/api-settings.ts'
import { apiWorkspacesRoute } from './routes/api-workspaces.ts'
import { apiTokensRoute } from './routes/api-tokens.ts'
import { apiProjectsRoute } from './routes/api-projects.ts'
import { apiRelaysRoute } from './routes/api-relays.ts'
import { apiReportsRoute } from './routes/api-reports.ts'
import { apiWebhooksRoute } from './routes/api-webhooks.ts'
import { apiAlertsRoute } from './routes/api-alerts.ts'
import { apiPublicSubscriptionsRoute } from './routes/api-public-subscriptions.ts'
import { jobReportsRoute, reportsRoute } from './routes/reports.ts'
import { nativeBuildsRoute, nativeJobsRoute, nativeRunnersRoute } from './routes/native.ts'
import { managerNativeProtocolHeaders } from './lib/native-protocol.ts'
// CLI 分发（docs/design/24 §5）与远端插件中心（docs/design/47 §3）
import { clientReleaseRoute } from './routes/client-releases.ts'
import { adminClientReleaseRoute } from './routes/admin-client-releases.ts'
import { apiClientReleasesRoute } from './routes/api-client-releases.ts'
import { apiReleaseTokensRoute } from './routes/api-release-tokens.ts'
import { pluginsRoute } from './routes/plugins.ts'
import { adminPluginsRoute } from './routes/admin-plugins.ts'
import { apiPluginsRoute } from './routes/api-plugins.ts'
import { DownloadSemaphore } from './lib/client-release-store.ts'
import { KNOWN_CLIENT_RELEASE_PLATFORMS } from './lib/client-release-store.ts'

export function createApp(db: Db, config: Config) {
  // D 档 T08：capability 签发器。配了私钥路径才加载（key 文件缺失/非 Ed25519 → load 抛错 =
  // 启动失败）；未配（测试 / 未启用 Iroh）则 null。
  const capabilitySigner = config.capabilityPrivateKeyPath ? CapabilitySigner.load(config) : null
  // T9：settings 表是持久化真相源；同一个进程内实例同时供 API 写入和 picker 每次决策读取，
  // 因此 PATCH 后不需要重建 reducer，也不需要重启 manager。
  const loadAwareSchedulingSettings = new LoadAwareSchedulingSettings(db)
  const managerStartedAt = now()
  const tunnelRegistry = new TunnelRegistry()
  const jobEventBus = new JobEventBus()
  registerJobEventBus(db, jobEventBus)
  const telemetrySampleStore = new TelemetrySampleStore()
  const reduce = createReducer({
    pickRunner: createLoadAwarePickRunner(loadAwareSchedulingSettings, config.protocolCompatibility === 'enforce'),
  })
  const alertSettings = new AlertSettings(db)
  const webhookDispatcher = new WebhookDispatcher(db)
  const alertWatcher = new AlertWatcher(db, alertSettings, tunnelRegistry, webhookDispatcher, managerStartedAt, {
    onTickMaintenance: (t) => {
      // 兜底推进「runner 也离线导致无人来问」的过期 leased/syncing 租约与失联 assigned/running 的 uncertain 标记；
      // 绝不触碰心跳正常的长耗时 running 任务（防误杀），也不违背不变量 7（不自动 fail running）。
      const expiredLeaseIds = db
        .select({ id: jobsTable.id })
        .from(jobsTable)
        .where(and(inArray(jobsTable.status, ['leased', 'syncing']), lt(jobsTable.leaseExpiresAt, t)))
        .limit(50)
        .all()
        .map((r) => r.id)
      const offlineRunnerIds = db
        .select({ id: runnersTable.id })
        .from(runnersTable)
        .where(
          and(
            eq(runnersTable.state, 'active'),
            isNotNull(runnersTable.lastHeartbeatAt),
            sql`${t} - ${runnersTable.lastHeartbeatAt} > ${HEARTBEAT_OFFLINE_MS}`,
          ),
        )
        .all()
        .map((r) => r.id)
      const uncertainCandidateIds =
        offlineRunnerIds.length === 0
          ? []
          : db
              .select({ id: jobsTable.id })
              .from(jobsTable)
              .where(
                and(
                  inArray(jobsTable.runnerId, offlineRunnerIds),
                  inArray(jobsTable.status, ['assigned', 'running']),
                  isNull(jobsTable.uncertainSince),
                ),
              )
              .limit(50)
              .all()
              .map((r) => r.id)

      const candidateIds = new Set([...expiredLeaseIds, ...uncertainCandidateIds])
      for (const jobId of candidateIds) {
        const before = loadModelSlice(db, { kind: 'byJobId', jobId }, t, telemetrySampleStore)
        if (!before.jobs.has(jobId)) continue
        const result = reduce(before, { type: 'AdvanceTime', to: t })
        persistTransition(db, before, result)
      }
    },
  })
  const deps: AppDeps = {
    db,
    config,
    // 生产环境唯一一处选择调度策略。observe/enforce 只替换候选集合，粘性/负载均衡算法仍由
    // picker.ts 的同一实现负责；HTTP 路由不重新实现“怎么选 runner”。
    reduce,
    // runner↔manager 反向隧道（#54）——进程内单例，见 deps.ts 字段注释。
    tunnelRegistry,
    capabilitySigner,
    // CLI 分发（docs/design/24 §5.4）：公开下载端点的并发闸门。**进程内一个实例**，
    // 与 tunnelRegistry 同样经 deps 传下去（不要改成模块级全局：测试要能 setMax 把 429
    // 那条路径跑到，全局会让这个改动泄漏到同进程其它测试文件）。
    clientDownloads: new DownloadSemaphore(),
    // runner-telemetry-v1（T5）：进程内单例，同 tunnelRegistry 的理由——见
    // `lib/telemetry-sample-store.ts` 文件头。
    telemetrySampleStore,
    // T7：本次进程的启动时刻，只在这里设一次——见 `deps.ts` 该字段的文档。
    managerStartedAt,
    // T9：从 settings 表读取持久化开关，后续管理 API 写库时同步更新这个进程内投影。
    loadAwareSchedulingSettings,
    // 远程求助会话（docs/design/36 §7）：进程内单例，见 deps.ts 该字段的注释。
    // **不传 `now`**：生产用系统时钟（`lib/time.ts`）。测试要控制时间时走
    // `vi.useFakeTimers()` + `vi.setSystemTime()`——它替换的是 `Date.now` 本身，
    // 对这里和 `tickIntervalMs` 那条定时器**同时**生效（只把时钟往前拨而不推进定时器，
    // 会得到一个"时间到了但 tick 没跑"的假象，那是测试自己制造出来的问题，不是实现的）。
    debugSessionRegistry: new DebugSessionRegistry(db),
    alertSettings,
    webhookDispatcher,
    alertWatcher,
    jobEventBus,
  }

  const app = new Hono()
  app.onError(handleError)

  // 全局请求体大小上限（reviewer 的失败路径审计发现的真实缺口，见 lib/constants.ts 的
  // MAX_REQUEST_BODY_BYTES 注释）。挂在最外层、路由挂载之前——超限时 `hono/body-limit`
  // 会在读满 maxSize 那一刻就短路，不会先把整个超大 body 读进内存再判断。`/healthz` 走的是
  // GET、没有请求体，这条中间件对它是无操作，不用单独排除。
  //
  // 【唯一豁免：POST /v1/reports】客户端日志上传的包体上限是 200MB（用户拍板值），本来就
  // 比全局这道闸大两个数量级——它不是"某个 JSON 意外变大了"，是这条路由的正常工作量。豁免
  // 不等于不限：那条路由自己**边写盘边计数**，超过 REPORT_MAX_BYTES 立即中止并删掉半截
  // 文件（见 lib/report-store.ts 的 writeReportStream），全程不把 body 读进内存，比全局
  // body-limit 的保护更强而不是更弱。**豁免写在这里而不是靠"把路由挂在中间件之前"**——
  // 后者依赖 Hono 的注册顺序语义，是一种看不出意图的隐式豁免，下一个人重排 app.route()
  // 就会静默地把 200MB 的上传打回 413。
  // 【第二条豁免：PUT /v1/admin/client-releases/:version/:platform】CLI 发布的 gzip 本体
  // （docs/design/24 §5.5）。这条路由正常工作量就是十几到几十 MiB，5 MiB 的全局闸会把每一次
  // 真实上传都打成 413，而 413 长得跟"凭据错了/版本冲突"一样是"CI 红了"，很容易被去查凭据。
  //
  // 🔴 **判据是"方法 + 精确路径形状"，不是前缀**。同一前缀下的 finalize/activate/yank/restore
  // 请求体都很小，**必须继续被全局 5 MiB 上限保护**（§5.5 点名的漏法：因为都挂在 /v1/admin
  // 下面就把它们一并放宽了）。这里用双保险而不是任一：
  //   ① 方法必须是 PUT —— 那四条转换全是 POST，光这一条就把它们排除在豁免之外；
  //   ② 形状必须是 `…/<version>/<platform>` 恰好两段，且第二段在 `KNOWN_CLIENT_RELEASE_PLATFORMS`
  //      白名单里 —— 挡住"`PUT /v1/admin/client-releases/0.9.6/finalize`（假想的新 endpoint）
  //      顺带被豁免"这类将来才会出现的问题，代价是一行 includes。
  //      ⚠️ 用 `KNOWN` 而不是 `REQUIRED`：这里判的是"这是不是一个上传端点的路径"，
  //      与"这个版本齐不齐"无关。用 REQUIRED 会让 linux-aarch64 的包**穿不过 5 MiB 全局闸**，
  //      现象是 CI 上传 413，而 error message 不会提到平台白名单。
  // 豁免不等于不限：这条路由自己边写边计数，超过 CLIENT_RELEASE_MAX_BYTES 立即中止并删掉
  // .incoming（见 lib/client-release-store.ts 的 stageIncoming），比全局闸更强而不是更弱。
  const clientReleasePutPath = /^\/v1\/admin\/client-releases\/[^/]+\/([^/]+)$/
  const isClientReleaseUpload = (path: string): boolean => {
    const m = clientReleasePutPath.exec(path)
    return m !== null && (KNOWN_CLIENT_RELEASE_PLATFORMS as readonly string[]).includes(m[1]!)
  }
  const pluginReleasePutPath = /^\/v1\/admin\/plugins\/[a-z0-9][a-z0-9_-]{0,31}\/releases\/[^/]+\/([^/]+)$/
  const isPluginReleaseUpload = (path: string): boolean => {
    const m = pluginReleasePutPath.exec(path)
    return m !== null && (KNOWN_CLIENT_RELEASE_PLATFORMS as readonly string[]).includes(m[1]!)
  }
  const globalBodyLimit = bodyLimit({
    maxSize: MAX_REQUEST_BODY_BYTES,
    onError: (c) => errorJson(c, 'TOO_LARGE', `请求体超过 ${MAX_REQUEST_BODY_BYTES} 字节上限`),
  })
  app.use('*', async (c, next) => {
    if (c.req.method === 'POST' && c.req.path === '/v1/reports') return next()
    if (c.req.method === 'PUT' && isClientReleaseUpload(c.req.path)) return next()
    if (c.req.method === 'PUT' && isPluginReleaseUpload(c.req.path)) return next()
    return globalBodyLimit(c, next)
  })

  // #58：header 是跨严格 JSON DTO 的向后兼容观察通道。旧 runner 忽略它，故不改变旧 body。
  app.use('/v1/*', async (c, next) => {
    await next()
    for (const [name, value] of Object.entries(managerProtocolHeaders())) c.header(name, value)
  })
  // Native v2 协商 header 与 Docker v1 baseline 完全分离。旧 v1 client 不会看见这些字段，native
  // runner 则能在 register/heartbeat/next/status/result 每一跳验证 N/N-1 revision 交集。
  app.use('/v2/*', async (c, next) => {
    await next()
    for (const [name, value] of Object.entries(managerNativeProtocolHeaders())) c.header(name, value)
  })

  // 无鉴权（docs/manager/06「GET /healthz 无鉴权」），SELECT 1 才算 ok。
  //
  // version/commit（2026-09-15）：构建期注入的只读元信息，管理页用它显示
  // `manager <version> · <commit>`（侧边栏底部 + job 详情页头部）。**挂在这里而不是新开一个
  // 端点**——/healthz 本来就是"所有客户端都会探测"的那一个（client、runner、e2e stack、
  // smoke 脚本都打它），加两个恒定字段不改变任何既有探针的语义，也不引入第二个要维护的
  // 公开端点；新端点则要重新决定鉴权（无鉴权 = 又多一个公开放口，带鉴权 = 未登录的管理页
  // 看不到版本）。两个字段**在 ok 与 degraded 两支里都给**：manager 降级时"这是哪个版本"
  // 恰恰是最需要知道的信息。
  app.get('/healthz', (c) => {
    const build = {
      version: config.managerVersion ?? BUILD_INFO_FALLBACK.version,
      commit: config.managerCommit ?? BUILD_INFO_FALLBACK.commit,
    }
    try {
      db.$client.prepare('select 1').get()
      return c.json({ status: 'ok' as const, db: 'ok' as const, ...build })
    } catch {
      return c.json({ status: 'degraded' as const, db: 'error' as const, ...build }, 503)
    }
  })

  app.route('/v1/runners', runnersRoute(deps))
  app.route('/v1/runners', projectRunnersRoute(deps))
  // D 档 T20：workspaces/report 独立挂 /v1/workspaces（文档规范路径，不能塞 runnersRoute 的
  // /v1/runners 前缀——否则 runner 调的 /v1/workspaces/report 会 404，见 runners.ts 注释）。
  app.route('/v1/workspaces', workspacesReportRoute(deps))
  // D 档 T07：Endpoint challenge/bind（与 devices/runners 注册同一 base path，路径不同）。
  app.route('/v1/devices', deviceNetworkRoute(deps))
  app.route('/v1/runners', runnerNetworkRoute(deps))
  app.route('/v1/runners', runnerTelemetryRoute(deps))
  // D 档 T09：workspace capability + job capability + Relay 准入。
  app.route('/v1/network', networkCapabilitiesRoute(deps))
  app.route('/v1/builds', buildNetworkRoute(deps))
  app.route('/internal/iroh-relay', relayAccessRoute(deps))
  // 跟上面 runnersRoute 分开挂载但共用 /v1/runners 前缀——`tunnelRoute` 的 WS 升级语义
  // 跟 register/heartbeat/jobs-next 的请求-响应语义不是同一类，独立文件更清楚（见
  // routes/tunnel.ts 文件头），挂载路径上仍然属于同一批"runner → manager"的入口。
  app.route('/v1/runners', tunnelRoute(deps))
  app.route('/v1/builds', buildsRoute(deps))
  app.route('/v1/jobs', jobsRoute(deps))
  app.route('/v1/reservations', reservationsRoute(deps))
  app.route('/v1/auth', authRoute(deps))
  // 客户端日志上传（2026-08-27）。`/v1/jobs` 上挂第二个 router：跟 jobsRoute（runnerAuth）
  // 同前缀但鉴权不同（projectAuth），同 runnersRoute+tunnelRoute 的既有做法。
  app.route('/v1/reports', reportsRoute(deps))
  app.route('/v1/jobs', jobReportsRoute(deps))
  // 远程求助会话（docs/design/36 §7.1）。**单独一条前缀**，不挂在 /v1/runners 或 /v1/jobs
  // 下面：它的三个端点里有两个是"无 token / 另一套请求头"的 WS 入口，与既有各前缀的鉴权
  // 形状都不相同，混挂会让那两处看起来像"忘了加鉴权"。
  app.route('/v1/debug/sessions', debugSessionsRoute(deps))

  // macOS native v2：独立挂载，绝不修改 /v1 的 JobSpec/Heartbeat wire。
  app.route('/v2/native-builds', nativeBuildsRoute(deps))
  app.route('/v2/runners', nativeRunnersRoute(deps))
  app.route('/v2/jobs', nativeJobsRoute(deps))

  // CLI 分发（docs/design/24 §四）。**公开的三条**挂在 /v1/client，与 /v1/builds 等平级，
  // 不走任何鉴权中间件（§二.2 已拍板：还没 clone 任何项目的机器也要能 curl 装）。
  app.route('/v1/client', clientReleaseRoute(deps))
  // **发布面**：另一条前缀 /v1/admin/client-releases，release token 鉴权（路由内部 app.use）。
  app.route('/v1/admin/client-releases', adminClientReleaseRoute(deps))
  // **管理页**：同一批 service 函数的第二组入口，只认登录会话；发布凭据的发行也在这里。
  app.route('/api/client-releases', apiClientReleasesRoute(deps))
  app.route('/api/release-tokens', apiReleaseTokensRoute(deps))
  // 远端插件中心（docs/design/47 §3.3）：公开只读面 / 发布管理面 / 管理页会话面
  app.route('/v1/plugins', pluginsRoute(deps))
  app.route('/v1/admin/plugins', adminPluginsRoute(deps))
  app.route('/api/plugins', apiPluginsRoute(deps))

  // /api/* —— 管理页专用，cookie 会话鉴权，与上面各路由按需使用的 Bearer 鉴权完全独立
  // （docs/manager/02-API设计.md 第三组开头）；/v1/client 是公开下载例外。
  app.route('/api/session', apiSessionRoute(deps))
  app.route('/api/dashboard', apiDashboardRoute(deps))
  app.route('/api/jobs', apiJobsRoute(deps))
  app.route('/api/runners', apiRunnersRoute(deps))
  app.route('/api/runner-telemetry', apiRunnerTelemetryRoute(deps))
  app.route('/api/settings', apiSettingsRoute(deps))
  app.route('/api/workspaces', apiWorkspacesRoute(deps))
  app.route('/api/tokens', apiTokensRoute(deps))
  app.route('/api/projects', apiProjectsRoute(deps))
  app.route('/api/relays', apiRelaysRoute(deps))
  app.route('/api/reports', apiReportsRoute(deps))
  app.route('/api/webhooks', apiWebhooksRoute(deps))
  app.route('/api/alerts', apiAlertsRoute(deps))
  app.route('/api/public/subscriptions', apiPublicSubscriptionsRoute(deps))

  // 返回 deps 而不只是 app——runner↔manager 反向隧道（#54）的测试需要直接拿到
  // `deps.tunnelRegistry`（模拟"manager 想代理一次请求"这一半，WS 路由本身只覆盖"runner
  // 连过来注册会话"那一半），单靠 `app.request()`/真实 HTTP 客户端够不着这个内部状态。
  return { app, deps }
}
