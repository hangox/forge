// manager/schema/protocol.ts
//
// manager↔runner 控制面的 curated contract 清单。它不是“所有 schema”的列表：只包含会被
// runner 直接请求或反序列化的 manager 控制面 DTO。这个集合会被 generate-schema.ts 编成
// `schema/_protocol.json`，Rust build.rs 再生成同一份 digest 常量。
//
// 【维护防线】不能只靠“有人记得加清单”：`protocol-coverage.test.ts` 会扫描所有带
// runnerAuth/bootstrapAuth 的 /v1 控制路由，要求每条路由都有一项 contract；新端点漏登记时
// CI 直接失败。每项声明的 schema 名也会校验存在于 schema registry，避免拼错字符串。

// 这三个整数都属于协议合同，不能散落在 generator、manager、runner 三处手写。digest 由下方
// schemas 自动派生；revision/min-peer/tunnel wire 仍是语义演进时明确抬升的人工声明。
export const CONTROL_PROTOCOL_REVISION = 1
export const CONTROL_PROTOCOL_MIN_PEER_REVISION = 1
export const TUNNEL_WIRE_VERSION = 1

// native 走独立 v2 wire，不能复用 Docker v1 的 revision/digest。两套 schema 可各自 N/N-1
// 演进，native header 缺失或 revision 区间不交集一律不得拿到 native job。
export const NATIVE_CONTROL_PROTOCOL_REVISION = 1
export const NATIVE_CONTROL_PROTOCOL_MIN_PEER_REVISION = 1

// D 档（Iroh 内置网络）数据面版本（13-01 第一节：协议拆三层，数据面当前值 = 1）。
// 与 CONTROL/TUNNEL 常量不同，它不是「人工声明的语义版本」——它直接被 Iroh 数据面 capability
// 名字 `iroh-data-v{n}` 引用，升版本等于换 capability 名，所以只允许在真正的 wire 破坏性
// 演进时抬升，不能随手改。
export const DATA_PLANE_WIRE_VERSION = 1
export const IROH_DATA_CAPABILITY = `iroh-data-v${DATA_PLANE_WIRE_VERSION}` as const

// 负载感知调度（docs/design/32 §四）的遥测通道版本。与 DATA_PLANE 同理：它直接被 capability
// 名字 `runner-telemetry-v{n}` 引用，升版本等于换能力名，**只允许在封套本身破坏性变化时抬升**
// （新增一种信号、一个 definition 都不算——那是数据，不是协议）。
export const TELEMETRY_WIRE_VERSION = 1
export const RUNNER_TELEMETRY_CAPABILITY = `runner-telemetry-v${TELEMETRY_WIRE_VERSION}` as const

// Runner 生命周期信号通道（`POST /v1/runners/shutting-down`）：独立 optional capability，
// 不进 baseline RUNNER_CONTROL_SCHEMA_NAMES，保证不改变生产既有 baseline digest。
export const LIFECYCLE_WIRE_VERSION = 1
export const RUNNER_LIFECYCLE_CAPABILITY = `runner-lifecycle-v${LIFECYCLE_WIRE_VERSION}` as const

// #74：控制面 per-job 能力注册表。名字遵循 `job.<feature>.<version>`，是「已知能力名」的单一真相源
// （经 generate-schema.ts 写进 `_protocol.json`，build.rs 再生成 Rust 常量，避免 manager/runner 两处
// 手写漂移）。这里只声明名字，不声明「哪台 runner 实现哪些」——runner 的实现集合由二进制编译期决定。
// 新增能力时在这里加名字，并在 lib/capabilities.ts 接好 job 侧「什么配置需要它」的派生。
export const CONTROL_CAPABILITIES = ['job.relay.client.v1', 'job.execution-plan.v1'] as const
export type ControlCapability = (typeof CONTROL_CAPABILITIES)[number]

export const RUNNER_CONTROL_CONTRACTS = [
  {
    routeFile: 'runners.ts',
    method: 'POST',
    path: '/register',
    schemas: ['RegisterRunnerRequest', 'RegisterRunnerResponse'],
    bindings: ['registerRunner'],
  },
  {
    routeFile: 'runners.ts',
    method: 'POST',
    path: '/heartbeat',
    schemas: ['HeartbeatRequest', 'HeartbeatResponse'],
    bindings: ['heartbeatSchema'],
  },
  {
    routeFile: 'runners.ts',
    method: 'GET',
    path: '/jobs/next',
    schemas: ['JobSpec'],
    bindings: [],
  },
  {
    routeFile: 'runners.ts',
    method: 'POST',
    // 相对 workspacesReportRoute 的路径（挂 /v1/workspaces 前缀 → 完整 /v1/workspaces/report）。
    // 2026-08-23 从 /workspaces/report 改：workspaces/report 从 runnersRoute（/v1/runners 前缀）移出
    // 独立成 workspacesReportRoute，否则 runner 调的 /v1/workspaces/report 会 404（见 runners.ts 注释）。
    path: '/report',
    schemas: ['ReportWorkspaceRequest'],
    bindings: ['reportWorkspace'],
  },
  {
    routeFile: 'auth.ts',
    method: 'POST',
    path: '/verify',
    schemas: ['AuthVerifyRequest', 'AuthVerifyResponse'],
    bindings: ['authVerify'],
  },
  {
    routeFile: 'jobs.ts',
    method: 'POST',
    path: '/:id/status',
    schemas: ['PostJobStatusRequest', 'PostJobStatusResponse'],
    bindings: ['postJobStatus'],
  },
  {
    routeFile: 'jobs.ts',
    method: 'POST',
    path: '/:id/result',
    schemas: ['PostJobResultRequest', 'PostJobResultResponse'],
    bindings: ['postJobResult'],
  },
  {
    routeFile: 'reservations.ts',
    method: 'POST',
    path: '/verify',
    schemas: ['VerifyReservationRequest', 'VerifyReservationResponse'],
    bindings: ['verifyReservation'],
  },
  // #54 隧道不是 JSON Schema 生成链的一部分，wire version 在 Rust/TS 手写二进制协议各自维护。
  { routeFile: 'tunnel.ts', method: 'GET', path: '/:id/tunnel', schemas: [], bindings: [] },
] as const

export const RUNNER_CONTROL_SCHEMA_NAMES = [...new Set(RUNNER_CONTROL_CONTRACTS.flatMap((contract) => contract.schemas))].sort()

// Native v2 是另一份版本化合同，不是 baseline 的 optional capability：它有独立 endpoint 和 DTO，旧
// Docker runner 根本不会请求或反序列化它。仍必须进入 protocol-coverage 的反向路由检查，避免新增
// native control 路由后 schema/binding 悄悄漏登记；但绝不能进入 RUNNER_CONTROL_SCHEMA_NAMES，
// 否则会无故改变生产 Docker v1 的 digest。
export const NATIVE_V2_RUNNER_CONTROL_CONTRACTS: readonly RunnerControlContract[] = [
  {
    routeFile: 'native.ts',
    method: 'POST',
    path: '/register',
    schemas: ['RegisterNativeRunnerRequest', 'RegisterNativeRunnerResponse'],
    bindings: ['registerNativeRunner'],
  },
  {
    routeFile: 'native.ts',
    method: 'POST',
    path: '/heartbeat',
    schemas: ['NativeHeartbeatRequest', 'NativeHeartbeatResponse'],
    bindings: ['nativeHeartbeat'],
  },
  {
    routeFile: 'native.ts',
    method: 'GET',
    path: '/next',
    schemas: ['NativeJobsNextResponse'],
    bindings: [],
  },
  {
    routeFile: 'native.ts',
    method: 'POST',
    path: '/:id/status',
    schemas: ['PostNativeJobStatusRequest', 'PostNativeJobStatusResponse'],
    bindings: ['postNativeJobStatus'],
  },
  {
    routeFile: 'native.ts',
    method: 'POST',
    path: '/:id/result',
    schemas: ['PostNativeJobResultRequest', 'PostNativeJobResultResponse'],
    bindings: ['postNativeJobResult'],
  },
]

export const NATIVE_V2_CONTROL_SCHEMA_NAMES = [...new Set(NATIVE_V2_RUNNER_CONTROL_CONTRACTS.flatMap((contract) => contract.schemas))].sort()

// D 档 T01（13-01 §3.1/§3.2）：optional Iroh 能力与 baseline 控制合同分开 digest。
//
// 【硬约束】Iroh 是可选新增能力：新增 optional capability 绝不允许改变 baseline digest，
// 否则 FORGE_PROTOCOL_COMPATIBILITY=enforce 会把所有旧 runner 一次性排除（重演 #58
// unknown field 让旧 peer 崩溃那类事故）。所以 optional 合同的 schema 列表**只能**进
// `OPTIONAL_RUNNER_CONTROL_CONTRACTS`，绝不能进 `RUNNER_CONTROL_SCHEMA_NAMES`。
//
// 【T09 现状】4 个 runner 控制合同全部填齐（parameters/challenge/endpoint/address）。network zod
// schema 是 T02 落的，challenge+endpoint 路由是 T07 落的、address+parameters 路由是 T09 落的
// （runner-network.ts）。optional digest 现已含 6 个 schema（NetworkParametersResponse +
// NetworkChallengeResponse + BindNetworkEndpoint 2 + UpdateNetworkAddress 2）。
//
// 【负载感知调度 T1 现状】`runner-telemetry-v1` 的 zod schema 已落在 schema/telemetry.ts 并注册进
// schema registry（TelemetryPlanResponse / TelemetrySamplesRequest / TelemetrySamplesResponse），
// 但**合同数组此刻仍为空**：protocol-coverage.test.ts 要求「声明的合同」与「真实 runnerAuth 路由」
// 逐项相等，而遥测的 manager 路由还没落地（T3/T4 上报、T5 接收）。⇒ 这是照 iroh 的先例走同一
// 条路（T01 空数组 → T02 落 schema → T07 路由与合同同批填），不是遗漏。**路由落地时必须同批
// 把两条合同填进这里**，否则 telemetry digest 覆盖不到封套 schema，封套的破坏性变化就没有任何
// 机器化拦阻。
//
// 【类型说明】显式给元素类型而不是 `as const`：空数组字面量在 `as const` 下元素类型坍缩成
// never，generate-schema.ts 就没法 flatMap 出 contract.schemas。`RunnerControlContract` 是
// baseline 合同的形状（非字面量联合），T02 填真实 contract 时漏字段会被 TS 直接拦住。
export type RunnerControlContract = {
  routeFile: string
  method: string
  path: string
  schemas: readonly string[]
  bindings: readonly string[]
}

/** optional capability 的名字集合：每个成员在 `_protocol.json.optionalCapabilities` 下有独立 digest。 */
type OptionalCapabilityName =
  | typeof IROH_DATA_CAPABILITY
  | typeof RUNNER_TELEMETRY_CAPABILITY
  | typeof RUNNER_LIFECYCLE_CAPABILITY

export const OPTIONAL_RUNNER_CONTROL_CONTRACTS: {
  [K in OptionalCapabilityName]: readonly RunnerControlContract[]
} = {
  [IROH_DATA_CAPABILITY]: [
    {
      routeFile: 'runner-network.ts',
      method: 'GET',
      path: '/me/network-parameters',
      schemas: ['NetworkParametersResponse'],
      bindings: [],
    },
    {
      routeFile: 'runner-network.ts',
      method: 'POST',
      path: '/me/network/challenge',
      schemas: ['NetworkChallengeResponse'],
      bindings: ['networkChallenge'],
    },
    {
      routeFile: 'runner-network.ts',
      method: 'PUT',
      path: '/me/network-endpoint',
      schemas: ['BindNetworkEndpointRequest', 'BindNetworkEndpointResponse'],
      bindings: ['bindNetworkEndpoint'],
    },
    {
      routeFile: 'runner-network.ts',
      method: 'PUT',
      path: '/me/network-address',
      schemas: ['UpdateNetworkAddressRequest', 'UpdateNetworkAddressResponse'],
      bindings: ['updateNetworkAddress'],
    },
  ],
  // T3（2026-09-10）：只填 **plan 这一条**——按调整后的边界，端点与实现同批交付；
  // POST /me/telemetry/samples 的端点、语义（去重/幂等）与消费方在 T5 一次做完，
  // 免得留下一个"ack 永远说 accepted"的端点（那会让 runner 丢弃本地唯一的一份数据）。
  //
  // 🔴 **这次填合同是被一条活体证据推着做的**：T3·补 给样本加了必填字段 `collectorEpoch`，
  // 而 `optionalCapabilities['runner-telemetry-v1'].digest` **前后完全一致**（仍是空合同列表
  // 的哈希 `sha256:4f53cda1…`，`schemas: []`）⇒ 封套被改了而 digest 毫无反应 ⇒ 合同不填，
  // digest 就覆盖不到封套，封套的破坏性变化**没有任何机器拦阻**。现在起它覆盖 TelemetryPlanResponse。
  //
  // 🔴 **边界（2026-09-10 实测补）**：覆盖是**按 schema 逐条成立，不是整体成立**——
  // 合同里声明了哪个 schema，digest 才覆盖哪个。实测：改 `TelemetryPlanResponse` 字段 ⇒ digest 变；
  // 改 `TelemetrySamplesRequest/Response` ⇒ **digest 不变**（它们的合同要等 T5）。
  // ⇒ 那段时间里样本封套（承载 status/value/collectorEpoch 四态语义）**无任何机器拦阻**。
  // 守卫在 `protocol-coverage.test.ts` 的「三态」用例：未覆盖未登记 ⇒ 红；已登记（带 reason/task）⇒ 绿；
  // **已覆盖却仍登记 ⇒ 红**（逼 T5 删登记，否则下次真漏了看不见）。
  // 🔴 **T5 落地：第二条合同同批填**（跟路由同一次提交）——这正是「端点、语义、消费方必须
  // 同批」那条纪律在这里的落点：不存在"合同先填、POST 还没写"或反过来的中间态。
  // 填完这条之后 telemetry digest 才真正覆盖到样本封套（status/value/collectorEpoch 四态
  // 语义所在的地方），`protocol-coverage.test.ts` 的三态守卫也会因此转绿——
  // `schema/__tests__/protocol-coverage.test.ts` 里 `TELEMETRY_CONTRACT_DEBT` 的两项
  // 同批删除，不留"已覆盖却仍登记"的红。
  [RUNNER_TELEMETRY_CAPABILITY]: [
    {
      routeFile: 'runner-telemetry.ts',
      method: 'GET',
      path: '/me/telemetry/plan',
      schemas: ['TelemetryPlanResponse'],
      bindings: [],
    },
    {
      routeFile: 'runner-telemetry.ts',
      method: 'POST',
      path: '/me/telemetry/samples',
      schemas: ['TelemetrySamplesRequest', 'TelemetrySamplesResponse'],
      bindings: ['telemetrySamples'],
    },
  ],
  [RUNNER_LIFECYCLE_CAPABILITY]: [
    {
      routeFile: 'runners.ts',
      method: 'POST',
      path: '/shutting-down',
      schemas: ['RunnerShuttingDownRequest', 'RunnerShuttingDownResponse'],
      bindings: ['runnerShuttingDown'],
    },
  ],
}
