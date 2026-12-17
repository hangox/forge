// manager/schema/common.ts
//
// 协议的单一真相源（zod）——公共基础类型。
// 命名一律 camelCase（全局冻结约定，见 docs/design/02 与 docs/testing/01）。
// 时间/容量字段必须带单位后缀：*At（UTC 毫秒）、*Bytes、*Seconds、*Pct（testing/01 §8.4）。

import { z } from 'zod'

// ─────────────────────────────────────────────
// ID：前缀 + 不透明字符串（nanoid 等），只校验前缀与字符集，不锁长度
// ─────────────────────────────────────────────
const idWithPrefix = (prefix: string) =>
  z.string().regex(new RegExp(`^${prefix}_[A-Za-z0-9_-]+$`), {
    message: `must start with "${prefix}_"`,
  })

export const projectId = idWithPrefix('prj')
export const runnerId = idWithPrefix('run')
export const jobId = idWithPrefix('job')
export const tokenId = idWithPrefix('tok')
export const reservationId = idWithPrefix('rsv')
export const executionId = idWithPrefix('exe')

// ─────────────────────────────────────────────
// 时间与容量：全部裸数值，单位由字段名后缀承载
// ─────────────────────────────────────────────
export const timestampMs = z.number().int().nonnegative()
export const percentage = z.number().min(0).max(100)
// 0~1 的比率（successRate7d/queueWaitRatio7d/runnerSwitchRatio7d 这类占比指标）——与 percentage 是两个不同的量纲，
// 不要混用：percentage 是"每 100 为满"，ratio 是"每 1 为满"。
export const ratio = z.number().min(0).max(1)
export const bytesCount = z.number().int().nonnegative()
export const secondsCount = z.number().int().nonnegative()

// ─────────────────────────────────────────────
// Job 状态机：11 个值（manager/01-数据模型.md「Job 状态机」）
// ─────────────────────────────────────────────
export const jobStatus = z.enum([
  'waiting',
  'leased',
  'syncing',
  'ready',
  'queued',
  'assigned',
  'running',
  'succeeded',
  'failed',
  'expired',
  'canceled',
])
export type JobStatus = z.infer<typeof jobStatus>

export const terminalJobStatuses = ['succeeded', 'failed', 'expired', 'canceled'] as const

export const syncMode = z.enum(['incremental', 'full', 'git-base', 'none'])

// job.errorCode：终态时机器可判的失败原因（manager/01 「结果」段）
// 与 HTTP 错误响应的 `code`（见 errors.ts）是不同的命名空间，不得混用。
export const jobErrorCode = z.enum([
  'RUNNER_RESTARTED',
  'EXECUTION_LOST',
  'LEASE_EXPIRED',
  'IMAGE_FAILED',
  'NO_ARTIFACT',
  // 构建流量中继（#36）——legacy WS relay 时代的错误码。T29 退役 legacy WS relay 后 runner
  // 不再返回这两个码（协议层面保留、不动 schema，见 13-07 T29），「为什么不静默退化」的
  // 权威解释已迁到下面 NETWORK_SESSION_REQUIRED 那条注释（原 crate::relay 模块头文档已随 T29 删除）。
  'RELAY_TIMEOUT',
  'RELAY_LISTEN_FAILED',
  // D 档 T23/T29（13-04 §14.3 + 门禁四轮复核）——构建声明 relay（spec.relay.enabled=true）但拿不到
  // 可用 proxy.tcp session（runner Iroh 未启用 / client 未连 / capability 不含 proxy.tcp / 起代理
  // 失败）时让构建直接失败，不再区分 prefer/required。这是「不静默退化成不带中继运行」的
  // 当前唯一落地：T29 曾把 prefer 的降级语义放宽成「本次构建不起代理直连」，被门禁复核指出
  // 会产出一个「绿色但依赖来源不对」的构建产物（本该走内网 Nexus 的依赖静默从公网解析成功），已修回。
  'NETWORK_SESSION_REQUIRED',
  // 2026-08-28（workspace 属主生产缺陷）：runner 在 `docker run` 之前对 workspace 源码目录做
  // 真实可写性探针（以容器 --user 身份创建/删除哨兵文件），写不进去就在启动容器之前判
  // failed 并上报这个码——代替之前 Gradle 抛的那句完全不像权限问题的
  // "Failed to create parent directory '/srv/forge/ws/.../src/.gradle'"。它是纯新增一个
  // 错误码、未动任何旧 DTO 的 baseline 合法演进（同 2026-08-24 T23 补 NETWORK_SESSION_REQUIRED）。
  'WORKSPACE_NOT_WRITABLE',
])

// TODO M0 遗留（2026-08-29）：终态应含 'project'（db 层 kind 枚举有它）——
// 目前 protocol schema 侧不需要 project token 的 kind 校验（project token 的
// 校验在 authVerify.res 的 kind=project 里），先不补，记进下一 tag 的清理清单。
export const tokenKind = z.enum(['bootstrap', 'runner', 'page'])
export const tokenRole = z.enum(['admin', 'readonly'])


export const runnerPhase = z.enum(['image-build', 'running', 'collecting'])
export type RunnerPhase = z.infer<typeof runnerPhase>

    // ─────────────────────────────────────────────
    // Native v2（macOS/Xcode）协议：完全独立于 v1 Docker 控制合同。
    // 这些枚举只进入 `/v2/*` 的 schema，绝不加入 v1 JobSpec/Heartbeat，避免生产 Android runner
    // 因未知字段或枚举值拒绝旧控制面报文。
    // ─────────────────────────────────────────────
    export const nativeExecutorKind = z.enum(['native'])
    export type NativeExecutorKind = z.infer<typeof nativeExecutorKind>

    export const nativeTarget = z.enum([
      'ios.preflight',
      'ios.simulator-build',
      'ios.unsigned-device-build',
      'ios.device-build',
      'ios.archive',
      'ios.export-development',
    ])
    export type NativeTarget = z.infer<typeof nativeTarget>

    export const nativeSimulatorHostArch = z.enum(['arm64', 'x86_64'])
    export type NativeSimulatorHostArch = z.infer<typeof nativeSimulatorHostArch>

    export const nativeJobStatus = z.enum(['waiting', 'leased', 'assigned', 'running', 'succeeded', 'failed', 'canceled'])
    export type NativeJobStatus = z.infer<typeof nativeJobStatus>

    export const nativeJobErrorCode = z.enum(['RUNNER_ENV_CHANGED', 'RUNNER_UNAVAILABLE', 'NATIVE_AUTHORIZATION_REVOKED'])
    export type NativeJobErrorCode = z.infer<typeof nativeJobErrorCode>

// runner 上报 phase 的**入参**值域：故意不用上面的 enum 校验。滚动升级期间新 runner
// 可能比 manager 先升级、上报一个 manager 还不认识的新 phase 值——用 enum 会让 zod 直接
// 拒绝整个请求（heartbeat/postJobStatus 400），这是常态混部窗口不该有的代价。
// 未知值在消费侧（manager/src/lib/runner-phase.ts::normalizeRunnerPhase）记 info 日志
// 后归一化为 null，不在这里、也不在 DB 层做值域校验——这样"合法的新值"（升级窗口）和
// "真正的错误值"（如 typo）都能通过校验层，差别只在有没有被记下来，而不是被吞掉。
export const runnerPhaseInput = z.string()
export type RunnerPhaseInput = z.infer<typeof runnerPhaseInput>

// POSIX mode：十进制表示的权限位，仅低 9 位（testing/01：拒绝超出 0o777 或含 0o7000 的 setuid/setgid/sticky）
export const posixMode = z.number().int().min(0).max(0o777)

// ─────────────────────────────────────────────
// 三段 stats：各自唯一填写方（manager/01「三段 stats」）
// ─────────────────────────────────────────────
// 【2026-08-28 调度可观测性】allocationStats 新增两个**可选**字段（preferredRunnerId /
// allocationReason）——把"为什么派这台"带出来，用户不用猜"是不是没给我优先机器"。可选是
// 兼容要求，两个方向都要过：
//   - 新 manager → 旧 client：旧 client 没这两个字段，serde 默认忽略未知结构体字段（typify
//     不加 deny_unknown_fields），不会崩——跟加枚举值不同（枚举值才是会崩的那类，见
//     WORKSPACE_NOT_WRITABLE 那次事故）；
//   - 旧数据/回滚 manager：DB 里的旧行没有这两个键，可选让 zod/typify 解析照常通过。
// 字段属于 JobSummary/BuildSnapshot（client/web 消费），**不在 RUNNER_CONTROL_SCHEMA_NAMES**
// 里（那是 JobSpec/Heartbeat 等 runner 控制合同），不牵动 baseline digest——但每次动
// 协议 schema 都必须跑 schema:generate 后 diff _protocol.json 实证一次，不靠记忆。
export const allocationStats = z.object({
  sticky: z.boolean(),
  coldStart: z.boolean(),
  candidateCount: z.number().int().nonnegative(),
  /** 当时的首选 runner 是谁（粘性想要的那台）——**即使没选中它也记录**：命中时 = 最终
   * 派发的那台；改派时这里是"本来想给你哪台"，用户问"为什么不是我常用的那台"就有答案。 */
  preferredRunnerId: z.string().nullable().optional(),
  /** 为什么派这台——与 picker.ts 的代码分支一一对应，见 allocationReason 的注释。 */
  allocationReason: z.enum([
    'sticky-hit',
    'preferred-queued',
    'preferred-busy',
    'preferred-suspect',
    'preferred-unavailable',
    'no-history',
  ]).nullable().optional(),
})
export type AllocationStats = z.infer<typeof allocationStats>

/** 调度改派原因（AllocationStats.allocationReason 的枚举值说明，写给读日志/管理页的人）：
 *   - sticky-hit：首选可用且空闲，粘性命中（没换机器）。
 *   - preferred-queued：全体候选都忙，仍派给首选排队等它（没换机器，sticky=true）。
 *   - preferred-busy：首选正忙，负载均衡改派了别的机器。
 *   - preferred-suspect：首选最近一次在该 project 上是 runner 侧失败（见 picker.ts
 *     RUNNER_SIDE_ERROR_CODES——IMAGE_FAILED/RUNNER_RESTARTED/EXECUTION_LOST/
 *     WORKSPACE_NOT_WRITABLE 或 neverStarted），粘性被降级，改派。
 *   - preferred-unavailable：首选不在候选里（离线/协议不兼容/能力不足/正给该 project 跑
 *     活跃 job），改派。
 *   - no-history：该 project 没有历史分配记录，直接负载均衡（首次构建的常态）。 */
export const allocationReason = z.enum([
  'sticky-hit',
  'preferred-queued',
  'preferred-busy',
  'preferred-suspect',
  'preferred-unavailable',
  'no-history',
])
export type AllocationReason = z.infer<typeof allocationReason>

export const syncStats = z.object({
  mode: syncMode,
  bytes: bytesCount,
  files: z.number().int().nonnegative(),
  gitBundleBytes: bytesCount.optional(),
})
export type SyncStats = z.infer<typeof syncStats>

export const executionStats = z.object({
  imageBuilt: z.boolean(),
  durationMs: z.number().int().nonnegative(),
  logWatchHits: z.number().int().nonnegative().optional(),
  /** #62：这次执行的日志是否触达了 runner 的 max_log_bytes 落盘上限而被截断（本地文件
   * 提前停写，SSE/stdout 两路不受影响）——可选字段，跟 logWatchHits 同一个理由：老版本
   * runner 不填这个字段时不应该校验失败。 */
  logTruncated: z.boolean().optional(),
})
export type ExecutionStats = z.infer<typeof executionStats>

// ─────────────────────────────────────────────
// 产物拉取观测（docs/design/20）：纯 client→manager 观测枚举，不进任何 runner control
// contract，不牵动 baseline digest（digest 只覆盖 RUNNER_CONTROL_SCHEMA_NAMES）。
//
// 这些是稳定枚举值（testing/01 冻结约定：避免把动态错误文本落库）。值域与 client 侧
// （crates/forge-client/src/pull/observation.rs）的 as_str() 逐值对齐，两端同步发。
// ─────────────────────────────────────────────

// 一次 pull 调用的触发来源：`forge run` 成功后的自动拉取 vs 独立 `forge pull`。
export const pullTrigger = z.enum(['auto', 'manual'])
export type PullTrigger = z.infer<typeof pullTrigger>

// 一次 pull 的整体结果。partial-failed 表达"多个产物里至少一个失败"，不是退化成单个退出码。
export const pullSessionStatus = z.enum(['succeeded', 'partial-failed', 'failed'])
export type PullSessionStatus = z.infer<typeof pullSessionStatus>

// 单个 artifact 的传输模式：delta 差量成功 / full 直接全量 / fallback-full 尝试差量后退回全量。
export const pullMode = z.enum(['delta', 'full', 'fallback-full'])
export type PullMode = z.infer<typeof pullMode>

// 单个 artifact 尝试的成败。
export const pullOutcome = z.enum(['succeeded', 'failed'])
export type PullOutcome = z.infer<typeof pullOutcome>

// 差量回退原因（fallback-full 时填写；直接 full/delta 为 null）。
//
// ⚠️ 值域不是「与 orchestrate.rs FallbackReason::as_str() 一致」——那只有 4 个（no_cache/
// range_unsupported/too_many_changed/checksum_mismatch）。`infra_error`/`write_failed` 是
// cli/pull.rs 的 try_apk_delta 额外产生的两个字面量（差量探测基础设施错误 / 差量落盘失败），
// FallbackReason 枚举里没有。两者**并集**才是 client 真实能吐出的全部 reason，这里按并集冻结
// （dev-core 草稿注释声称"一致"，已核实为不准确，改掉）。
export const pullFallbackReason = z.enum([
  'no_cache',
  'range_unsupported',
  'too_many_changed',
  'checksum_mismatch',
  'infra_error',
  'write_failed',
])
export type PullFallbackReason = z.infer<typeof pullFallbackReason>

// 失败阶段：机器可判的粗粒度阶段（对应 §3.2 的真实分支 + §7.1 的 pre-artifact 三值），
// 不给调用方自由文本。`artifact_gone` 单列（它不是网络重试问题，下一步动作是"重新构建"）。
export const pullFailureStage = z.enum([
  'transport_setup', // 建立传输失败（select_transport）
  'query_failed', // 查询 job 失败（manager 网络失败/结构化拒绝）
  'snapshot_error', // snapshot 异常（缺 secret/runner/artifacts）
  'network', // 下载请求/响应流中断
  'local_disk', // 本机 tmp/write/flush/rename 失败
  'integrity', // sha256 不匹配
  'rejected', // 远端结构化拒绝（非 ARTIFACT_GONE 的其它 Rejected）
  'artifact_gone', // 产物已随 workspace/retention 回收
])
export type PullFailureStage = z.infer<typeof pullFailureStage>

// 失败稳定码：同阶段内的机器可判原因。避免把动态错误文本落库（§12.1 #5）。
export const pullFailureCode = z.enum([
  'transport_setup_failed',
  'snapshot_invalid',
  'request_failed',
  'stream_failed',
  'disk_write_failed',
  'permission_denied',
  'integrity_mismatch',
  'artifact_gone',
  'rejected',
  'infra_error',
])
export type PullFailureCode = z.infer<typeof pullFailureCode>

// ─────────────────────────────────────────────
// 网络路径观测（docs/design/20 §4.5）：session 级有界路径摘要。
//
// 【先讲意图】`path_kind = ip|relay` 会把两条吞吐差 21 倍的 overlay 说成同一条路（2026-08-31
// 真实事故），所以路径证据的最小单位必须是 `{localIp, remoteIp/relayUrl, interfaceName,
// selected}`。这些是客户端自报诊断事实（同 hostname/clientEndpointId 信任级），manager 只
// 校验形状/长度，不据此做授权/调度/安全判断（§4.5 #7）。
//
// 【为什么 kind 用 string 不用封闭 enum】kind 是诊断词条（当前发 ip/relay/http），未来新增
// transport 若收紧成 enum 会让旧页面整段 parse 失败（§4.5）。IP 只作事实保存，**不从网段
// 硬编码推导 ZeroTier/Tailscale 品牌**（§4.5 #5）。
//
// 【精确上限不是"合理长度"（§4.5 表格，e644646）】这些约束既防损坏 client 把矛盾事实写进
// 页面，也限制持 project token 的调用方把单条 append-only session 膨胀到全局 5MiB body 上限。
// 未知未来 kind 只校验通用长度/selected，**不强套 ip/relay 专属字段**。
// ─────────────────────────────────────────────

/** 路径身份（去重/相邻判定的键）：kind + 四个地址/接口字段。selected 恒 true、rtt 会漂移，
 * 不参与身份。 */
function pullPathIdentity(s: {
  kind: string
  localIp: string | null
  remoteIp: string | null
  relayUrl: string | null
  interfaceName: string | null
}): string {
  return [s.kind, s.localIp ?? '', s.remoteIp ?? '', s.relayUrl ?? '', s.interfaceName ?? ''].join('\0')
}

/** kind 与专属字段的交叉不变量（§4.5 表格）——未知 kind 不强套 ip/relay 专属字段。 */
function refinePathKindInvariants(
  s: { kind: string; localIp: string | null; remoteIp: string | null; relayUrl: string | null; interfaceName: string | null },
  ctx: z.RefinementCtx,
): void {
  if (s.kind === 'ip') {
    if (s.remoteIp === null) ctx.addIssue({ code: 'custom', message: 'kind=ip 时 remoteIp 必填', path: ['remoteIp'] })
    if (s.relayUrl !== null) ctx.addIssue({ code: 'custom', message: 'kind=ip 时 relayUrl 必须为 null', path: ['relayUrl'] })
  } else if (s.kind === 'relay') {
    if (s.relayUrl === null) ctx.addIssue({ code: 'custom', message: 'kind=relay 时 relayUrl 必填', path: ['relayUrl'] })
    if (s.localIp !== null || s.remoteIp !== null || s.interfaceName !== null) {
      ctx.addIssue({ code: 'custom', message: 'kind=relay 时 localIp/remoteIp/interfaceName 必须为 null', path: ['localIp'] })
    }
  }
}

// 单条候选路径的原始形状（kind 交叉不变量在 pullNetworkPathSample 与选中事件两条链路上分别挂，
// 共用这份形状 + 同一个 refine 函数，避免两处漂移）。
const pullNetworkPathSampleShape = z.object({
  kind: z.string().min(1).max(32),
  localIp: z.string().ip().max(64).nullable(),
  remoteIp: z.string().ip().max(64).nullable(),
  relayUrl: z.string().url().max(2048).nullable(),
  // 操作系统里拥有 localIp 的接口名（如 feth323/utun4/tailscale0/zt7nnjodol）。查不到或不
  // 唯一时为 null；不允许按网段猜（§4.5 #5）。256 上限给 Windows adapter/GUID 留空间。
  interfaceName: z.string().min(1).max(256).nullable(),
  selected: z.boolean(),
  rttMs: z.number().int().min(0).max(3_600_000).nullable(),
})

// 单条候选路径。relay 路径填 relayUrl、两 IP 为 null；IP 路径反之（§4.5 表格）。
export const pullNetworkPathSample = pullNetworkPathSampleShape.superRefine(refinePathKindInvariants)
export type PullNetworkPathSample = z.infer<typeof pullNetworkPathSample>

// 选中事件里的 path：selected 必须是 literal true（§4.5 表格：不是任意 boolean）。
const pullSelectedPathSample = pullNetworkPathSampleShape
  .extend({ selected: z.literal(true) })
  .superRefine(refinePathKindInvariants)

// 一次「选中路径身份真正变化」事件（连续重复 Selected 不算变化）。path.selected 恒为 literal true。
export const pullSelectedPathEvent = z.object({
  // 相对本条 path tracker 建立的 monotonic 毫秒；最多 24h，超过即拒绝、不截断成假时间。
  observedAtMs: z.number().int().min(0).max(86_400_000),
  path: pullSelectedPathSample,
})
export type PullSelectedPathEvent = z.infer<typeof pullSelectedPathEvent>

// session 级有界路径摘要（§4.5）：finalPaths 每条都带 selected（正常最多一条 true）；
// selectedHistory 是**纯切换事件日志**（⑨：不掺快照的「初始选中」，因为 subscribe() 与
// paths() 非原子、快照 selected 不可证明为初始），保留第一条 + 最新 15 条；
// selectedChangeCount 记完整总数不因截断变小；missedEventCount>0 或 truncated=true 表示
// 「路径历史不完整」，不得显示成「未切换」。
export const pullNetworkPathSummary = z
  .object({
    // 当前发 iroh / http；诊断展示字段，不作为业务分支合同。
    transportKind: z.string().min(1).max(32),
    finalPaths: z.array(pullNetworkPathSample).max(16),
    selectedHistory: z.array(pullSelectedPathEvent).max(16),
    selectedChangeCount: z.number().int().min(0).max(1_000_000),
    missedEventCount: z.number().int().min(0).max(1_000_000),
    truncated: z.boolean(),
  })
  .superRefine((s, ctx) => {
    // selected 最多一条 true；允许 0 条（当前选路未知，§4.5 #1）。
    const selectedCount = s.finalPaths.filter((p) => p.selected).length
    if (selectedCount > 1) {
      ctx.addIssue({ code: 'custom', message: `finalPaths.selected 最多一条 true，实际 ${selectedCount} 条`, path: ['finalPaths'] })
    }
    // finalPaths 路径身份不得重复（排序不是去重手段，§4.5 表格）。
    const seenIds = new Set<string>()
    for (let i = 0; i < s.finalPaths.length; i++) {
      const id = pullPathIdentity(s.finalPaths[i]!)
      if (seenIds.has(id)) {
        ctx.addIssue({ code: 'custom', message: `finalPaths 路径身份重复（第 ${i} 条）`, path: ['finalPaths'] })
        break
      }
      seenIds.add(id)
    }
    // history：observedAtMs 单调不降；相邻身份不得重复。
    for (let i = 0; i < s.selectedHistory.length; i++) {
      const ev = s.selectedHistory[i]!
      if (i > 0 && ev.observedAtMs < s.selectedHistory[i - 1]!.observedAtMs) {
        ctx.addIssue({ code: 'custom', message: 'selectedHistory 的 observedAtMs 必须单调不降', path: ['selectedHistory'] })
        break
      }
      if (i > 0 && pullPathIdentity(ev.path) === pullPathIdentity(s.selectedHistory[i - 1]!.path)) {
        ctx.addIssue({ code: 'custom', message: 'selectedHistory 相邻路径身份不得重复', path: ['selectedHistory'] })
        break
      }
    }
    // count 与 history 的关系（⑨：history 是纯切换日志、无初始条目）：完整时
    // selectedChangeCount == history.length；丢帧/截断时只能断言下界 >= history.length。
    const changeLowerBound = s.selectedHistory.length
    if (!s.truncated && s.missedEventCount === 0) {
      if (s.selectedChangeCount !== changeLowerBound) {
        ctx.addIssue({
          code: 'custom',
          message: `未截断且无丢帧时 selectedChangeCount 必须等于 history.length=${changeLowerBound}，实际 ${s.selectedChangeCount}`,
          path: ['selectedChangeCount'],
        })
      }
    } else if (s.selectedChangeCount < changeLowerBound) {
      ctx.addIssue({
        code: 'custom',
        message: `selectedChangeCount 必须 >= history.length=${changeLowerBound}，实际 ${s.selectedChangeCount}`,
        path: ['selectedChangeCount'],
      })
    }
    // HTTP：finalPaths/history 必须空、两个 count 必须 0、truncated=false（§4.5 表格）。
    if (s.transportKind === 'http') {
      if (s.finalPaths.length > 0 || s.selectedHistory.length > 0) {
        ctx.addIssue({ code: 'custom', message: 'transportKind=http 时 finalPaths/selectedHistory 必须为空', path: ['finalPaths'] })
      }
      if (s.selectedChangeCount !== 0 || s.missedEventCount !== 0) {
        ctx.addIssue({ code: 'custom', message: 'transportKind=http 时两个 count 必须为 0', path: ['selectedChangeCount'] })
      }
      if (s.truncated) {
        ctx.addIssue({ code: 'custom', message: 'transportKind=http 时 truncated 必须为 false', path: ['truncated'] })
      }
    }
  })
export type PullNetworkPathSummary = z.infer<typeof pullNetworkPathSummary>

// ─────────────────────────────────────────────
// camelCase 校验（testing/01 §4.1 的运行时版本，供 superRefine 内部自查复用）
// ─────────────────────────────────────────────
export const CAMEL_CASE_KEY = /^[a-z][A-Za-z0-9]*$/
