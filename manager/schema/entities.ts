// manager/schema/entities.ts
//
// 线上实体：Runner / JobSummary / BuildSnapshot / Workspace / JobSpec / ArtifactInfo …
// 字段与 docs/manager/01-数据模型.md、docs/manager/02-API设计.md、docs/runner/02-API设计.md 一一对应。

import { z } from 'zod'
import {
  allocationStats,
  bytesCount,
  executionId,
  executionStats,
  jobErrorCode,
  jobId,
  jobStatus,
  nativeJobStatus,
  nativeSimulatorHostArch,
  nativeTarget,
  percentage,
  posixMode,
  projectId,
  reservationId,
  runnerId,
  runnerPhase,
  runnerPhaseInput,
  secondsCount,
  syncMode,
  syncStats,
  timestampMs,
  tokenRole,
} from './common.ts'

// ─────────────────────────────────────────────
// Runner（管理页面 + 注册响应会用到的公开形状）
// ─────────────────────────────────────────────

// /v1/builds 响应里嵌的精简 runner 引用——不暴露 workspaceRoot / epoch 等内部字段
export const runnerRef = z.object({
  id: runnerId,
  name: z.string().min(1),
  httpUrl: z.string().url(),
})
export type RunnerRef = z.infer<typeof runnerRef>

export const runner = z.object({
  id: runnerId,
  name: z.string().min(1),
  hostname: z.string().min(1),
  httpUrl: z.string().url(),
  // 纯展示（例："linux","24core"）——从未被任何调度/匹配逻辑读取，语义见 db/schema.ts
  // 同名列的注释。**别跟下面的 tags 混用/复用**：两者语义完全不同，合流之后以后谁都不知道
  // 改 labels 会不会悄悄影响调度。
  labels: z.array(z.string()),
  // 🔴 2026-09-09 补：调度用的归属标记，「这台机器归谁用」（docs/design/26 准则 3）——
  // manager 只做 job.tags ⊆ runner.tags 的集合运算（core/model/picker.ts），不检测、
  // 不校验能力，那是配机器的人的责任。之前这个字段只存在于 DB 和内部调度模型
  // （core/model/types.ts::Runner）里，API 完全不返回、管理页也不渲染——而它偏偏是
  // 唯一真正影响"job 派给哪台机器"的字段，出问题时无从查起（连库都直连不了的人只能
  // 去翻 runner.toml）。2026-09-08 语义收紧：空 tags 的 job 不再能派给声明了 tags 的
  // runner，只能派给同样空 tags 的 runner——见 `lib/tags.ts::runnerSatisfiesJobTags`。
  //
  // 🔴 2026-09-18（docs/design/39）：这一列是**唯一真相源**，写入点只有一个——
  // `PATCH /api/runners/:id`（管理页 / API）。runner 心跳与注册请求体里仍然带着 `tags`
  // 字段，但 manager **故意忽略它**（收下不写库，见 routes/runners.ts 心跳侧那条注释）。
  // 曾经的 `reportedTags` / `tagsManagedByManager` / `tagsManagedAt` 三个字段已随
  // docs/design/39 的阶段 1 一并删除——"双值分歧"这个概念不存在了。
  tags: z.array(z.string()),
  maxConcurrent: z.number().int().positive(),
  workspaceRoot: z.string().min(1),
  // 均为 null ⇒ **未观测或观测失败**（含旧 runner 的 `(0, 0)` 测量失败哨兵——它在本层已按
  // docs/design/32 §4.3 归一化掉），**不表示磁盘为空，也不表示磁盘最空**。
  //
  // 🔴 **非 null 时可能是"当前观测"，也可能是"已过陈旧期的历史值"**——这两态在 wire 上被压成
  // 同一个可空数字（当前没有判别字段）。**不要假设"非 null ⇒ 当前有效"**，那正是本次修复要消灭的
  // "拿历史值冒充当前值"。需要区分新鲜度的消费方请自行比较 `lastHeartbeatAt` 与陈旧阈值
  // （`HEARTBEAT_OFFLINE_MS`）——管理页 `DiskBar` 目前就是把它当当前值渲染颜色的（绿/黄/红），
  // 属**已知技术债**（根因是四态被压成一个可空数字），见 TODO。
  diskFreePct: percentage.nullable(),
  diskTotalBytes: bytesCount.nullable(),
  state: z.enum(['active', 'disabled']),
  epoch: z.number().int().nonnegative(),
  online: z.boolean(), // 推导字段：lastHeartbeatAt > now - 3×心跳间隔，查询时算，不落库
  lastHeartbeatAt: timestampMs.nullable(),
  createdAt: timestampMs,
})
export type Runner = z.infer<typeof runner>

// ─────────────────────────────────────────────
// 镜像 source（docs/design/04-执行环境与镜像.md「声明式的三种 source」）
// ─────────────────────────────────────────────

// 🔴 2026-09-07 加第 4 个分支 `none`（docs/design/26 阶段 2 任务 2 / backlog①）：host
// executor 的 job 可能完全不需要镜像——`crates/forge-runner/src/exec/host.rs` 从不读
// `spec.image`，之前 client 侧 `[run].image` 强制要求解析到一个 `[images.*]` 定义，逼着
// 纯 host 执行的工程也要声明一个永远用不到的容器镜像（违反准则 5：系统不预设用户要构建
// 什么）。`none` 分支没有除 `source` 以外的字段——"没有镜像"不需要携带任何镜像相关的
// 元数据，硬塞一个空字符串之类的占位字段只会制造新的哨兵值问题。
export const imageSourceConfig = z.discriminatedUnion('source', [
  z.object({
    source: z.literal('dockerfile'),
    dockerfile: z.string().min(1),
    context: z.string().min(1).optional(), // 默认 = dockerfile 所在目录
  }),
  z.object({
    source: z.literal('archive'),
    archive: z.string().min(1), // 工程内相对路径，随同步通道传输
  }),
  z.object({
    source: z.literal('registry'),
    image: z.string().min(1), // registry.example.com/name:tag
  }),
  z.object({
    source: z.literal('none'),
  }),
])
export type ImageSourceConfig = z.infer<typeof imageSourceConfig>

// JobSpec 里的镜像：source 的基础上多一个已解析好的内容 hash tag。
// 不用 z.intersection(imageSourceConfig, {tag}) —— 那会在 JSON Schema 里生成
// allOf[anyOf[...], {tag}]，typify 处理不了这种 allOf 套 anyOf 的组合（会生成错误的
// "map with a single key" 内部标签枚举），所以直接把 tag 摊平进每个 discriminated union 分支。
// `none` 分支同样没有 `tag`——没有镜像就没有可解析的 tag，不是遗漏。
export const imageSpec = z.discriminatedUnion('source', [
  z.object({
    source: z.literal('dockerfile'),
    dockerfile: z.string().min(1),
    context: z.string().min(1).optional(),
    tag: z.string().min(1),
  }),
  z.object({
    source: z.literal('archive'),
    archive: z.string().min(1),
    tag: z.string().min(1),
  }),
  z.object({
    source: z.literal('registry'),
    image: z.string().min(1),
    tag: z.string().min(1),
  }),
  z.object({
    source: z.literal('none'),
  }),
])
export type ImageSpec = z.infer<typeof imageSpec>

// ─────────────────────────────────────────────
// JobConfig（.forge/config.toml 解析结果，随 POST /v1/builds 原样透传给 runner）
// ─────────────────────────────────────────────

export const mount = z.object({
  volume: z.string().min(1),
  path: z.string().min(1),
})
export type Mount = z.infer<typeof mount>

// dockerArgs 是结构性安全校验的对象：runner 只认白名单 key，'privileged' 等危险 key 必须被拒绝
// （docs/design/04-执行环境与镜像.md:68「结构性安全校验」硬编码不变量；
// testing/01 invalid/security/docker-args-privileged.json）。
//
// 【2026-08-18 收紧：去掉 "cpus"/"memory"/"cpuset-cpus"，只留 "user"/"network"】
// 这三个键曾经在白名单里，T10 实现 runner 侧执行时发现文档矛盾：docs/runner/03-任务执行.md
// 的 docker run 映射表明确写"这三个不来自 JobSpec，资源是 runner 的机器属性"，runner 侧
// 因此只消费了 network/user，即使 client 声明了 cpus/memory/cpuset-cpus 也会被忽略（只打
// warn）。但"client 声明了却被静默丢掉"本身就是问题——用户以为设了资源限制、实际没生效；
// 而且资源分配不该由提交方影响，否则一个 client 能声明 `--cpus=64` 抢占整台机器，这是真实的
// 提权/资源耗尽路径。收紧成 manager 侧提前拒绝（400 INVALID_BODY）比 runner 侧静默忽略更对：
// 错误应该在离用户最近的地方尽早、显式地报出来，不是被悄悄吞掉。runner 侧的忽略+warn 逻辑
// 依旧保留，作为纵深防御的第二层，不依赖 manager 校验一定正确。
//
// 这个常量同时被 jobConfig（下方，manager 收件口）与 jobSpec（runner 消费口）复用，
// 改这一处两边一起生效；Rust 侧 `crates/forge-proto/src/docker_args.rs` 有一份逐字同步的
// 拷贝（typify 不保留 zod 的运行时校验逻辑，白名单在 Rust 侧必须手动维护同步）。
//
// ⚠️ 写这段注释时踩到 check-semantics-coverage.ts 的一个真实误报，记录下来防止以后重踩：
// 该脚本按 "export const X" 出现的位置切块，切出来的块从 X 一直延伸到下一个 export const
// 之前——本段注释物理上写在 `mount` 定义和 `ALLOWED_DOCKER_ARGS_KEYS` 定义之间，因此整段
// 被算进了 `mount` 那个块里。脚本判断"这个块是否自带语义校验"时，是在剥掉行注释**之前**
// 用字符串包含检查扫的，所以只要注释正文里完整出现"点号 + refine + 左括号"这个具体字符
// 序列（哪怕只是反引号里提代码、不是真的在调用），就会被误判成 `mount` 自己调用了这个
// 校验方法，报出"mount → 期望 impl ValidateSemantics for Mount"的假阳性。绕开方式很简单：
// 注释里提这类代码时避免让那个具体字符序列完整出现（比如中间隔开写、或换成别的表达），
// 不需要改脚本本身——这条注释也是刻意这样写的，为了不重新触发它。
export const ALLOWED_DOCKER_ARGS_KEYS = ['user', 'network'] as const

export const dockerArgs = z
  .record(z.string(), z.string())
  .refine(
    (obj) => Object.keys(obj).every((k) => (ALLOWED_DOCKER_ARGS_KEYS as readonly string[]).includes(k)),
    { message: `dockerArgs key must be one of ${ALLOWED_DOCKER_ARGS_KEYS.join(', ')}` },
  )
export type DockerArgs = z.infer<typeof dockerArgs>

export const syncRules = z.object({
  exclude: z.array(z.string()),
})
export type SyncRules = z.infer<typeof syncRules>

// 构建流量中继（#36）：client 显式声明"这次构建要不要借某台机器的网络路径出网"——按用户
// 拍板的四条约束，v1 不做自动探测（enabled 由人显式声明）、不做 host/port 白名单、角色
// 默认 client 但留了口子给将来的取值。`role` 现在只有一个合法值，不是"预留字段可以晚点填"
// 那种过度设计——约束②明确说"角色可配置"，这个字段今天就必须存在，只是取值空间目前收窄成
// 一个（`ALLOWED_RELAY_ROLES`，跟 `ALLOWED_DOCKER_ARGS_KEYS` 同一个"故意窄"的模式）。
export const ALLOWED_RELAY_ROLES = ['client'] as const
export const relayConfig = z.object({
  enabled: z.boolean(),
  role: z.enum(ALLOWED_RELAY_ROLES).default('client'),
})
export type RelayConfig = z.infer<typeof relayConfig>
// jobConfig/jobSpec 两处都是 optional+default，不强制所有既有调用方（脚本、契约测试
// fixture）都要显式带上这个字段——不声明就是明确的"这次不要中继"，跟 enabled:false 语义
// 完全等价，只是不强制每个调用点都写这行样板。
const defaultRelayConfig = relayConfig.default({ enabled: false, role: 'client' })

// iOS 远程构建重新设计（docs/design/26 准则 3）：tag 表示"这次构建要归哪类 runner 执行"，
// **不表示"runner 有没有这个能力"**——manager 只做集合运算（job.tags ⊆ runner.tags），
// 不检测、不校验机器是否真的具备对应能力，那是配机器的人的责任。
// 与 `relay`（#36 的能力协商，另一个维度）不要混用/复用同一列——见 picker.ts 里两者分别
// 过滤的注释。`.default([])`：不声明 tags 等于"不挑机器，任何 runner 都能接"，是历史 job
// （这个字段出现之前提交的）默认应有的语义，不是特殊情况。
// 一个 job 的有序执行计划，不是多个 job 或流水线。argv 不拆词、不隐式拼 shell。
const planArgv = z.array(z.string().refine((arg) => !arg.includes('\0'), 'argv 不得含 NUL')).min(1).max(256)
  .refine((argv) => !/^\p{White_Space}*$/u.test(argv[0] ?? ''), '程序名不能为空')
export const executionPlan = z.object({
  beforeScript: z.array(planArgv).max(32).default([]),
  script: z.array(planArgv).min(1).max(32),
}).strict().superRefine((plan, ctx) => {
  const steps = [...plan.beforeScript, ...plan.script]
  const bytes = steps.flat().reduce((sum, arg) => sum + new TextEncoder().encode(arg).length + 1, 0)
  if (steps.length > 32 || bytes > 65536) ctx.addIssue({ code: 'custom', message: '执行计划合计最多 32 步骤、65536 字节（含终止 NUL）' })
})
export type ExecutionPlan = z.infer<typeof executionPlan>

export const jobConfig = z.object({
  executionPlan: executionPlan.optional(),
  mounts: z.array(mount),
  dockerArgs,
  env: z.record(z.string(), z.string()),
  sync: syncRules,
  image: imageSourceConfig,
  relay: defaultRelayConfig,
  tags: z.array(z.string()).default([]),
})
export type JobConfig = z.infer<typeof jobConfig>

export const jobLimits = z.object({
  maxArtifactBytes: bytesCount,
})

// ─────────────────────────────────────────────
// 产物
// ─────────────────────────────────────────────

// BuildSnapshot.artifacts：面向 CLI 下载
// 2026-08-30（m2 收尾，AS 插件 T7/T8 依赖）：补 relativePath——此前只有 name（basename），
// 多 APK 同名产物（比如不同 flavor/ABI 输出到不同子目录但文件名相同）在 CLI/IDE 侧无法
// 唯一区分身份。runner→manager 的 artifactResultItem 早就带这个字段（供审计/排障），
// 这里只是把它继续投影给 CLI，不是新概念。
export const artifactInfo = z.object({
  index: z.number().int().nonnegative(),
  name: z.string().min(1),
  relativePath: z.string().min(1),
  size: bytesCount,
  sha256: z.string().regex(/^[a-f0-9]{64}$/),
  downloadUrl: z.string().url(),
})
export type ArtifactInfo = z.infer<typeof artifactInfo>

// runner → manager 的 result 里携带的产物条目：无 downloadUrl（那是 manager 派生的），
// 多一个 relativePath（相对 workspace 的路径，供审计/排障）
export const artifactResultItem = z.object({
  index: z.number().int().nonnegative(),
  name: z.string().min(1),
  relativePath: z.string().min(1),
  size: bytesCount,
  sha256: z.string().regex(/^[a-f0-9]{64}$/),
})
export type ArtifactResultItem = z.infer<typeof artifactResultItem>

// ─────────────────────────────────────────────
// Job：JobSummary（列表用）与 BuildSnapshot（详情用）
// ─────────────────────────────────────────────

export const jobTimeline = z.object({
  createdAt: timestampMs,
  promotedAt: timestampMs.nullable(),
  readyAt: timestampMs.nullable(),
  assignedAt: timestampMs.nullable(),
  startedAt: timestampMs.nullable(),
  finishedAt: timestampMs.nullable(),
})
export type JobTimeline = z.infer<typeof jobTimeline>

export const jobSummary = z.object({
  jobId,
  projectId,
  project: z.string().min(1),
  // 决策 4：展示用元数据，永不参与鉴权/调度/workspace 定位。
  //
  // 🔴 三者可信度不同，消费方（CLI/Web）不要抹平——详见 buildSnapshotBase 里同名字段那段：
  //   workspaceTag         提交时写入、不被改写、能对上本地工作目录 ⇒ 判断归属用它
  //   submittedByHostname  提交时写入、不被改写，但会撞名、且同一台机器换网络会变名字
  //   clientEndpointId     🔴 **会被任何一次 pull 改写** ⇒ 是"最近谁申请过凭据"，不是提交者
  //   submittedByEndpointId ✅ **提交时写入、任何路径都不改写**（2026-09-04 新增）⇒ 机器维度
  //                        判断归属用它。跟 clientEndpointId 在提交那一刻相等，之后才分叉。
  clientEndpointId: z.string().min(1).nullable(),
  // 2026-09-04 新增（迁移 0016）。nullable + optional：旧 job 全是 null（**不回填**——唯一
  // 看似可用的数据源 clientEndpointId 已被 pull 改写过，回填出来的是"最近谁拉过"却长得像
  // "谁提交的"，会生产一批看起来权威的错误归属）；optional 保证旧 manager 的响应在新客户端
  // 上不会整体 parse 失败。
  submittedByEndpointId: z.string().min(1).nullable().optional(),
  // 取消发起方（迁移 0019，2026-09-04）。**没有这两个字段，"记录了"就等于没记**——
  // 这个功能的目的就是让被取消的人能查出是谁，只落库不返回，受害者仍然什么都看不到。
  //   canceledByKind  入口：project-token（CLI）/ admin-session（管理页）/ replace（被 --replace 顺带取消）
  //   canceledBy      身份：token id / 会话名 / **替换它的那个新 job id**（replace 那条是有意的不对称）
  // ⚠️ kind='replace' 时 canceledBy 是 job id 不是身份——消费方要按 kind 分支渲染，
  // 不要统一当成"人"来显示。
  canceledByKind: z.enum(['project-token', 'admin-session', 'replace']).nullable().optional(),
  canceledBy: z.string().min(1).nullable().optional(),
  submittedByHostname: z.string().min(1).nullable(),
  // 2026-09-03 补：列表页/CLI 要靠它回答"这行是不是我提交的"。nullable + optional——
  // 这一列是后加的（旧 job 为 null），optional 保证旧 manager 的响应在新客户端上不会
  // 整体 parse 失败。
  workspaceTag: z.string().min(1).nullable().optional(),
  transport: z.enum(['iroh', 'http']).nullable(),
  runnerId: runnerId.nullable(),
  status: jobStatus,
  command: z.array(z.string()),
  executionPlan: executionPlan.optional(),
  createdAt: timestampMs,
  finishedAt: timestampMs.nullable(),
  errorCode: jobErrorCode.nullable(),
})
export type JobSummary = z.infer<typeof jobSummary>

// BuildSnapshot：GET /v1/builds/{id} 的响应体。
// 条件字段的语义（waiting 时 runner 必须为 null 等）由 api.ts 里的 superRefine 承载，
// 这里只定基础形状——entities.ts 的 schema 会被 api.ts 复用/加强，避免定义重复。
export const buildSnapshotBase = z.object({
  // 仅显式项目授权查询返回完整调用快照，避免历史重跑重读已变化的TOML。
  invocation: z.object({ command: z.array(z.string()), artifacts: z.array(z.string()), imageTag: z.string().nullable(), config: jobConfig }).optional(),
  jobId,
  project: z.string().min(1),
  command: z.array(z.string()),
  executionPlan: executionPlan.optional(),
  status: jobStatus,
  runner: runnerRef.nullable(),
  workspaceQueuePosition: z.number().int().nonnegative().nullable(),
  runnerQueuePosition: z.number().int().nonnegative().nullable(),
  etaSeconds: secondsCount.nullable(),
  timeline: jobTimeline,
  artifacts: z.array(artifactInfo),
  jobSecret: z.string().min(1).optional(), // 仅请求者本人可见；/api 侧不返回
  jobSecretExpiresAt: timestampMs.nullable(),
  uncertainSince: timestampMs.nullable(),
  error: z.string().nullable(),
  errorCode: jobErrorCode.nullable(),
  allocationStats: allocationStats.nullable(),
  syncStats: syncStats.nullable(),
  executionStats: executionStats.nullable(),
  // T7：runner 当前执行阶段（image-build/running/collecting）——纯展示投影，可空：
  // waiting/queued/终态等未进入执行阶段、或 runner 尚未上报时都是 null。
  runnerPhase: runnerPhase.nullable(),

  // ── 提交来源（2026-09-03 补）：详情页此前完全看不出「这个 job 是谁提交的」，
  //    而 project token 是全项目共享的、`forge jobs` 列出所有人的 job——用户因此在列表里
  //    挑错行、pull 了别人的包（产物版本号相近、command 逐字相同、只差 29 秒）。
  //
  // 🔴 三个字段的可信度**各不相同，不要在 UI 上抹平**（实测得出，不是照抄列注释）：
  //
  //   submittedByHostname  提交时写入，**不被后续操作改写** ⇒ 目前唯一真的表示"谁提交的"。
  //                        但会撞名（多台机器都叫 MacBook-Pro.local 是常态），且同一台机器
  //                        换网络/DHCP 后名字可能变。
  //   workspaceTag         提交时写入、不被改写；= "wst_" + sha256(工作目录绝对路径)[..12]
  //                        （crates/forge-client/src/state.rs）⇒ 区分的是**工作目录**，
  //                        不是机器（不同机器上同一路径会撞）。事故当天唯一真能区分两个
  //                        job 的字段。
  //   clientEndpointId     🔴 **会被任何一次 pull 改写**（capability 签发后覆盖成本次请求
  //                        的自报值，见 manager/src/__tests__/network-capabilities.test.ts）
  //                        ⇒ 它的语义是「最近谁为这个 job 申请过凭据」，**不是提交者**。
  //                        db/schema.ts 那句"机器标识（可信、唯一）"是错的：谁去看一眼，
  //                        它就变成谁——用它判断归属是完美的自证陷阱。
  //   submittedByEndpointId ✅ **提交时写入、任何路径都不改写**（2026-09-04，迁移 0016）——
  //                        它就是为了补上 clientEndpointId 那个坑而加的：同一个自报值，
  //                        但落在一个没有任何 `.set()` 会碰的列里（两道守卫盯着）。
  //                        ⇒ **机器**维度的归属判断用它，**目录**维度用 workspaceTag，
  //                        两者不是替代关系（同一台机器的不同 worktree 是不同 tag）。
  //                        ⚠️ 它不是鉴权字段：值是客户端自报的，只是不再被改写而已。
  //
  // 三个都 nullable + optional：这三列是后加的，旧 job 全是 null；optional 是为了滚动发布
  // 窗口里"新 Web + 旧 manager"不至于整页 parse 失败（§6.4 兼容矩阵同款理由）。
  submittedByHostname: z.string().min(1).nullable().optional(),
  workspaceTag: z.string().min(1).nullable().optional(),
  clientEndpointId: z.string().min(1).nullable().optional(),
  submittedByEndpointId: z.string().min(1).nullable().optional(),
  // ── 客户端环境诊断（迁移 0032，2026-09-16）。**这一组回答的是"提交方那台机器是什么
  //    环境"**：client 版本/平台/系统版本/代码是不是干净的。用途只有一个——出问题时先
  //    排除客户端环境（"他这个 client 是三天前的版本"、"他本机有未提交改动"），而不是
  //    对着一份失败的构建从头猜（跟上面那组归属字段当初被加进来的动机是同一个）。
  //
  // 🔴 **可信度：全部是客户端自报、可伪造**，跟 submittedByHostname 同一档，**比它更低**
  //    ——hostname 至少是"机器说自己叫什么"，这六个是"客户端程序说自己是啥"。
  //    ⇒ 诊断线索，不是审计证据；不要拿它们做归属判断或任何自动决策。
  //
  // 🔴 **`clientGitDirty` 的 null ≠ false**：null = 没测出来（不是 git 工程 / git 层不可用），
  //    false = 测过且**用户自己的**代码没有未提交改动。展示端必须分开渲染（"未记录" vs "干净"）
  //    ——把两者合并会把"这个目录根本不是 git 仓库"显示成"代码是干净的"，那是**说了但说错了**（§㉞）。
  //
  // ⚠️ **false 不是"`git status` 字面为空"**（2026-09-16 team-lead 拍板的口径，判据在
  //    `crates/forge-client/src/gitlocal/status.rs::has_uncommitted_changes`）：forge 首次运行
  //    自己写下的 `.forge/.gitignore` 在 git 里确实未提交，但用户一个字节都没碰 ⇒ 按用户的问题
  //    回答就是干净。它和 `.forge/config.toml` 这两个具体路径被排除在外。**展示端措辞要跟着这条
  //    口径**（写成"除 forge 自身的接入文件外无未提交改动"），别写成"git 工作区没有未提交改动"。
  //
  // 全部 nullable + optional：这六列是后加的（旧 job 全是 null，**不回填**——那一刻的环境
  // 信息没有任何人记下来，事后补的是编的）；optional 是为了滚动发布窗口里"新 Web +
  // 旧 manager"不至于整页 parse 失败（§6.4 兼容矩阵同款理由）。
  clientVersion: z.string().min(1).nullable().optional(),
  clientPlatform: z.string().min(1).nullable().optional(),
  clientOsVersion: z.string().min(1).nullable().optional(),
  clientGitCommit: z.string().min(1).nullable().optional(),
  clientGitDirty: z.boolean().nullable().optional(),
  clientInvokedVia: z.string().min(1).nullable().optional(),
  // ── 传输通道（2026-09-16 补进本契约）。**这一列 2026-08 就存在**（db/schema.ts
  //    `jobs.transport`），client 提交时就带，`jobSummary` 也早就声明了——**唯独详情页这条链
  //    漏了**：既没进本 schema、也没进 `lib/build-snapshot.ts` 的投影 ⇒ 详情页拿不到它。
  //    补上它填的是「客户端信息」区块里"这次走的是 P2P 还是 HTTP"那一格。
  //
  // 🔴 **它是"声明的模式"，不是"实际走的通道"**——client 侧那个变量就叫 `declared_transport`
  //    （`crates/forge-client/src/cli/run.rs:141`）：
  //      `--http-only`                        ⇒ "http"
  //      `iroh-only` / `prefer-iroh`（默认）  ⇒ "iroh"
  //    ⇒ **`prefer-iroh` 声明成 "iroh"，即使随后打洞失败回退 HTTP，这一列仍然是 "iroh"。**
  //    ⇒ UI 上**不能**措辞成"这次用的是 iroh"——那是把声明读成了事实（§㉞"说了但说错了"）。
  //    真要判断实际走的通道，看 pull 观测那边的 `networkPath`，不是这一列。
  // ⚠️ 它也**不是构建流量的通道**：这一列描述的是**提交方那次**网络选择，构建期数据面走
  //    runner 侧那条链（`relay_protocol` / capability），两者不是同一件事。
  // null = 旧 client 没上报（该列 2026-08 之前不存在）⇒ 与上面六列同一条降级路径。
  transport: z.enum(['iroh', 'http']).nullable().optional(),
  // 取消发起方（迁移 0019，2026-09-04）。**job 详情页要靠它回答"是谁取消了我的构建"。**
  // 🔴 这两个字段一度只加在了 `jobSummary` 上而漏了这里，后果是**静默的**：
  // `lib/build-snapshot.ts` 照常把它们放进返回对象，但 zod 默认 strip 未知字段
  // ⇒ 出口处被悄悄抹掉，详情页永远显示不出发起方，**而且没有任何报错**。
  // ⇒ 加字段时记得问：**读它的那条路径，出口 schema 声明了吗？**
  canceledByKind: z.enum(['project-token', 'admin-session', 'replace']).nullable().optional(),
  canceledBy: z.string().min(1).nullable().optional(),
})
export type BuildSnapshot = z.infer<typeof buildSnapshotBase>

// ─────────────────────────────────────────────
// Workspace（runner 上的工作区清单，manager/01「workspaces」）
// ─────────────────────────────────────────────

export const workspace = z.object({
  runnerId,
  projectId,
  project: z.string().min(1),
  workspaceTag: z.string().min(1), // 定稿 15 决策 C：工作目录分片 id
  bytes: bytesCount,
  lastBuildAt: timestampMs,
  syncedCommit: z.string().nullable(),
  syncRulesHash: z.string().nullable(),
  manifestVersion: z.number().int().nonnegative().nullable(),
})
export type Workspace = z.infer<typeof workspace>

// ─────────────────────────────────────────────
// manifest / changeset（docs/runner/02-API设计.md 同步组）
// ─────────────────────────────────────────────

// docs/design/26 阶段 2（任务 1，2026-09-07）：symlink 保真——iOS 工程有 179 个 git 跟踪
// 的符号链接（9 个是真正参与构建的 framework 骨架），此前 manifest/changeset/full 三条路
// 全部静默跳过 symlink（`crates/forge-client/src/sync/manifest.rs`/`full_tar.rs`、
// `crates/forge-runner/src/sync/manifest.rs`），两端账本都不记它 ⇒ diff 恒等于"一致"，
// 构建照常报成功——这是一条静默数据丢失路径，不是"暂不支持"的边界声明。
//
// 用 `z.discriminatedUnion('kind', ...)` 而不是把 file/symlink 摊平成一堆 optional 字段
// （§67：这个仓库已经有 `imageSourceConfig`/`imageSpec` 两个同构先例，不发明第二种形态）：
// discriminated union 生成的 Rust 是一个 enum，编译器强制每个消费点显式处理两个分支；
// optional 字段的写法会让"忘记处理 symlink"退化成一次静默的 `None` 分支，正是这次要修的
// 那类缺陷本身。
//
// symlink 只携带 `path` + `linkTarget`——`linkTarget` 是符号链接自身存的目标字符串，
// **原样保留，不 canonicalize、不解析、不判断目标是否存在**：相对路径（如
// `Versions/Current/Headers`，acme_iOS 的 framework 骨架用的就是这种）必须原样传，
// 不能被转成绝对路径，否则 runner 侧重建出来的链接指向宿主机的绝对路径而不是工程内的
// 相对结构。没有 mtime/size/mode——POSIX 里符号链接自身的这些属性通常不参与语义比较
// （大多数系统上 symlink 的权限位被忽略、内容就是目标字符串本身），比对 symlink 是否
// "相同"只看 `linkTarget` 是否相等（`crates/forge-client/src/sync/manifest.rs::entry_matches`
// 与 runner 侧 `Entry` 的 `PartialEq` 会体现这一点）。
export const manifestFileEntry = z.object({
  kind: z.literal('file'),
  path: z.string().min(1),
  mtimeMs: timestampMs,
  size: bytesCount,
  mode: posixMode,
  // 统一源码对账（docs/design/43 §4.2）：可选内容身份。runner 仅在“该文件内容被实际读取并
  // 校验过”时回填（changeset 落盘 sha256、rebuild 重算）；没有计算、或来源已失效（构建改写、
  // 全量重建尚未重算）时省略。省略 ≠ 字节一致，client 必须按 unknown 处理，不得用 mtime
  // 或 metadata 相同授权跳过。旧 runner 不回传此字段 ⇒ 混版安全降级为“无法证明相同则重传”。
  sha256: z.string().regex(/^[a-f0-9]{64}$/).optional(),
})
export const manifestSymlinkEntry = z.object({
  kind: z.literal('symlink'),
  path: z.string().min(1),
  linkTarget: z.string().min(1),
})
export const manifestEntry = z.discriminatedUnion('kind', [manifestFileEntry, manifestSymlinkEntry])
export type ManifestEntry = z.infer<typeof manifestEntry>

export const manifest = z.object({
  manifestVersion: z.number().int().nonnegative(),
  entries: z.array(manifestEntry),
})
export type Manifest = z.infer<typeof manifest>

// 不用 `manifestEntry.extend(...)`——discriminated union 没有 `.extend()`（那是
// `ZodObject` 的方法），设计 04 的 `imageSpec` 已经踩过同一个坑并在注释里记录（"不用
// z.intersection，typify 处理不了 allOf 套 anyOf"），这里同样把 sha256 摊平进 file 分支。
//
// symlink 分支**没有 sha256**：它的"内容"就是 `linkTarget` 这个短字符串本身，直接放进
// changeset 的 meta JSON 里传输、逐字比较即可验证，不需要为几十字节的字符串走一遍
// tar+sha256 的重量级校验管线（那套管线是为任意大小的文件内容设计的）。symlink 类型的
// upsert 因此**不出现在 changeset 的 tar 流里**，只出现在 meta——runner 侧应用时
// 据此把 upserts 拆成"要从 tar 里配对读内容的（file）"和"直接从 meta 建链接的（symlink）"
// 两类，见 `crates/forge-runner/src/sync/changeset.rs` 的实现。
export const changesetUpsert = z.discriminatedUnion('kind', [
  manifestFileEntry.extend({ sha256: z.string().regex(/^[a-f0-9]{64}$/) }),
  manifestSymlinkEntry,
])
export type ChangesetUpsert = z.infer<typeof changesetUpsert>

// multipart 的 "meta" part（docs/runner/02 changeset：单 tar part 传文件内容，见 04 篇）
export const changesetMeta = z.object({
  baseVersion: z.number().int().nonnegative(),
  upserts: z.array(changesetUpsert),
  deletes: z.array(z.string()),
})
export type ChangesetMeta = z.infer<typeof changesetMeta>

// ─────────────────────────────────────────────
// JobSpec：runner 长轮询领活拿到的完整执行说明书（runner 是通用执行器，不含 gradle 概念）
// ─────────────────────────────────────────────

export const jobSpec = z.object({
  jobId,
  executionId,
  jobSecret: z.string().min(1),
  projectId, // B2：执行侧据此定位 workspace / 上报 workspaces report（身份模型改造后按 project 定位）
  project: z.string().min(1),
  workspaceTag: z.string().min(1).nullable(), // 决策 C：工作目录分片 id，runner 拼 workspace 路径
  workspace: z.string().min(1),
  reservationId,
  image: imageSpec,
  command: z.array(z.string()),
  executionPlan: executionPlan.optional(),
  artifacts: z.array(z.string()),
  mounts: z.array(mount),
  dockerArgs,
  env: z.record(z.string(), z.string()),
  limits: jobLimits,
  relay: defaultRelayConfig,
}).refine((value) => value.executionPlan === undefined ? value.command.length > 0 : value.command.length === 0, { message: 'command 与 executionPlan 必须互斥：计划型 command 必须为空，旧型 command 必须非空', path: ['command'] })
export type JobSpec = z.infer<typeof jobSpec>

    // ─────────────────────────────────────────────
    // NativeJobSpecV1：macOS native runner 专用的 v2 执行说明书。
    //
    // 它不能复用或 extend v1 JobSpec：后者是生产 Android Docker runner 的 baseline 控制合同，
    // 即使一个 optional 字段也会改变严格 Rust DTO 的 wire 形状。native target 是具名动作而不是
    // xcodebuild argv；wrapper 由 runner facts 中的 root-owned catalog 固定，client 无权覆盖 argv/env/glob。
    // ─────────────────────────────────────────────
    export const runnerFactSnapshot = z.object({
      factRevision: z.number().int().positive(),
      factsHash: z.string().regex(/^sha256:[a-f0-9]{64}$/),
      observedAt: timestampMs,
      osVersion: z.string().min(1),
      osBuild: z.string().min(1),
      arch: z.enum(['arm64', 'x86_64']),
      executorCapability: z.literal('native-v1'),
      developerDirSlot: z.string().min(1),
      xcodeVersion: z.string().min(1),
      xcodeBuildVersion: z.string().min(1),
      sdkCanonicalName: z.string().min(1),
      sdkProductVersion: z.string().min(1),
      sdkProductBuildVersion: z.string().min(1),
      simulatorRuntimeInstalled: z.boolean(),
      metalToolchainInstalled: z.boolean(),
      ruby: z.object({ ready: z.boolean(), version: z.string().min(1).nullable() }),
      cocoaPods: z.object({ ready: z.boolean(), version: z.string().min(1).nullable() }),
      signing: z.object({
        ready: z.boolean(),
        certificateFingerprint: z.string().min(1).nullable(),
        profilesDigest: z.string().regex(/^sha256:[a-f0-9]{64}$/).nullable(),
      }),
      preflightHealth: z.enum(['healthy', 'degraded']),
      nativeTargetCatalogRevision: z.string().min(1),
      // 不以 target（含点号，如 ios.simulator-build）作 JSON object key：协议全局要求 payload key 为
  // camelCase，且 map key 会绕开这个守卫。结构化数组还能让 Rust 生成稳定的条目类型。
  wrapperDigests: z
    .array(z.object({ target: nativeTarget, digest: z.string().regex(/^sha256:[a-f0-9]{64}$/) }))
    .refine((entries) => new Set(entries.map((entry) => entry.target)).size === entries.length, {
      message: 'wrapperDigests target 不得重复',
    }),
      brokerBuildIdentity: z.string().min(1),
    })
    export type RunnerFactSnapshot = z.infer<typeof runnerFactSnapshot>

    export const nativeJobSpecV1 = z.object({
      jobId,
      executionId,
      jobSecret: z.string().min(1),
      projectId,
      project: z.string().min(1),
      workspaceTag: z.string().min(1).nullable(),
      target: nativeTarget,
      simulatorHostArch: nativeSimulatorHostArch.nullable(),
      selectedRunnerEpoch: z.number().int().nonnegative(),
      selectedFactsHash: z.string().regex(/^sha256:[a-f0-9]{64}$/),
      nativeTargetCatalogRevision: z.string().min(1),
      wrapperDigest: z.string().regex(/^sha256:[a-f0-9]{64}$/),
      // client 在 createNativeBuild 声明的 source digest；runner 在产物 manifest 里必须原样回带。
      sourceDigest: z.string().regex(/^sha256:[a-f0-9]{64}$/).nullable(),
    })
    export type NativeJobSpecV1 = z.infer<typeof nativeJobSpecV1>

    // ─────────────────────────────────────────────
    // Native artifact manifest：runner 在终态上报产物清单，绑定本次 execution 的同源身份。
    //
    // 【为什么必须由 runner 上报、manager 校验】产物物理落在 runner 的 execution-scoped
    // staging 目录里，manager 看不到文件系统；只有 runner 知道每个文件落在哪、树 hash 是什么。
    // manifest 的存在意义是让 client 拉取前就能拿到「这些产物来自本次 execution、没被替换成
    // 旧 job 遗留物」的机器可查证明，而不是让 client 盲信一个 rsync 路径。
    // ─────────────────────────────────────────────

    // 单条产物。这里同时带两个路径，**各有不可替代的职责，不是冗余**：
    //   - `path`（runner 本机绝对路径）是**安全绑定**：manager 逐条校验它落在
    //     `<stagingRoot>/<jobId>/<executionId>/` 前缀下，证明"这个文件确实产自本次 execution"。
    //     client 不拿它做任何事（它也不能——那是 runner 的文件系统布局）。
    //   - `relativePath`（相对上面那个 staging scope 的路径）是**对 client 有用的身份**：
    //     目录产物按叶子拉取的键、以及跨 job 缓存的 identity。§8.1.2 明写过旧形态的缺陷：
    //     tree hash 里混了 execution-scoped 绝对路径，因此不能当跨 job 缓存身份 —— 这一版把
    //     hash 的输入换成 relativePath，绝对路径只留作安全绑定，两者职责分开。
    // 两个新字段都是 `.nullish()`（可缺可 null），这是**发布顺序要求，不是偷懒**：
    //   - 旧 runner（线上已有手工编译的 native runner 在跑）不发这两个字段 → 必须仍能上报成功；
    //   - 升级前落库的 manifest 没有这两个字段 → `GET /v1/native/builds/:id` 回放旧行必须仍可解析。
    // ⚠️ 消费方（client）因此不能假定它们一定存在；缺失的含义是"这份 manifest 出自还不支持
    //    叶子级拉取的 runner"，下一步动作是升级 runner，不是重试。
    // `mode` 用 `& 0o777`（与源码同步的 `sync/manifest.rs` 同一口径，也正对 `posixMode` 的值域）；
    // setuid/setgid/sticky 不在协议内，别指望它传。
    export const nativeArtifactEntry = z.object({
      path: z.string().min(1),
      relativePath: z.string().min(1).nullish(),
      type: z.enum(['file', 'dir', 'symlink']),
      // POSIX 权限位低 9 位；dir/file 有值，symlink 为 null（symlink 自身权限位无意义）。
      mode: posixMode.nullish(),
      sizeBytes: bytesCount.nullable(),
      // dir 的递归树 hash（tree hash），file 的内容 hash。symlink 为 null。
      treeSha256: z.string().regex(/^[a-f0-9]{64}$/).nullable(),
      // 可执行文件（Mach-O）的切片 hash；非可执行文件为 null。
      executableSha256: z.string().regex(/^[a-f0-9]{64}$/).nullable(),
      // 可执行文件的架构标记（对应 arm64 / x86_64 区分）；非可执行文件为 null。
      architectures: z.array(z.enum(['arm64', 'x86_64'])).nullable(),
      // symlink 的目标路径；非 symlink 为 null。
      symlinkTarget: z.string().min(1).nullable(),
    })
    export type NativeArtifactEntry = z.infer<typeof nativeArtifactEntry>

    // 产物 manifest：绑定本次 execution 的同源身份。version 预留演进；jobId/executionId/
    // factsHash 必须与 job 行一致，sourceDigest 在 source sync 接入前可为 null（job 侧同样
    // nullable，manager 按 null 安全相等校验）。manager 在 result 端点逐项校验后才落库。
    //
    // 🔴 `artifacts` 是**递归全量**清单（staging scope 下每一个 file/dir/symlink 一条，含目录
    // 内部的叶子），不是"顶层条目"。§8.1 要求 manifest 绑定"每个文件 hash"，只有顶层清单
    // 做不到这一点，也无法支撑目录产物的叶子级差量拉取。基数下限仍是 min(1)（空 staging =
    // 契约失败，不是"产物清单为空但成功"）。
    // ⚠️ 体量随之上升（实测 577MB/1660 文件的 `.app` 约几百 KB JSON）：POST
    //    /v2/jobs/:id/result 因此受 manager 全局 `MAX_REQUEST_BODY_BYTES`（5MiB）约束，
    //    runner 侧对条目数设有硬上限并会在超限时**显式失败**（不静默截断——一份少了叶子的
    //    manifest 会让 client 以为自己拿到了完整产物）。
    export const nativeArtifactManifest = z.object({
      version: z.literal(1),
      jobId,
      executionId,
      sourceDigest: z.string().regex(/^sha256:[a-f0-9]{64}$/).nullable(),
      factsHash: z.string().regex(/^sha256:[a-f0-9]{64}$/),
      // execution-scoped staging 根：产物必须位于 <stagingRoot>/<jobId>/<executionId>/ 之下。
      stagingRoot: z.string().min(1),
      artifacts: z.array(nativeArtifactEntry).min(1),
    })
    export type NativeArtifactManifest = z.infer<typeof nativeArtifactManifest>

    export const nativeJobSummary = z.object({
      jobId,
      projectId,
      project: z.string().min(1),
      workspaceTag: z.string().min(1).nullable(),
      target: nativeTarget,
      simulatorHostArch: nativeSimulatorHostArch.nullable(),
      status: nativeJobStatus,
      // 【结果】实际派给了谁。waiting 期间为 null，重分配时会变。
      runner: runnerRef.nullable(),
      // 【意图】提交时点名了谁（client `--runner`，仅测试/排障）；没点名为 null。
      //
      // 与 runner 并列而不是二选一：这两件事**会不一样**，而不一样的那一刻正是要看的时候。
      // 形态与 runner 完全一致（同一个 runnerRef），不单独回一个裸 id 或裸名字——三处形态一致
      // 比三处各自"合理"更重要，否则下一个人要先判断哪个才是标准（§67）。
      //
      // 【为什么必须出现在响应里】钉选的真实代价是"有人长期只打一台机器"，而防线（skill 里
      // 不出现该 flag、client 侧 wire 守卫、stdout 提示）**全在提交前**——事后一条都查不了。
      // 不回这个字段，这个代价就是「错了但什么都不响」：只能等有人偶然注意到构建全堆在一台上。
      requestedRunner: runnerRef.nullable(),
      selectedRunnerEpoch: z.number().int().nonnegative().nullable(),
      selectedFactsHash: z.string().regex(/^sha256:[a-f0-9]{64}$/).nullable(),
      executionId: executionId.nullable(),
      errorCode: z.enum(['RUNNER_ENV_CHANGED', 'RUNNER_UNAVAILABLE', 'NATIVE_AUTHORIZATION_REVOKED']).nullable(),
      error: z.string().nullable(),
      sourceDigest: z.string().regex(/^sha256:[a-f0-9]{64}$/).nullable(),
      // 产物 manifest：只有 runner 上报过（终态 result）才非 null。GET native build 用它把同源产物
      // 清单回传给 client，client 据此拉取，而不是盲信一个 rsync 路径。
      artifactManifest: nativeArtifactManifest.nullable(),
      createdAt: timestampMs,
      assignedAt: timestampMs.nullable(),
      finishedAt: timestampMs.nullable(),
    })
    export type NativeJobSummary = z.infer<typeof nativeJobSummary>

// ─────────────────────────────────────────────
// 心跳：activeJobs / activeReservations（B5 对账，manager/02 心跳段）
// ─────────────────────────────────────────────

export const activeJobEntry = z.object({
  jobId,
  executionId,
  // 2026-08-30：与 postJobStatus.req.phase 同一个理由改用 runnerPhaseInput——heartbeat 每
  // 10s 一次，enum 校验失败会让整条心跳 400，滚动升级混部期间会刷一片这类告警。见
  // common.ts::runnerPhaseInput 的注释与 manager/src/lib/runner-phase.ts::normalizeRunnerPhase。
  // 2026-08-30（qa 真机验证发现的缺口）：这里原本是必填——从不上报 phase 的 runner（比如
  // iOS native runner）如果心跳里 activeJobs 缺 phase 字段，会被这里拒成 400 INVALID_BODY，
  // 跟 postJobStatus.phase 早已是 optional 的容忍口径不一致。改成 optional 与之对齐；
  // normalizeRunnerPhase(undefined, ...) 本来就按"runner 从不上报"处理（落 null、不记日志）。
  phase: runnerPhaseInput.optional(),
})
export type ActiveJobEntry = z.infer<typeof activeJobEntry>

export const activeReservationEntry = z.object({
  reservationId,
  expiresAt: timestampMs,
})
export type ActiveReservationEntry = z.infer<typeof activeReservationEntry>

// runner 自身 healthz 用的执行条目：比 activeJobEntry 多一个 startedAt
// 2026-08-30（reviewer 复核 9dc7831 发现的同类隐患）：manager 目前不轮询 runner /healthz
// （见 constants.ts），这个字段不是活的校验路径，但值域与 postJobStatus.phase/heartbeat
// activeJobs.phase 是同一根——一旦哪天接上 healthz 轮询，enum 收紧同样会让新值直接被拒。
// 趁改动记忆新鲜一并放宽，不必等到轮询接上才踩同一个坑第二次。
export const activeExecutionEntry = z.object({
  jobId,
  executionId,
  phase: runnerPhaseInput,
  startedAt: timestampMs,
})
export type ActiveExecutionEntry = z.infer<typeof activeExecutionEntry>

// ─────────────────────────────────────────────
// healthz（camelCase 全字段，历史接缝 C2 已冻结，见 testing/01 §3.1）
// ─────────────────────────────────────────────

export const runnerHealthz = z.object({
  status: z.enum(['ok', 'degraded']),
  runnerId,
  epoch: z.number().int().nonnegative(),
  slots: z.object({
    total: z.number().int().positive(),
    busy: z.number().int().nonnegative(),
  }),
  activeExecutions: z.array(activeExecutionEntry),
  diskFreePct: percentage,
  diskTotalBytes: bytesCount,
  managerReachable: z.boolean(),
})
export type RunnerHealthz = z.infer<typeof runnerHealthz>

// ─────────────────────────────────────────────
// token（页面 / 注册响应会返回的展示形状；hash 永不出现在协议里）
// ─────────────────────────────────────────────

export const tokenSummary = z.object({
  id: z.string().min(1),
  kind: z.enum(['bootstrap', 'runner', 'page']),
  role: tokenRole,
  name: z.string().nullable(),
  createdAt: timestampMs,
  lastUsedAt: timestampMs.nullable(),
  revokedAt: timestampMs.nullable(),
})
export type TokenSummary = z.infer<typeof tokenSummary>
