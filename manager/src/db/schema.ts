// manager/src/db/schema.ts
//
// 五张表的 Drizzle 定义，逐字段对齐 docs/manager/01-数据模型.md「完整 Drizzle Schema」。
// 字段名、类型、可空性、索引全部照抄；唯一的判断性调整记在 jobs.artifactsResult 那行注释里。

import { sql } from 'drizzle-orm'
import { foreignKey, index, integer, primaryKey, real, sqliteTable, text, uniqueIndex } from 'drizzle-orm/sqlite-core'
import { JOB_STATUSES } from '../core/model/types.ts'
import type { JobErrorCode } from '../core/model/types.ts'
import type { ArtifactResultItem, JobConfig } from '../../schema/entities.ts'
import type { AllocationStats, ExecutionStats, PullFallbackReason, PullFailureCode, PullFailureStage, PullNetworkPathSummary, RunnerPhase, SyncStats } from '../../schema/common.ts'
import type { EndpointDescriptor } from '../../schema/network.ts'

// ─────────────────────────────────────────────
// projects / 机器 Endpoint —— 身份与资源归属
// ─────────────────────────────────────────────
// 身份模型改造（定稿 15）：三层分离——网络身份（Endpoint 绑「机器」）、授权（project token）、
// 资源归属（project+workspaceTag）。projects 是授权主体，**不拥有 Endpoint**（Endpoint 属于机器，
// 与项目无关，见 networkEndpoints.kind='machine'）。旧 devices 表已废弃，不再承担身份。
export const projects = sqliteTable(
  'projects',
  {
    id: text('id').primaryKey(), // 'prj_' + nanoid(12)
    name: text('name').notNull(),
    // 'archived' = 归档（docs/design/23 §五 A）：管理页"归档"操作,不是删除——行保留、
    // 全部 token 一并撤销、GET 默认不再显示,名字通过下面的条件唯一索引释放给同名新项目复用。
    // 🔴 这一列原来的第二个值是 'replaced'——身份模型改造前 devices 表"同名顶替"语义的复制
    // 粘贴残留,从未被任何路由写入或读取过（全仓库唯一写入点是本文件下方 api-projects.ts
    // 建 project 时的 state:'active',推翻过程见 docs/design/23 §四）。2026-09-04 改成
    // 'archived' 时一并清掉这个死值,不要既加新值又留旧的死值。
    state: text('state', { enum: ['active', 'archived'] }).notNull().default('active'),
    createdAt: integer('created_at').notNull(),
    // 项目说明（用户追加需求,2026-09-04）：纯展示字段,不参与鉴权/调度/唯一性判定。
    // 存量项目留 NULL、不回填——没有诚实的数据源（不知道那些项目是干什么的,编了就是假的,
    // 用户明确要求自己填）。长度上限在 zod 层控制（schema/api.ts::createProject/
    // patchProject），这里不加 CHECK 约束（本仓库目前不用 CHECK 约束）。
    description: text('description'),
    // native 授权是现有 project/token 身份体系内的服务端策略，不另建登录体系。
    // 默认空/false = 老项目没有 macOS native 权限，杜绝“新 endpoint 一上线所有 project 都能签名”。
    allowedExecutorKinds: text('allowed_executor_kinds', { mode: 'json' }).$type<string[]>().notNull().default([]),
    allowedNativeTargets: text('allowed_native_targets', { mode: 'json' }).$type<string[]>().notNull().default([]),
    allowUnsignedNative: integer('allow_unsigned_native', { mode: 'boolean' }).notNull().default(false),
    allowSigning: integer('allow_signing', { mode: 'boolean' }).notNull().default(false),
  },
  (t) => [
    // 条件唯一索引（只对 state='active' 生效）：归档后旧名字被释放,可以用同名重新接入
    // （docs/design/23 §五 A.2「名字复用」）。照抄本文件里已有先例 network_endpoints_runner_uq
    // 的写法（下方 networkEndpoints 表）,不发明第二种条件唯一索引写法。
    // DDL 见 drizzle/0017_project_archive_name_reuse.sql（DROP + 按条件 CREATE）。
    uniqueIndex('projects_name_uq').on(t.name).where(sql`${t.state} = 'active'`),
  ],
)

export const runners = sqliteTable(
  'runners',
  {
    id: text('id').primaryKey(), // 'run_' + nanoid(12)
    name: text('name').notNull(),
    hostname: text('hostname').notNull(),
    httpUrl: text('http_url').notNull(),
    labels: text('labels', { mode: 'json' }).$type<string[]>().notNull().default([]), // 纯展示（例："linux","24core"），从未被任何调度/匹配逻辑读取
    // docs/design/26 准则 3（2026-09-06 拍板）：调度用的归属标记，「这台机器归谁用」，
    // 不是「这台机器能干什么」——manager 只做 job.tags ⊆ runner.tags 的集合运算
    // （picker.ts pickFromCandidates），不检测、不校验能力，那是配机器的人的责任。
    // 🔴 别跟上面的 labels 混用/复用：labels 至今没有任何消费方去匹配它，是纯展示字段；
    // tags 从今天起是调度会读的字段，两者语义一旦合流，以后谁都不知道改 labels 会不会
    // 悄悄影响调度。默认 []：注册时不声明 tags 的 runner 视为"归属未配置"。
    // 🔴 2026-09-08 语义收紧：空 tags 的 job 不再能派给任何 runner，只能派给同样是空
    // tags 的 runner——见 `lib/tags.ts::runnerSatisfiesJobTags` 的文档注释。
    // 🔴 2026-09-18（docs/design/39 阶段 1）：这一列是**唯一真相源**，写入点只有一个——
    // `PATCH /api/runners/:id`（管理页 / API）。心跳请求体与注册请求体里仍然带着 `tags`
    // 字段（旧 runner 还在发，删字段会让它们 400 掉线），但 manager **故意忽略它**：
    // 收下、不写库。见 `routes/runners.ts` 心跳侧那条注释。
    // 曾经与之并存的 `reported_tags` / `tags_managed_by_manager` / `tags_managed_at`
    // 三列已随 0035 迁移删除——"effective vs reported 双值"这个概念不存在了。
    tags: text('tags', { mode: 'json' }).$type<string[]>().notNull().default([]),
    maxConcurrent: integer('max_concurrent').notNull().default(1),
    workspaceRoot: text('workspace_root').notNull(),
    // 🔴 docs/design/26 阶段 1（④，2026-09-06 拍板）：这一列的真实语义是「这台 runner 走
    // 哪一套【控制协议】（v1 Docker 长连接轮询 vs v2 native 独立协议）」，不是「这台机器
    // 本地怎么执行构建」——`'docker'` 现在同时覆盖两种本地执行策略：真正起容器
    // （`crates/forge-runner/src/exec/docker.rs`）和直接在宿主进程执行
    // （`exec/host.rs`，准则 3：tag 表示归谁用，manager 不关心也不该关心它是不是真的在
    // 跑 Docker）。选择「不新增 DB 值」是刻意的：manager 只关心线协议兼容性，本地执行策略
    // 是 runner 自己的事——新增一个 `'host'` 值只会诱使调用方去按它做本不该在这一层做的
    // 判断。⇒ **任何要回答"这台机器物理上怎么跑构建"的查询，去看 `tags`/`labels`，
    // 不要以为这一列告诉你答案**；这一列只回答"该发哪种协议的请求给它"。
    // 默认 docker 保持既有 v1 注册/调度语义；native runner 仅由 /v2/native-runners/register 建立。
    executorKind: text('executor_kind', { enum: ['docker', 'native'] }).notNull().default('docker'),
    nativeFacts: text('native_facts', { mode: 'json' }).$type<import('../../schema/entities.ts').RunnerFactSnapshot>(),
    nativeFactsHash: text('native_facts_hash'),
    nativeFactsObservedAt: integer('native_facts_observed_at'),
    // v2 native 的版本协商与 v1 Docker 控制面分列保存；native 请求绝不能覆盖 v1 header observation。
    nativeProtocolDigest: text('native_protocol_digest'),
    nativeProtocolRevision: integer('native_protocol_revision'),
    nativeProtocolMinPeerRevision: integer('native_protocol_min_peer_revision'),
    nativeProtocolObservedAt: integer('native_protocol_observed_at'),
    diskFreePct: real('disk_free_pct'),
    diskTotal: integer('disk_total_bytes'),
    state: text('state', { enum: ['active', 'disabled'] }).notNull().default('active'),
    // 【2026-09-04 补，state 变更审计】runner-pool-3 被 disabled 之后事后完全查不出"什么时候"
    // ——心跳照常、管理页显示在线，只是不再领活，是个"错了但什么都不响"的状态。只记时间，
    // **不记"谁"**：当前系统只有一个管理账号，加一列"操作者"会是永远相同的常量，那不是
    // 审计，是**看起来有审计、实际什么都没记**的字段（用户明确要求，见团队沟通记录）。
    // 语义：`state` 通过 PATCH /api/runners/:id 真正发生变化（新值 ≠ 旧值）时更新，
    // no-op PATCH（重复设成当前值）不刷新——避免把"最近一次真正的变更"冲掉。历史行留
    // NULL（改动之前没有这个事实，不回填、不伪造）。
    retiredAt: integer('retired_at'), // 退役保留历史引用；不可重新启用
    stateChangedAt: integer('state_changed_at'),
    // 原因是可选的，只有管理页禁用交互提供了输入框才有意义写——没有填写入口的原因字段
    // 永远是 null，那是"看起来有审计、实际什么都没记"，比不加还糟（用户原话）。启用
    // （state→active）时清空：disable 的原因对一台已经重新启用的 runner 是过期信息。
    stateChangeReason: text('state_change_reason'),
    // online/offline 不是列——由 lastHeartbeatAt 推导，查询时算，不存不需要维护一致性的值。
    epoch: integer('epoch').notNull().default(0),
    lastHeartbeatAt: integer('last_heartbeat_at'),
    // #58：runner 最近一次在控制面 headers 中自报的协议事实。compatibility 不是持久化布尔值：
    // manager 升级后要拿当前期望值即时重算，旧 runner 立刻在页面变黄/红，不等下一次回写。
    controlProtocolDigest: text('control_protocol_digest'),
    controlProtocolRevision: integer('control_protocol_revision'),
    controlProtocolMinPeerRevision: integer('control_protocol_min_peer_revision'),
    protocolObservedAt: integer('protocol_observed_at'),
    tunnelWireVersion: integer('tunnel_wire_version'),
    // #74：runner 在 header `X-Forge-Runner-Capabilities` 里自报的 per-job 能力集合（能力名数组）。
    // 与 digest/revision 一样是「观测到的事实」，compatibility 判定之外的独立维度——调度按
    // 「job 所需能力 ⊆ runner 已报能力」过滤，缺能力 ≠ 协议不兼容。
    runnerCapabilities: text('runner_capabilities', { mode: 'json' }).$type<string[]>(),
    // D 档 T05：runner 在 header `X-Forge-Runner-Capability-Digests` 里自报的 optional capability
    // digest（`{ capabilityName: digest }`）。与 runnerCapabilities（名）配套，只观测/展示，不参与
    // baseline 兼容判定。13-02 §二原文叫 `capabilities`/`capabilityDigests`，这里沿用 #74 已上线的
    // `runnerCapabilities`（名）+ 新增 `capabilityDigests`（digest），不重命名已生产在用的列。
    capabilityDigests: text('capability_digests', { mode: 'json' }).$type<Record<string, string>>(),
    // D 档 T06：runner 的 Iroh Endpoint 台账。irohEndpointId 是「页面与热查询投影」，
    // 唯一性与 Relay callout 的真相源在 networkEndpoints 表（见下方）——绑定/撤销必须同一事务
    // 维护两处（13-02 §2.2）。
    irohEndpointId: text('iroh_endpoint_id'),
    irohEndpointBoundAt: integer('iroh_endpoint_bound_at'),
    irohEndpointRevokedAt: integer('iroh_endpoint_revoked_at'),
    irohEndpointAddr: text('iroh_endpoint_addr', { mode: 'json' }).$type<EndpointDescriptor>(),
    irohEndpointUpdatedAt: integer('iroh_endpoint_updated_at'),
    // 部署维护窗口与 Runner 优雅退出宽限（防升级部署期间误报离线告警与派发新任务）：
    // - maintenanceUntil / maintenanceReason / maintenanceStartEpoch：管理员通过 POST /api/runners/:id/maintenance 写入，
    //   带着严格更高 epoch（> maintenanceStartEpoch）的新心跳到来或管理员 DELETE 时自动清零；超期后巡检兜底告警。
    // - gracefulShutdownUntil / gracefulShutdownEpoch：Runner 收到 SIGTERM/SIGINT 后退出前上报，
    //   自动放宽离线宽限（如 180s），新 epoch 心跳到来自动清零。
    maintenanceUntil: integer('maintenance_until'),
    maintenanceReason: text('maintenance_reason'),
    maintenanceStartEpoch: integer('maintenance_start_epoch'),
    gracefulShutdownUntil: integer('graceful_shutdown_until'),
    gracefulShutdownEpoch: integer('graceful_shutdown_epoch'),
    createdAt: integer('created_at').notNull(),
  },
  (t) => [uniqueIndex('runners_name_uq').on(t.name)],
)

// ─────────────────────────────────────────────
// tokens —— 三类凭据（只存 hash）
// ─────────────────────────────────────────────
export const tokens = sqliteTable(
  'tokens',
  {
    id: text('id').primaryKey(), // 'tok_' + nanoid(12)
    // ⚠️ 'device' 是 M0 物理残留（docs/design/16 §4.6 P0）：代码已不再写入这个值
    // （routes 里没有任何地方创建 kind='device' 的行），但物理列/枚举保留到下一 tag
    // 的 DDL 清理——与 schema-migration-parity.test.ts 的 KNOWN_PHYSICAL_RESIDUE 同一个
    // 拆分，届时一起清空。
    // 'release'（2026-09-04，docs/design/24 §6.5 改稿）：CLI 发布凭据，明文前缀 `fgk_`。
    // 归在 tokens 表而不是新开一张表、也不是环境变量，依据是仓库新定的通用原则
    // "能在管理页配置的东西一律不用 env"（§二.3）——发布凭据需要**轮换、撤销、看到最后一次
    // 使用时间**，env 变量这三样一样都给不了：改 env 要重启容器，且改完之后没人知道旧值
    // 是不是还在被谁用着。projectId/runnerId 与 'page' 一样留空（它不绑项目也不绑机器）。
    // ⚠️ 加这个枚举值**不需要配套迁移**：tokens.kind 建表时是裸 `text NOT NULL`
    //（0000_wakeful_excalibur.sql:73 起，没有 CHECK），0005/0008 对 tokens 只 ADD COLUMN；
    // 与下面 networkEndpoints.kind 那条"TS 枚举收窄不生成 SQLite CHECK"是同一件事。
    kind: text('kind', { enum: ['bootstrap', 'device', 'project', 'runner', 'page', 'release'] }).notNull(),
    role: text('role', { enum: ['admin', 'readonly'] }).notNull().default('admin'),
    hash: text('hash').notNull(), // sha256(token 明文)
    projectId: text('project_id').references(() => projects.id),
    runnerId: text('runner_id').references(() => runners.id),
    name: text('name'),
    // null/[] 是普通 project token；仅 export-development 要求 token 显式带该 action scope。
    actionScopes: text('action_scopes', { mode: 'json' }).$type<string[]>(),
    createdAt: integer('created_at').notNull(),
    lastUsedAt: integer('last_used_at'),
    revokedAt: integer('revoked_at'),
  },
  (t) => [uniqueIndex('tokens_hash_uq').on(t.hash),  index('tokens_project_idx').on(t.projectId)],
)
// bootstrap token 不在此表：来自环境变量 FORGE_BOOTSTRAP_KEY，比对后即用即弃。

// ─────────────────────────────────────────────
// jobs —— 构建任务（核心表）
// ─────────────────────────────────────────────
export const jobs = sqliteTable(
  'jobs',
  {
    id: text('id').primaryKey(), // 'job_' + nanoid(12)
    projectId: text('project_id').notNull().references(() => projects.id),
    project: text('project').notNull(),
    // 决策 C：工作目录分片 id（client 从 ~/.forge/state/ 读，步骤 3 接入）。参与 workspace 定位
    // （JobSpec.workspace 的 tag 层），与 projectId/project 一起构成资源归属三元组。
    workspaceTag: text('workspace_tag'),
    // 决策 4：展示用元数据，永不参与鉴权/调度/workspace 定位，只用于展示。
    clientEndpointId: text('client_endpoint_id'), // 机器标识（可信、唯一，来自 capability 的 client endpoint）
    submittedByHostname: text('submitted_by_hostname'), // 人类可读，可伪造、可撞名，只给人看
    // 🔴 **提交那一刻**的机器标识，写入后任何路径都不改写（对比上面的 client_endpoint_id：
    // 它会被任何一次 pull/attach 改写，语义其实是"最近谁申请过凭据"）。用途是归属展示 +
    // 认领，**不是鉴权**。不可变性是结构性的：只出现在 model-bridge 的 INSERT-only 内容块，
    // 不在 `jobToStateColumns()` 里 ⇒ 状态迁移不可能重写它。
    // ⚠️ **不要给它写 `.set()`。** 两道守卫盯着：src/__tests__/immutable-job-columns.test.ts
    // 扫源码找 `.set()`，另有一条行为测试走真实状态迁移 + 两个 capability 路由。
    submittedByEndpointId: text('submitted_by_endpoint_id'),
    // ——— 客户端环境诊断（迁移 0032，2026-09-16）———
    // 详情页要能回答"这次构建是哪个 client 发的、什么环境"——出问题时先排除客户端环境。
    // **全部是提交那一刻写入、之后任何路径都不改写的展示字段**，跟 submittedByEndpointId
    // 同一类，因此刻意做成同一形态：只出现在 model-bridge 的 INSERT-only 内容块里，
    // **不在 `jobToStateColumns()` 里** ⇒ 状态迁移不可能重写它们（不可变性是结构性的，
    // 不靠人记得）。⚠️ **不要给任何一列写 `.set()`**：`src/__tests__/immutable-job-columns.test.ts`
    // 会扫源码找 `.set()`，新列已登记进它的清单。
    //
    // 🔴 可信度：**客户端自报、可伪造**（比 submitted_by_hostname 更低一档——那个至少是
    // "机器说自己叫什么"，这六个是"客户端程序说自己是啥"）⇒ 诊断线索，不是审计证据。
    // 🔴 `client_git_dirty` 用 NULL 表示"没测出来"（不是 git 工程 / git 层不可用），
    // **不能用 0/false 代替**——两者在详情页上是"未记录"和"干净"两条不同的话（§㉞）。
    // 六列全可空：旧 job 为 null 且**不回填**（那一刻的环境信息没人记下来，事后补的是编的）。
    clientVersion: text('client_version'), // 如 "v0.14.1-3-gabc1234"（env!("FORGE_VERSION")）
    clientPlatform: text('client_platform'), // 如 "macos-arm64"（与自更新选产物同一个串）
    clientOsVersion: text('client_os_version'), // 如 "macOS 14.5 (23F79)"，原文串，不归一化
    clientGitCommit: text('client_git_commit'), // 提交时 HEAD 的完整 sha（40 位），不是短 sha
    // null = 没测出来；false = 测过，且**用户自己的**代码没有未提交改动（forge 自己写下的
    // `.forge/.gitignore`/`config.toml` 按路径排除在外，见 `gitlocal/status.rs` 的判据）。
    clientGitDirty: integer('client_git_dirty', { mode: 'boolean' }),
    clientInvokedVia: text('client_invoked_via'), // 谁发起的，当前恒为 "cli"
    transport: text('transport', { enum: ['iroh', 'http'] }),
    runnerId: text('runner_id').references(() => runners.id), // 可空：waiting 尚未分配 runner

    // ——— 任务内容 ———
    command: text('command', { mode: 'json' }).$type<string[]>().notNull(),
    artifacts: text('artifacts', { mode: 'json' }).$type<string[]>().notNull(),
    // 🔴 2026-09-07 起可空：host executor 的 job 可能完全没有镜像（`config.image.source
    // === 'none'`）——host executor 不碰 `spec.image`（`crates/forge-runner/src/exec/host.rs`
    // 从不读它），要求它必须有一个真实镜像名违反 docs/design/26 准则 5（系统不预设用户要
    // 构建什么：一个不用容器的工程被要求声明一个它永远不会用的容器镜像）。**用 NULL 而不是
    // 空字符串**——空字符串是一个哨兵值，跟"传参出错/数据写坏"在存储里完全同形，管理页/
    // 查询没法区分"这个 job 不需要镜像"和"这条记录有问题"；NULL 是这个仓库一贯的"明确
    // 没有"表达方式（跟 `runnerId` 同一个模式，见上面注释）。
    imageTag: text('image_tag'),
    config: text('config', { mode: 'json' }).$type<JobConfig>().notNull(),
    syncRulesHash: text('sync_rules_hash').notNull(),

    // ——— 状态机（JOB_STATUSES 与 core/model/types.ts 同一份真相源，不在这里另开一份枚举） ———
    status: text('status', { enum: JOB_STATUSES }).notNull(),

    // ——— 凭据 ———
    jobSecret: text('job_secret').notNull(), // 明文存储，理由见 manager/01
    jobSecretExpiresAt: integer('job_secret_expires_at'),

    // ——— 租约 ———
    leaseExpiresAt: integer('lease_expires_at'),

    // ——— 版本预留 reservation（不变量 2） ———
    reservationId: text('reservation_id'),
    reservedVersion: integer('reserved_version'),

    // ——— 执行期 fencing（B5） ———
    runnerEpoch: integer('runner_epoch'),
    executionId: text('execution_id'),
    uncertainSince: integer('uncertain_since'),

    // ——— 取消（MAJOR 1） ———
    cancelRequestedAt: integer('cancel_requested_at'),
    cancelAckAt: integer('cancel_ack_at'),
    // 取消发起方（迁移 0017，2026-09-04）。**两列而不是一列**：管理页当前只有一个管理账号
    // ⇒ canceled_by 在那侧很可能是常量，但 canceled_by_kind 始终能区分"CLI 取消 vs 管理页
    // 取消 vs 被 --replace 顺带取消"。合成一列会逼消费方解析字符串，且常量那侧看起来记了
    // 东西、实际没有区分度。⚠️ 三条产生 canceled 的路径都要写，少一条那条路径就是 NULL，
    // 而 NULL 已被"改动之前的历史行"占用 ⇒ "没记录"和"没实现"同形。
    canceledByKind: text('canceled_by_kind').$type<'project-token' | 'admin-session' | 'replace'>(),
    canceledBy: text('canceled_by'),
    cancelFenced: integer('cancel_fenced', { mode: 'boolean' }).notNull().default(false),

    // ——— 时间线 ———
    createdAt: integer('created_at').notNull(),
    promotedAt: integer('promoted_at'),
    readyAt: integer('ready_at'),
    assignedAt: integer('assigned_at'),
    startedAt: integer('started_at'),
    finishedAt: integer('finished_at'),

    // ——— 结果 ———
    // manager/01 的示例类型写的是 ArtifactInfo[]，但 ArtifactInfo（entities.ts）要求 downloadUrl——
    // 那是 API 响应时用 runner.httpUrl 现拼的派生字段，不是 runner 上报时真正携带的内容。
    // DB 存的是 runner 在 POST /v1/jobs/:id/result 里实际发的东西，字段形状是
    // ArtifactResultItem（index/name/relativePath/size/sha256，无 downloadUrl）——存哪个字段
    // 就该用哪个类型标注，downloadUrl 留给读路径按需拼接，不落库。
    artifactsResult: text('artifacts_result', { mode: 'json' }).$type<ArtifactResultItem[]>(),
    error: text('error'),
    // 🔴 `$type<JobErrorCode>()` 不是装饰，它是"谁保证这一列只有那几个值"这件事的**编译期落点**。
    //
    // 【为什么需要它】SQLite/drizzle 的 `text()` 推出来是 `string | null`，比真实取值域宽。
    // 保证它的地方（`core/model/types.ts` 的 `Job.errorCode: JobErrorCode | null`，写入只经
    // `db/model-bridge.ts` 的 persistTransition）与使用它的地方（读回来投影给 API）之间隔着
    // **一整个数据库**——类型在往返中丢了，于是读侧只能各自 `as` 回去。2026-08-27 之前真的有
    // 两处在做同一个 `as`（model-bridge 的 rowToJob、lib/job-summary 的投影）。
    //
    // ⚠️ **这个形状正是当天修的那个缺陷的雏形**：一个"我保证它只会是这几个值"的断言，而保证它
    // 的地方和使用它的地方彼此看不见（`reclaimTargets` 当时也是——实现"保证"发 projectId，
    // 契约却写着旧的 deviceId，中间隔着生成的 Rust 类型；现行契约已改为 projectId + workspaceTag）。标上 `$type` 之后，**读侧不再需要任何
    // 断言**，新增一个 errorCode 而忘了更新联合类型会在写入处直接编译失败。
    //
    // 取值域的单一真相源是 `manager/schema/common.ts` 的 `jobErrorCode`（zod）；
    // 数据库层面**没有** CHECK 约束（本仓库目前不用 CHECK，见 schema-migration-parity 测试的
    // 「覆盖范围与已知边界」），所以这一行是唯一的守门人。
    errorCode: text('error_code').$type<JobErrorCode>(), // RUNNER_RESTARTED | EXECUTION_LOST | LEASE_EXPIRED | IMAGE_FAILED | NO_ARTIFACT | …
    allocationStats: text('allocation_stats', { mode: 'json' }).$type<AllocationStats>(),
    syncStats: text('sync_stats', { mode: 'json' }).$type<SyncStats>(),
    executionStats: text('execution_stats', { mode: 'json' }).$type<ExecutionStats>(),
    // T7：runner 当前执行阶段（image-build/running/collecting）——纯展示列，不是状态机拥有的
    // 列（状态机决策从不读它）。写入方是 /status 的 assigned ping 与 running/collecting 上报、
    // 以及 heartbeat 的 activeJobs.phase 校准（见 routes/jobs.ts、routes/runners.ts）。
    // 值域与 common.ts::runnerPhase 一致；`$type` 是读侧的编译期守门人（同 errorCode 列）。
    // 2026-08-30（reviewer 复核 9dc7831 发现）：normalizeRunnerPhase 会把未知值/缺省值都
    // 写成 null（不是恒非空），`RunnerPhase`（非空）曾经准是因为写路径当时从不写 null——
    // 现在会，类型注解必须跟上，否则是编译期通过、读侧被谎报成非空的类型谎言。
    phase: text('phase').$type<RunnerPhase | null>(),

    // ——— 合成测试构建的隐藏开关（迁移 0034，2026-09-16）———
    // 起因：测试脚本每跑一次就在生产库里留一条合成构建（实测 31 个 `winTestHost (xxx)`、全库约
    // 1/5，其中 38% 故意失败，把成功率拉低约 7 个百分点）。这一列是把它从**展示层**拿掉的开关。
    //   NULL      = 可见（**新 job 一律是这个**，`model-bridge` 的 INSERT 不写这一列）
    //   非 NULL   = 被隐藏，值是隐藏时刻（epoch ms；只作展示/审计，幂等重隐藏**不刷新**它）
    //
    // 🔴 **NULL ≠ 0**：NULL 是"没被隐藏"，0 是"1970-01-01 被隐藏的"。哨兵值跟真值在存储里
    // 完全同形——跟 0032 的 `client_git_dirty`（NULL = 没测出来）同一个理由，**不要给它默认值**。
    //
    // 🔴 **不要把它登记进 `src/__tests__/immutable-job-columns.test.ts`**：那个清单管的是
    // "提交那一刻写入、之后永不改写"的列，而这一列的整个存在意义就是**事后**被写一次
    // （hide/unhide 的 UPDATE，见 `lib/job-hide.ts`）。同理也**不要**把它塞进
    // `jobToStateColumns()`——那条是状态迁移与 INSERT 共用的。
    //
    // 🔴 **读它的只有展示层**（`api-jobs` 列表 + `api-dashboard` 统计 + `api-projects.ts` 的
    // 工程维度构建计数：`grep -rn 'isNull(jobsTable.hiddenAt)' manager/src/routes` 正好这三处；
    // `lib/job-hide.ts` 里那个同名的 `isNull(jobs.hiddenAt)` 是 UPDATE 的**幂等那一半**，
    // 不是展示点）。调度层（`model-bridge.ts` 的四个装载器 / `lib/queue.ts` / `lib/heartbeat.ts`）
    // **绝不读它**。
    // ⚠️ 别再写"否则被隐藏那台机器上的测试构建自己就跑不了了"——**那条路径不存在**
    // （2026-09-16 独立审查 F8：`busyWithProject` / `findActiveJob` 那几处只看非终态）。
    // 🔴 **往调度层加过滤的真实后果有四类，不是一个**（同一轮审查 F8 + F8(d) 逐支实测）：
    //   ① **落哪台机器变了**——`core/model/picker.ts` 的 `runnerSideFailedRecently`（runner 侧
    //      失败软降级）与 `preferredRunnerId`（粘性）都只读**终态行**；少看几条就会把同一台
    //      机器在两条路径上判成不同状态。**这是"数字悄悄错掉"的那一类。**
    //   ② **ETA 估计值变了**——`lib/queue.ts` 的 `medianDurationForWaiting` /
    //      `medianDurationForRunner` 按 `status='succeeded'` 取样本，样本不足 3 条时还会让
    //      ETA 直接变 `null`。
    //   ③ **这三处是 no-op**——`busyWithProject` / `findActiveJob` / `lib/heartbeat.ts` 的三处
    //      查询只取非终态，而 hidden 只可能落在终态行上。**这一支"没有后果"是结构性的**，
    //      不是"还没查出来"。
    //   ④ 🔴 **那一行直接拿不到了**——`loadJobAndItsWaitingPeers`（`Selector` 的
    //      `{kind:'byJobId'}`）把**目标行本身**读出来 ⇒ 加过滤会让 `GET /api/jobs/:id` 与
    //      `GET /v1/builds/:id`（`forge pull` 走的就是它）直接抛 `JOB_NOT_FOUND`。
    //      **这一支不是"值变了"，是"东西没了"**——F8 第一版把它并进了 ①，而消费方感知完全不同。
    // **方向对、机制写错最难被发现**——结论对，所以没人会回头查那个理由。
    // 真正的守卫是 `docs/design/38` §七 的 MUT-3（往装载器加过滤 ⇒ 必须有测试变红），不是这段
    // 注释；它的覆盖面见 `src/__tests__/api-job-hide.test.ts` 那条用例的尾注：`all` / `byProject` /
    // `byJobId` 三个入口都有红，`byRunnerId` 与 `lib/heartbeat.ts` 是**正确的绿**（等价重写），
    // `lib/queue.ts` 那个真实的缺口已由 `src/lib/__tests__/queue-project-key.test.ts` 关掉
    // ——**两条取数路径各一条用例**：窄档（`(runnerId, projectId, project)`）与 **wide 退化档**
    // （窄档 < `MIN_SAMPLES` 时退到"该 runner 全部成功构建的中位数"）。⚠️ wide 那条不是凑数：
    // **新工程头几次构建没有历史样本是常态**，那时 wide 是唯一的 ETA 来源，被过滤就静默变 `null`。
    // ⚠️ **仍未覆盖的一格（刻意不补）**：窄档与 wide **都不足** `MIN_SAMPLES` ⇒ 返回 `null` 那条路里
    // 涉及 hidden 的形状（夹具要卡 2↔3 边界，生产可达性低）——**别读成"这一支全绿"**。
    // ⚠️ 行号一律不写在这里：同一批改动实测过一遍，写下的 8 处行号里 7 处在提交后不落在它声称
    // 的那一行（提交自己给那些文件加了注释块）。§111：引用位置写名字，行号只对不会动的东西成立。
    hiddenAt: integer('hidden_at'),
  },
  (t) => [
    index('jobs_project_created_idx').on(t.projectId, t.project, t.createdAt),
    index('jobs_runner_status_idx').on(t.runnerId, t.status),
    index('jobs_status_idx').on(t.status),
    index('jobs_created_idx').on(t.createdAt),
    // 0034：这条索引服务的是**反向**查询——"哪些被隐藏了"（`hidden_at IS NOT NULL`），
    // 以及 `UPDATE … WHERE hidden_at IS NULL` 的候选行定位。
    // ⚠️ **别指望它加速列表/统计的 `WHERE hidden_at IS NULL`**：那一侧命中的是绝大多数行
    // （可见 job 是常态），用不用它都比全表扫省不了多少——加它是为了让"被隐藏的那一小撮"
    // 查得动，不是为了让排除过滤变快。
    index('jobs_hidden_idx').on(t.hiddenAt),
    // 0039：热路径查询与聚合覆盖索引（dashboard 7日成功率 + queue sampleDurations、
    // alert-watcher 连续无改动失败降级检查、全局占槽与状态分页排序）。
    index('jobs_finished_status_idx').on(t.status, t.finishedAt),
    index('jobs_runner_proj_tag_idx').on(t.runnerId, t.project, t.workspaceTag, t.finishedAt),
    index('jobs_status_created_idx').on(t.status, t.createdAt),
  ],
)

// ─────────────────────────────────────────────
// nativeJobs —— v2 macOS native 生命周期。独立表而不是给 jobs/JobSpec 加 optional 字段：
// 生产 Docker v1 runner 的 wire、状态机和 data plane 均不读取 native payload。
// ─────────────────────────────────────────────
export const nativeJobs = sqliteTable(
  'native_jobs',
  {
    id: text('id').primaryKey(),
    projectId: text('project_id').notNull().references(() => projects.id),
    project: text('project').notNull(),
    // promotion 必须重新检查提交 token 是否已撤销；只存 projectId 会把“调用权限已撤销”静默丢掉。
    submitTokenId: text('submit_token_id').notNull().references(() => tokens.id),
    workspaceTag: text('workspace_tag'),
    target: text('target', { enum: ['ios.preflight', 'ios.simulator-build', 'ios.unsigned-device-build', 'ios.device-build', 'ios.archive', 'ios.export-development'] }).notNull(),
    simulatorHostArch: text('simulator_host_arch', { enum: ['arm64', 'x86_64'] }),
    runnerId: text('runner_id').references(() => runners.id),
    // 调用方在提交时点名的 runner（client `--runner`，仅测试/排障）；不指定为 NULL。
    //
    // 🔴 必须与上面的 runnerId 分成两列，不能合用一列：
    //   runnerId          = 实际派给了谁（**结果**；waiting→leased 会被重写，失败重分配还会再写）
    //   requestedRunnerId = 调用方要求的是谁（**意图**；写入后永不改动）
    // 合成一列的话，job 落 waiting 之后的重新分配会把原始意图覆盖掉，promotion 就再也无从
    // 判断"这一次必须是那台机器"——钉选会在排队一轮之后静默失效（错了但什么都不响）。
    requestedRunnerId: text('requested_runner_id').references(() => runners.id),
    status: text('status', { enum: ['waiting', 'leased', 'assigned', 'running', 'succeeded', 'failed', 'canceled'] }).notNull(),
    jobSecret: text('job_secret').notNull(),
    selectedRunnerEpoch: integer('selected_runner_epoch'),
    selectedFactsHash: text('selected_facts_hash'),
    executionId: text('execution_id'),
    // client 在 createNativeBuild 声明的 source digest；runner 产物 manifest 必须原样回带它。
    sourceDigest: text('source_digest'),
    // 终态 result 上报的产物 manifest（JSON 文本，manager 校验同源绑定后落库；非终态为 null）。
    artifactManifest: text('artifact_manifest'),
    errorCode: text('error_code', { enum: ['RUNNER_ENV_CHANGED', 'RUNNER_UNAVAILABLE', 'NATIVE_AUTHORIZATION_REVOKED'] }),
    error: text('error'),
    createdAt: integer('created_at').notNull(),
    assignedAt: integer('assigned_at'),
    finishedAt: integer('finished_at'),
    // facts/epoch drift 后 runner 已真正停止旧 payload 的持久确认；null 时 heartbeat 必须持续下发 fence。
    fenceAckAt: integer('fence_ack_at'),
  },
  (t) => [
    index('native_jobs_project_created_idx').on(t.projectId, t.createdAt),
    index('native_jobs_runner_status_idx').on(t.runnerId, t.status),
    index('native_jobs_status_idx').on(t.status),
  ],
)

// ─────────────────────────────────────────────
// workspaces —— runner 上的工作区清单
// ─────────────────────────────────────────────
export const workspaces = sqliteTable(
  'workspaces',
  {
    runnerId: text('runner_id').notNull().references(() => runners.id),
    projectId: text('project_id').notNull().references(() => projects.id),
    project: text('project').notNull(),
    // 定稿 15 决策 C：按「工作目录」分片的稳定 id（客户端按工作目录绝对路径生成），不是分支名/机器 id。
    workspaceTag: text('workspace_tag').notNull(),
    bytes: integer('bytes').notNull(),
    lastBuildAt: integer('last_build_at').notNull(),
    syncedCommit: text('synced_commit'),
    syncRulesHash: text('sync_rules_hash'),
    manifestVersion: integer('manifest_version'),
  },
  (t) => [
    primaryKey({ columns: [t.runnerId, t.projectId, t.workspaceTag] }),
    index('workspaces_project_idx').on(t.projectId, t.project, t.lastBuildAt),
    index('workspaces_runner_lru_idx').on(t.runnerId, t.lastBuildAt),
  ],
)

// ─────────────────────────────────────────────
// networkChallenges —— Endpoint 绑定 challenge（D 档 T06，13-02 §2.1）
// ─────────────────────────────────────────────
export const networkChallenges = sqliteTable(
  'network_challenges',
  {
    id: text('id').primaryKey(), // 'nch_' + nanoid
    // ⚠️ M1 枚举收窄的物理残留说明：drizzle 的 { enum: [...] } 对 text 列只约束
    // TypeScript（typecheck 层），**不生成 SQLite CHECK 约束**——raw SQL 仍可插入
    // 'machine'，这是运行时层面的残留（同 M0 P0 的"代码不写但物理还在"）。下一 tag
    // 的 DDL 清理时可以顺手补 CHECK 约束把运行时也守住。
    entityKind: text('entity_kind', { enum: ['runner'] }).notNull(),
    entityId: text('entity_id').notNull(),
    nonce: text('nonce').notNull(),
    expiresAt: integer('expires_at').notNull(),
    consumedAt: integer('consumed_at'),
    createdAt: integer('created_at').notNull(),
  },
  (t) => [index('network_challenges_entity_idx').on(t.entityKind, t.entityId, t.expiresAt)],
)

// ─────────────────────────────────────────────
// networkEndpoints —— EndpointId 唯一性注册表（定稿 15 决策 A）
// ─────────────────────────────────────────────
// EndpointId 就是 Ed25519 公钥，天然全局唯一，做主键。三层分离后：Endpoint 是「机器/runner 的
// 网络身份」，与项目无关——kind='machine' 的行走无任何实体（一台机器一行、可做任意多项目）；
// kind='runner' 的行走 runnerId，且 runner 与 Endpoint 是真 1:1（partial unique）。
// 之前把「网络身份」和「授权」焊死在同一张绑定表上的死结由此解开。
export const networkEndpoints = sqliteTable(
  'network_endpoints',
  {
    endpointId: text('endpoint_id').primaryKey(),
    // ⚠️ 同 entity_kind：TS 枚举收窄不产生 SQLite CHECK，raw SQL 仍可插入 'machine'
    // （运行时残留）。下一 tag DDL 清理时可顺手补 CHECK。
    kind: text('kind', { enum: ['runner'] }).notNull(),
    runnerId: text('runner_id').references(() => runners.id), // kind='runner' 时必填；'machine' 为 NULL
    label: text('label'), // hostname，仅展示，不参与任何判定
    boundAt: integer('bound_at').notNull(),
    revokedAt: integer('revoked_at'),
  },
  (t) => [uniqueIndex('network_endpoints_runner_uq').on(t.runnerId).where(sql`${t.kind} = 'runner'`)],
)

// ─────────────────────────────────────────────
// jobReports —— 客户端日志包（2026-08-27「客户端日志上传」）
// ─────────────────────────────────────────────
// 【先讲意图】构建本身出问题有 `forge logs`（从 runner 流式取），**客户端出问题（同步失败、
// 拉产物失败、差量没生效）在此之前哪儿都查不到**——日志不落盘也不上传。这张表是把客户端
// 那一份日志收上来之后的索引：**包体本身在文件系统上**（单份可达 200MB，塞 SQLite blob
// 会让整个库的读写、备份、在线 backup 全部跟着变重），这里只存指针 + 检索所需的元信息。
//
// 传 manager 而不是传 runner 是用户拍板的：故障本身可能就是 runner 不可达，那时候传到
// runner 等于传不上去；manager 是稳定存在的一端。
//
// `jobId` 可空——**这是核心设计点，不是偷懒**：`forge register` 失败、提交 job 前就失败的
// 场景根本没有 jobId，而这些恰恰是最需要日志的时刻。以 `projectId` 作为归属主键（project
// token 鉴权天然带这个身份），jobId 只是"如果有的话，挂到哪个 job 下面"。
export const jobReports = sqliteTable(
  'job_reports',
  {
    id: text('id').primaryKey(), // 'rpt_' + nanoid(12)
    // 归属：project token 鉴权得到，读写都按它隔离（一个 project token 只能上传/读取自己的）。
    projectId: text('project_id').notNull().references(() => projects.id),
    jobId: text('job_id').references(() => jobs.id), // 可空，见上
    // 展示用（同 jobs.clientEndpointId/submittedByHostname 的定位）：机器标识 + 人类可读主机名。
    clientEndpointId: text('client_endpoint_id'),
    hostname: text('hostname'),
    sizeBytes: integer('size_bytes').notNull(),
    // 相对 config.reportsDir 的路径（`YYYY-MM-DD/<id>.gz`）。存相对路径而不是绝对路径：
    // 挪盘/改挂载点时不需要改库（绝对路径落库是"数据库记着一个已经不存在的挂载点"这类
    // 运维事故的常见来源）。
    storagePath: text('storage_path').notNull(),
    // 包内 `meta.json.network_diagnosis`——客户端那台机器当时的"本机 → manager/relay
    // 连通性自诊断"结论文本（macOS 本地网络隐私策略 LNP 排查用，2026-09-14 T5）。
    //
    // 【为什么落一列而不是每次点开现解压】这份报告最有价值的场景是"构建连不上、所有表面
    // 指标都正常"，而结论就藏在包里的 meta.json 里——不落库的话，页面上只能显示 hostname
    // 和大小，想知道结论必须下载整包解压（页面上那条"下载"是给排查者的最后手段，不该是
    // 唯一手段）。
    //
    // 【可空，且 NULL 有确切含义】三态必须分得开，这是本列存在的唯一容易做错的地方：
    //   - `NULL`：**包里没有这个字段**（更早版本的 CLI 打的报告）——不是"诊断结论为空"，
    //     也不是"没问题"；
    //   - 非空文本：结论原文。⚠️ 写入侧会 `trim()`（见 `parseNetworkDiagnosis`），所以首尾空白
    //     与包内原文可能不完全一致——功能无影响（展示侧同样 trim），但别拿它跟包内字节做精确比对。
    //     文本自己会说明它是结论还是"没能跑成"（客户端侧 `render_diagnosis` 的三类文本都自带这句）。
    // 空串刻意不用：客户端侧写侧永远非空（见 crates/forge-client/src/report/bundle.rs），
    // 所以空串若出现只可能是被人手工改过——把它也当 NULL 处理（解析侧统一 normalize）。
    networkDiagnosis: text('network_diagnosis'),
    createdAt: integer('created_at').notNull(),
    // 保留期到点即清（默认 createdAt + 7 天）。存绝对时间而不是每次拿 createdAt 现算：
    // 清理逻辑只需要 `expires_at < now` 一条带索引的查询，将来若要给某份报告延期也有落点。
    expiresAt: integer('expires_at').notNull(),
  },
  (t) => [
    index('job_reports_job_idx').on(t.jobId, t.createdAt),
    index('job_reports_project_idx').on(t.projectId, t.createdAt),
    index('job_reports_expires_idx').on(t.expiresAt),
  ],
)

// ─────────────────────────────────────────────
// relays —— Relay 列表热更新（docs/manager/08 方案①a，2026-08-28）
// ─────────────────────────────────────────────
// 【先讲意图】把 relay 列表从"进程启动参数"（FORGE_IROH_RELAY_URLS，改了要重启、重启打断
// 所有进行中的 job）变成"运行时数据"：DB 为真相源，env 退化为**首次种子**（表空时写入，
// addedBy='env-seed'；表非空则以表为准——否则"热删掉的 relay 重启后复活"，又是一个错了
// 不响）。两个消费点（network.ts 的 parameters 发布、runner-network.ts 的子集校验）都是
// 请求期读取，换掉数据源即热生效，不需要通知机制。
//
// 软删（removedAt，对齐 networkEndpoints.revokedAt 惯例）而不是物理删：删错了的万能后悔药
// 是"重新 POST 同一 URL 加回"（复用原行，见 routes/api-relays.ts）。
export const relays = sqliteTable(
  'relays',
  {
    id: text('id').primaryKey(), // 'rel_' + nanoid(12)，同 id.ts 既有生成器
    // 存写入时规范化后的 URL（new URL().toString()，对齐 iroh RelayUrl Display 的尾部斜杠，
    // 与 runner 上报子集校验用同一套规范化——不规范化入库的话"删掉的 URL"和"上报的 URL"
    // 字面不等，409 占用判定会静默漏判）。
    url: text('url').notNull().unique(),
    addedAt: integer('added_at').notNull(),
    // session 名（'env-seed' 表示启动种子；kind 型会话没有名字时记 kind）。
    addedBy: text('added_by'),
    removedAt: integer('removed_at'),
    // 2026-09-04：人工可编辑的机器名（"这个 relay 跑在哪台机器上"，纯展示，不参与任何判定）。
    // nullable、无默认值——旧行没有这个事实，回填只能编造。与它同名但不落库的
    // "suggestedName"（routes/api-relays.ts 里请求期算，按 relay URL host 匹配
    // runners.httpUrl host）不是一回事：suggestedName 是自动建议、可能没有或匹配错该机器
    // （relay 跑在多网卡机器的非注册网卡上、或该机器根本没注册成 runner），这一列才是人工
    // 确认过的真值，两者在 API 响应里分开返回，前端分开标注来源，不要合并成一个字段。
    name: text('name'),
    // 2026-09-06：relay 别名分组（docs/manager/08 方案①c——双网 relay 跨网段桥实测后的定稿）。
    // 【它是什么】同 key = 同一个 relay 服务进程 / 同一份 endpoint route 表的多个可达 URL
    // （典型如同一台双网机器的有线面 + WiFi 面）。manager 响应 client 的 capability 请求时
    // （lib/relay-list.ts::expandRelayAliases）把 runner 上报的 URL 按 group_key 展开成组内
    // 全部 active URL 一并下发——这条别名展开只发生在"响应"这一刻：不改 runner 上报什么、
    // 不改这张表里任何一行的原始事实（DB 永远只存 runner 自己报的那条 home relay）。
    // 🔴 同 key 必须严格是"同一个 relay 进程/共享一份路由表"——同一台机器上跑的两个**不同**
    // relay 进程绝不能同组：展开后另一进程的 URL 对这个 runner 完全没有路由，client 拿它
    // 拨号会直接超时。这正是"runner 直接上报全部候选 relay"这条最初提议被复核否掉的同一条
    // 实测依据（候选里除当选 relay 外，其余对该 runner 都没有路由）。
    // nullable、无默认值——旧行没有这个分组事实，回填只能编造；不分组（NULL）是默认状态，
    // 且 NULL 不构成"同一个大组"（expandRelayAliases 显式跳过 groupKey=NULL 的锚点）。
    // name 字段（上面那列）不能兼职当分组 key：name 可重复、可修改、可为空，冻结语义见
    // docs/manager/08 相关小节——分组关系必须是独立字段，不能靠"展示名字撞了"这种偶然信号。
    groupKey: text('group_key'),
  },
  (t) => [
    index('relays_removed_idx').on(t.removedAt),
    // expandRelayAliases 的核心查询是"某个 group_key 下全部 active（removed_at IS NULL）
    // 的 URL"，这个复合索引避免全表扫描。多数 relay 不分组（group_key 恒 NULL）——SQLite
    // 对等值查询 `WHERE group_key = ?` 天然不会匹配 NULL 行，不需要额外的 partial 谓词。
    index('relays_group_active_idx').on(t.groupKey, t.removedAt),
  ],
)

// ─────────────────────────────────────────────
// reportCleanup* —— Reports 同步清理（docs/design/19 §五/§六，阶段 1）
// ─────────────────────────────────────────────
// 【先讲意图】"一键清空报告"从"读 DB 行 + 递归扫 root 下所有条目"改成两阶段：preview 冻结
// 一份目标快照（report_cleanup_previews + report_cleanup_targets），confirm 按快照**逐条**删、
// 把真实结果写回 report_cleanup_targets + 汇总进 report_cleanup_runs。核心不变式 C1（确认集合
// = 执行集合）：confirm 只删快照里冻结的那些，confirm 之后新上传的报告不属于本次清理。
//
// 【为什么这三张表**零外键**，跟 jobReports（活引用 FK）刻意相反】它们是快照/审计语义：
//   - targets.report_id 是快照，不是 FK——清理时 job_reports 行会被删掉，审计行必须存活；
//     若加了 FK，要么删不动（NO ACTION），要么审计行跟着消失（CASCADE），都不对。
//   - targets.preview_id / targets.run_id / runs.preview_id 同样不加 FK——过期预览可能被清理，
//     审计行不能跟着消失。快照的正确性不靠 FK，靠"写入时从权威来源复制、之后永不回读"。
export const reportCleanupPreviews = sqliteTable(
  'report_cleanup_previews',
  {
    id: text('id').primaryKey(), // 'rcp_' + nanoid
    // 服务端生成的确认短语（`DELETE ${targetCount} REPORTS`），confirm 必须回传匹配。
    confirmationPhrase: text('confirmation_phrase').notNull(),
    targetCount: integer('target_count').notNull(),
    // 冻结时的 DB 账面字节合计（sum(sizeBytes)），只用于 preview 展示；confirm 的释放字节
    // 以实际 stat/unlink 为准，不拿这个账面值冒充（C5）。
    estimatedBytes: integer('estimated_bytes').notNull(),
    createdAt: integer('created_at').notNull(),
    expiresAt: integer('expires_at').notNull(),
    // null = 未确认；非 null = 已确认。幂等闸：confirm 前先同步置位，防同一预览并发/重复确认。
    consumedAt: integer('consumed_at'),
  },
  (t) => [index('report_cleanup_previews_expires_idx').on(t.expiresAt)],
)

export const reportCleanupRuns = sqliteTable(
  'report_cleanup_runs',
  {
    id: text('id').primaryKey(), // 'rcr_' + nanoid
    previewId: text('preview_id').notNull(),
    // 操作者：page token 名；bootstrap 登录没有名字，记 'bootstrap'（§13.1）。
    requestedBy: text('requested_by').notNull(),
    confirmedAt: integer('confirmed_at').notNull(),
    result: text('result', { enum: ['succeeded', 'partial_failed'] }).notNull(),
    targetCount: integer('target_count').notNull(),
    succeededCount: integer('succeeded_count').notNull(),
    alreadyAbsentCount: integer('already_absent_count').notNull(),
    failedCount: integer('failed_count').notNull(),
    // 实际释放字节（sum(target.actual_freed_bytes)），不是 estimated_bytes（C5）。
    freedBytes: integer('freed_bytes').notNull(),
    // 失败目标错误摘要（last_error 的截断聚合），null = 没有失败。
    errorSummary: text('error_summary'),
  },
  (t) => [index('report_cleanup_runs_confirmed_idx').on(t.confirmedAt)],
)

export const reportCleanupTargets = sqliteTable(
  'report_cleanup_targets',
  {
    id: text('id').primaryKey(), // 'rct_' + nanoid
    previewId: text('preview_id').notNull(),
    // null 直到 confirm 执行到这条目标才回填。
    runId: text('run_id'),
    reportId: text('report_id').notNull(),
    // 冻结时的相对路径快照。confirm 按它删文件（经 reportAbsPath 越界校验），不回读
    // job_reports.storagePath——"执行集合 = 确认集合"落在这里。
    storagePathSnapshot: text('storage_path_snapshot').notNull(),
    expectedBytes: integer('expected_bytes').notNull(),
    // null 直到执行；succeeded=unlink 成功 / already_absent=文件本就不在 / failed=非 ENOENT 失败。
    result: text('result', { enum: ['succeeded', 'already_absent', 'failed'] }),
    actualFreedBytes: integer('actual_freed_bytes'),
    lastError: text('last_error'),
  },
  (t) => [
    index('report_cleanup_targets_preview_idx').on(t.previewId),
    index('report_cleanup_targets_run_idx').on(t.runId),
  ],
)

// ─────────────────────────────────────────────
// artifactPullSessions / artifactPullObservations —— 产物拉取观测（docs/design/20 §4.1）
// ─────────────────────────────────────────────
// 【先讲意图】job 终态之后的拉取是"可重复、可多机、可失败"的客户端诊断事件，跟 job 一次性
// 生命周期不是一回事（§2.4）。所以是两张 append-only 表而不是往 jobs 里塞数组（§4.3）：
// 每次 pull 一个 session，每个**已尝试** artifact 一个 item，未尝试的由 unattemptedCount
// 表达、不伪造 item。名字/sha/大小由 manager 从 job 的 canonical artifactsResult 派生，
// 不信客户端重复自报（§4.1/§9.1）。
//
// 【枚举列没有 CHECK 约束】drizzle 的 { enum: [...] } 只约束 TS 类型，不生成 SQLite CHECK
// （同 jobs.status 注释、schema.test.ts 那条显式测试）。运行时取值域由写入路径的 zod
// （postArtifactPullObservations）守住，跟 job 的 status/errorCode 同一套分工。
export const artifactPullSessions = sqliteTable(
  'artifact_pull_sessions',
  {
    // 'pll_' + nanoid，**在 pull 入口独立生成**，不复用 invocation_id（§4.1「为什么不复用」）。
    pullId: text('pull_id').primaryKey(),
    // invocation_id 降级为展示/关联字段：一次 CLI 进程拉多个 job 时多 session 共享同一值。
    clientInvocationId: text('client_invocation_id'),
    jobId: text('job_id').notNull().references(() => jobs.id),
    projectId: text('project_id').notNull().references(() => projects.id),
    trigger: text('trigger', { enum: ['auto', 'manual'] }).notNull(),
    status: text('status', { enum: ['succeeded', 'partial-failed', 'failed'] }).notNull(),
    expectedCount: integer('expected_count'),
    attemptedCount: integer('attempted_count').notNull(),
    succeededCount: integer('succeeded_count').notNull(),
    failedCount: integer('failed_count').notNull(),
    unattemptedCount: integer('unattempted_count').notNull(),
    durationMs: integer('duration_ms').notNull(),
    // select_transport 的单调耗时（Ok/Err 都记）；null = 旧 client 或没走到这一步（§4.1）。
    transportSetupMs: integer('transport_setup_ms'),
    // 网络路径观测（docs/design/20 §4.5）：session 级有界摘要，nullable JSON 文本。null = 旧
    // client / transport 建立前失败 / 当前 transport 无路径信息——三者在 DB 里同为 null，页面
    // 必须结合 failureStage 区分（§4.5 #4）。不回填：历史上根本没有路径事实，回填只能伪造。
    networkPath: text('network_path', { mode: 'json' }).$type<PullNetworkPathSummary>(),
    failureStage: text('failure_stage').$type<PullFailureStage | null>(),
    failureCode: text('failure_code').$type<PullFailureCode | null>(),
    // 本客户端积压未送达的观测条数（客户端级信号，不是本 job 的），manager 确认后清零。
    lostObservationCount: integer('lost_observation_count').notNull(),
    clientStartedAt: integer('client_started_at').notNull(),
    receivedAt: integer('received_at').notNull(),
    clientEndpointId: text('client_endpoint_id'),
    hostname: text('hostname'),
    clientVersion: text('client_version').notNull(),
  },
  (t) => [index('artifact_pull_sessions_job_received_idx').on(t.jobId, t.receivedAt)],
)

export const artifactPullObservations = sqliteTable(
  'artifact_pull_observations',
  {
    // 'apo_' + nanoid，由 client 生成，本地 outbox 重试保持不变（幂等主键）。
    id: text('id').primaryKey(),
    pullId: text('pull_id').notNull().references(() => artifactPullSessions.pullId),
    artifactIndex: integer('artifact_index').notNull(),
    // 下面三个由 manager 从 canonical artifactsResult 派生（见表注释），不进 POST body。
    artifactName: text('artifact_name').notNull(),
    artifactSha256: text('artifact_sha256').notNull(),
    originalBytes: integer('original_bytes').notNull(),
    ordinal: integer('ordinal').notNull(),
    mode: text('mode', { enum: ['delta', 'full', 'fallback-full'] }).notNull(),
    outcome: text('outcome', { enum: ['succeeded', 'failed'] }).notNull(),
    transferredBytes: integer('transferred_bytes').notNull(),
    durationMs: integer('duration_ms').notNull(),
    fallbackReason: text('fallback_reason').$type<PullFallbackReason | null>(),
    failureStage: text('failure_stage').$type<PullFailureStage | null>(),
    failureCode: text('failure_code').$type<PullFailureCode | null>(),
    entriesChanged: integer('entries_changed'),
    entriesTotal: integer('entries_total'),
  },
  (t) => [index('artifact_pull_observations_pull_ordinal_idx').on(t.pullId, t.ordinal)],
)

// ─────────────────────────────────────────────
// CLI 分发（docs/design/24 §5.1）——manager 自己成为 forge CLI 的权威分发源
// ─────────────────────────────────────────────
//
// 【为什么要两张表 + 一个状态机，而不是一张表】这套东西要保证的核心事实是
// **"`REQUIRED_CLIENT_RELEASE_PLATFORMS` 那几个平台一起就绪才算一个可用版本"**。单表只能
// 表达"某个平台的某个包在不在"，
// "齐了没有"得靠每次去数行数——而"数出来齐了"和"确实齐了"之间没有约束。拆成
// parent（release，承载状态）+ child（asset，承载字节指针）之后，"齐了才允许
// uploading→staged"这条转换有了明确的判定对象（finalize 检查两个子行），状态机
// 也只作用在 parent 一行上。
//
// 🔴 **"齐不齐"看 `REQUIRED`、"认不认识"看 `KNOWN`**（两份集合都在 lib/client-release-store.ts。
// 本文件**故意不 import 它们**：`lib/*` 依赖 `db/schema.ts`，反向引用会把层次翻过来）。
// 加 `linux-aarch64` 时"只进 KNOWN 不进 REQUIRED"这个决定，正是在这里落地的：
// 历史版本（v0.14.x 及以前）只有两个平台，它们的行必须继续合法。
//
// 🔴 **`version` 存规范化后的 X.Y.Z（不带前导 v）**，见 24 §6.2：client 侧
// `FORGE_VERSION` 实测有三种形态（`v0.9.3` / `v0.9.3-2-g<sha>` / `0.1.0-unknown`），
// 谁存谁负责规范化，库里不留带 v 的值——否则"语义最大的 published"这个比较会在
// 两种写法之间静默排错序（`v` 的 ASCII 比数字小，带 v 的永远排到后面）。
//
// ⚠️ 本仓库的既有事实（迁移 0017 文件头也点破过）：drizzle 的 `{enum: [...]}` **只约束
// TS 类型，不生成 CHECK 约束**。这三张表的取值域靠服务端代码 + 迁移 SQL 里的裸 DDL，
// 不靠数据库。写在这里是为了让下一个人不会以为"枚举是数据库保证的"。

/** forge CLI 的一个版本（必需平台的包合起来算一个版本）。 */
export const clientReleases = sqliteTable('client_releases', {
  // 规范化后的 X.Y.Z，不带前导 v（见上方表注释与 24 §6.2）。主键即天然去重，
  // "同一个 tag 重跑"就是同主键重插，不需要额外的唯一索引。
  version: text('version').primaryKey(),
  // uploading=有平台还没传齐（半成品，任何下载端点都拒绝）；staged=齐了但未发布
  // （只有精确版本端点可见，latest 不可见）；published=latest 候选；
  // yanked=被人工下线（latest 与别名端点不可见，精确下载仍可，用于取证/手动装回）。
  state: text('state', { enum: ['uploading', 'staged', 'published', 'yanked'] }).notNull(),
  // 🔴 **不接受调用方自报**：这个字段回答的是"这条 release 是怎么进库的"，只有服务端
  // 知道答案——外部 PUT 路径恒为 'ci'，§5.3 的启动期种子导入路径恒为 'embedded-seed'，
  // 两段完全独立的代码，不存在"从请求里读 origin"这一步。让调用方填它，就等于让
  // CI 可以把自己伪装成内置种子（或反之），而这个字段唯一的用途正是区分这两者。
  origin: text('origin', { enum: ['embedded-seed', 'ci'] }).notNull(),
  commitSha: text('commit_sha'),
  pipelineId: text('pipeline_id'),
  createdAt: integer('created_at').notNull(),
  publishedAt: integer('published_at'),
  // actor：'embedded-seed'（启动期自举）/ 'release-key'（默认自动的 CI activate job，或运维终端）/
  // 管理页登录用户。自动 CI 与运维终端共用 release key，所以值仍是 'release-key'；它区分凭据入口，
  // 不区分“哪次 pipeline”或“哪个人”（24 §6.4）。
  activatedBy: text('activated_by'),
})

/** 一个版本在某个平台上的那一份 .gz。 */
export const clientReleaseAssets = sqliteTable(
  'client_release_assets',
  {
    version: text('version')
      .notNull()
      // FK 生效的前提是 `PRAGMA foreign_keys=ON`（db/client.ts 已设）。它同时决定了
      // §5.2 那条写入顺序约束：**parent 行必须在第一次 PUT 时创建**，否则子行插不进去。
      .references(() => clientReleases.version),
    // ⚠️ 值域是 KNOWN（认不认识），不是 REQUIRED（齐不齐）。这里写字面量而不 import 那个常量，
    // 理由见本节表注释（层次方向）。加平台时**两处都要改**；漏改这处会在
    // `tx.insert(clientReleaseAssets).values({platform})` 上直接编译报错，是响的。
    // 2026-09-14 加 `windows-x86_64`、2026-12-01 加 `macos-x86_64`：同样**只进 KNOWN 不进 REQUIRED**
    // （历史 release 没有它们的 asset 是合法的历史状态），完整理由见 lib/client-release-store.ts 里 KNOWN 那段注释。
    platform: text('platform', {
      enum: ['macos-arm64', 'linux-x86_64', 'linux-aarch64', 'windows-x86_64', 'macos-x86_64'],
    }).notNull(),
    // manager 自己流式算的，**不信任上传方自报**（24 §5.2 第 3 步）。
    sha256: text('sha256').notNull(),
    sizeBytes: integer('size_bytes').notNull(),
    // 作用域限定在 (version, platform) 内部的内容寻址路径：objects/<version>/<platform>/<sha256>.gz
    // 而不是全局 objects/<sha256>.gz。理由是 §5.2 那节并发论证的核心：作用域收窄之后，
    // 冲突输家那份文件的**路径必然没有别的 release 引用**，才能直接删，不需要引用计数式 GC。
    storagePath: text('storage_path').notNull(),
  },
  (t) => [primaryKey({ columns: [t.version, t.platform] })],
)

/**
 * 单例标记（id 恒为 1）：**只**记录"这个 release store 有没有做过启动期种子导入"。
 *
 * 🔴 它存在的唯一理由是 24 §三 记的那次推翻：早期设计用"`client_releases` 里
 * state='published' 的行数为 0"当种子导入判据，而那个判据在两种情况下会**说谎**——
 * ① 唯一版本被 yank 之后 published 计数同样为 0，重启会把刚撤下的版本自动复活；
 * ② CI 已 stage、但尚未进入 published 时同理被绕过。改成"一次性写入、永不回退"的标记之后，
 * "撤下最后一个版本"这个动作不可能再被误判成"这个库是空的"。
 *
 * 因此 §10 专门有一条"全部版本被 yank 之后重启不能触发种子导入"——那是在测这个标记
 * 真的比 published 计数更对，不是测空表。
 */
export const clientReleaseStoreMeta = sqliteTable('client_release_store_meta', {
  id: integer('id').primaryKey(),
  initializedAt: integer('initialized_at').notNull(),
  // 启动期种子导入那一次写进去的版本号，仅此一次。⚠️ 它**不能**用来判断"当前 latest
  // 是不是种子"——种子导入之后完全可能又正常 activate 过好几个版本（24 §5.3 末）。
  seedVersion: text('seed_version'),
  // 恒为 'embedded-seed'（当前只有这一种来源会写这张表）。留着是为了将来若出现
  // 第二种自举来源时，"这个库当初是被什么喂饱的"这个问题仍然有答案。
  seedSource: text('seed_source').notNull(),
})

// ─────────────────────────────────────────────
// settings —— manager 运行时设置（T9）
// ─────────────────────────────────────────────
// DB 是持久化真相源，进程内持有者是请求/调度读取的热投影。value 保持 TEXT，
// 由具体设置自己解析，避免把所有未来设置硬塞进同一个 SQLite 类型和值域。
export const settings = sqliteTable('settings', {
  key: text('key').primaryKey(),
  value: text('value').notNull(),
  updatedAt: integer('updated_at').notNull(),
})

// ─────────────────────────────────────────────
// debug_sessions —— 远程求助会话（docs/design/36 §7.6）
// ─────────────────────────────────────────────
// 【只存元数据】§7.6 明写"不入库：verifier 及其哈希、joinerToken、任何帧内容"。manager
// 端到端看不到内容（§5.2），这张表是**事后可查的记录**，不是会话的真相源——真相源在
// `lib/debug-session-registry.ts` 的内存里（见该文件头"为什么内存是真相源"）。
export const debugSessions = sqliteTable(
  'debug_sessions',
  {
    // sid：6 位 Crockford Base32（字母表不含 I L O U），manager 生成、活跃会话内唯一（§5.1）。
    // 它不是秘密（只用来定位会话），所以可以当主键、可以进日志。
    id: text('id').primaryKey(),
    projectId: text('project_id')
      .notNull()
      .references(() => projects.id),
    // 创建它的 project token。**求助方的 host 连接必须用同一个 token**（§7.1）——
    // 所以这一列是鉴权路径上要读的，不只是审计信息。
    createdByTokenId: text('created_by_token_id')
      .notNull()
      .references(() => tokens.id),
    // 求助方自报的可读标签与 CLI 版本（展示用，可信度同 jobs 的 client* 系列：可伪造）。
    hostLabel: text('host_label').notNull(),
    clientVersion: text('client_version').notNull(),
    ttlSeconds: integer('ttl_seconds').notNull(),
    createdAt: integer('created_at').notNull(),
    codeExpiresAt: integer('code_expires_at').notNull(),
    // 首次配对时刻。**会话计时从这里开始**，不是从 createdAt（§六"首次使用时开始计时"）。
    // ⚠️ 在"码发出去了但没人用"的场景下这两列最多差 10 分钟（配对码有效期），
    // 别拿 createdAt 算剩余时长——那样算出来的结束时间会比实际晚。
    boundAt: integer('bound_at'),
    endedAt: integer('ended_at'),
    // §六的七种结束原因之一。**用 text 不用 CHECK 约束**：新增一种原因时旧行不需要迁移，
    // 而 SQLite 改 CHECK 要重建表。
    endReason: text('end_reason'),
    // §7.6 列了这一列，但**当前恒为 null**：manager 不读 `X-Forwarded-For`（而仓库内那一跳
    // 反代也原样透传、不加 XFF），所以现在拿不到真实客户端 IP，IP 维度的限流暂时只按会话。
    // ⚠️ 措辞按 2026-09-16 reviewer 复核收窄过：链路更上游（Caddy，配置不在仓库里）是否加
    // XFF **未核实** ⇒ 这是"当前没接"，不是"接不上"（§116）。接上时要取最后一个 XFF 条目。
    // 保留列不删，是为了将来接上真实 IP 时不用改表。
    joinerIp: text('joiner_ip'),
    // ── 以下都是**计数**：会话结束后"对面跑了多少条命令、来回多少字节"是排查
    //    "求助方说没收到结果"这类问题的第一个数字。
    //    ⚠️ 字节数是**长度**，从来不是密文或明文本身——那正是这个功能不允许 manager 知道的东西。
    execCount: integer('exec_count').notNull().default(0),
    bytesHostToJoiner: integer('bytes_host_to_joiner').notNull().default(0),
    bytesJoinerToHost: integer('bytes_joiner_to_host').notNull().default(0),
    failedVerifierAttempts: integer('failed_verifier_attempts').notNull().default(0),
    foreignJoinAttempts: integer('foreign_join_attempts').notNull().default(0),
  },
  (t) => [
    index('debug_sessions_project_idx').on(t.projectId, t.createdAt),
    // manager 启动时要把"还没结束的行"补记成 manager_restart（见 registry 的
    // `markOrphanedSessions`），那条 UPDATE 的 WHERE 正是 `ended_at IS NULL`。
    index('debug_sessions_ended_idx').on(t.endedAt),
  ],
)

// ─────────────────────────────────────────────
// webhook_targets —— Runner 告警 Webhook 通知目标（docs/design/46）
// ─────────────────────────────────────────────
export const webhookTargets = sqliteTable('webhook_targets', {
  id: text('id').primaryKey(), // 'whk_' + nanoid(12)
  name: text('name').notNull(),
  format: text('format', { enum: ['generic', 'popo', 'popo_app', 'feishu', 'dingtalk', 'slack'] }).notNull(),
  url: text('url').notNull(),
  appKey: text('app_key'),
  receiver: text('receiver'),
  cardTemplateId: text('card_template_id'),
  secret: text('secret'),
  enabled: integer('enabled', { mode: 'boolean' }).notNull().default(true),
  events: text('events', { mode: 'json' }).$type<string[]>().notNull().default([]),
  runnerTagsFilter: text('runner_tags_filter', { mode: 'json' }).$type<string[]>().notNull().default([]),
  cooldownSeconds: integer('cooldown_seconds').notNull().default(300),
  createdAt: integer('created_at').notNull(),
  updatedAt: integer('updated_at').notNull(),
})

// ─────────────────────────────────────────────
// runner_alert_states —— Runner 告警状态化去重与防抖表（docs/design/46）
// ─────────────────────────────────────────────
export const runnerAlertStates = sqliteTable(
  'runner_alert_states',
  {
    runnerId: text('runner_id')
      .notNull()
      .references(() => runners.id),
    alertKey: text('alert_key').notNull(),
    status: text('status', { enum: ['ok', 'pending', 'firing'] }).notNull().default('ok'),
    pendingSince: integer('pending_since'),
    firedAt: integer('fired_at'),
    resolvedAt: integer('resolved_at'),
    cooldownUntil: integer('cooldown_until'),
    suppressedCount: integer('suppressed_count').notNull().default(0),
    fingerprint: text('fingerprint'),
    lastPayloadJson: text('last_payload_json'),
    updatedAt: integer('updated_at').notNull(),
  },
  (t) => [
    primaryKey({ columns: [t.runnerId, t.alertKey] }),
    index('runner_alert_states_status_idx').on(t.status),
  ],
)

// ─────────────────────────────────────────────
// webhook_deliveries —— Webhook 投递记录与审计快照（docs/design/46）
// ─────────────────────────────────────────────
// targetId 故意不加外键：删除目标后仍保留历史投递记录与目标快照供审计。
export const webhookDeliveries = sqliteTable(
  'webhook_deliveries',
  {
    id: text('id').primaryKey(), // 'whd_' + nanoid(12)
    targetId: text('target_id').notNull(),
    targetNameSnapshot: text('target_name_snapshot').notNull(),
    targetFormatSnapshot: text('target_format_snapshot').notNull(),
    eventType: text('event_type').notNull(),
    runnerId: text('runner_id'),
    runnerNameSnapshot: text('runner_name_snapshot'),
    status: text('status', { enum: ['pending', 'succeeded', 'failed'] }).notNull(),
    attemptCount: integer('attempt_count').notNull().default(0),
    httpStatus: integer('http_status'),
    durationMs: integer('duration_ms'),
    errorMessage: text('error_message'),
    responseSnippet: text('response_snippet'),
    payloadJson: text('payload_json').notNull(),
    createdAt: integer('created_at').notNull(),
    completedAt: integer('completed_at'),
  },
  (t) => [
    index('webhook_deliveries_created_idx').on(t.createdAt),
    index('webhook_deliveries_target_created_idx').on(t.targetId, t.createdAt),
    index('webhook_deliveries_status_idx').on(t.status, t.createdAt),
  ],
)

// ─────────────────────────────────────────────
// alert_subscriptions —— 个人告警自助订阅表（docs/design/46）
// ─────────────────────────────────────────────
// 同事无需拉群，通过邮箱验证后直接经启用中的 POPO 应用机器人接收个人单聊告警卡片。
export const alertSubscriptions = sqliteTable(
  'alert_subscriptions',
  {
    id: text('id').primaryKey(), // 'sub_' + nanoid(12)
    email: text('email').notNull(),
    enabled: integer('enabled', { mode: 'boolean' }).notNull().default(true),
    events: text('events', { mode: 'json' }).$type<string[]>().notNull().default([]),
    runnerTagsFilter: text('runner_tags_filter', { mode: 'json' }).$type<string[]>().notNull().default([]),
    cooldownSeconds: integer('cooldown_seconds').notNull().default(300),
    createdAt: integer('created_at').notNull(),
    updatedAt: integer('updated_at').notNull(),
  },
  (t) => [uniqueIndex('alert_subscriptions_email_uq').on(t.email)],
)

// ─────────────────────────────────────────────
// subscription_tokens —— 个人告警订阅验证令牌表（仅存 sha256 hash）
// ─────────────────────────────────────────────
export const subscriptionTokens = sqliteTable(
  'subscription_tokens',
  {
    tokenHash: text('token_hash').primaryKey(),
    email: text('email').notNull(),
    expiresAt: integer('expires_at').notNull(),
    createdAt: integer('created_at').notNull(),
  },
  (t) => [
    index('subscription_tokens_email_idx').on(t.email),
    index('subscription_tokens_expires_idx').on(t.expiresAt),
  ],
)

// ─────────────────────────────────────────────
// plugin_releases / plugin_release_assets —— 远端插件中心分发表（docs/design/47 §三）
// ─────────────────────────────────────────────
// 复用 client_releases / client_release_assets 的两张表状态机与不可覆盖对象存储架构：
//   - 插件短名（不含 `forge-plugin-` 前缀，如 'git'），白名单 `^[a-z0-9][a-z0-9_-]{0,31}$`；
//   - 版本号经 requireCanonicalVersion 规范化为严格 X.Y.Z（无前导 v），排序只走 compareVersions；
//   - 插件按需下载，无需镜像内置种子，故不设 store_meta 单例表，origin 服务端固定写死 'ci'。
export const pluginReleases = sqliteTable(
  'plugin_releases',
  {
    name: text('name').notNull(),
    version: text('version').notNull(),
    state: text('state', { enum: ['uploading', 'staged', 'published', 'yanked'] }).notNull(),
    origin: text('origin', { enum: ['ci'] }).notNull(),
    commitSha: text('commit_sha'),
    pipelineId: text('pipeline_id'),
    createdAt: integer('created_at').notNull(),
    publishedAt: integer('published_at'),
    activatedBy: text('activated_by'),
  },
  (t) => [
    primaryKey({ columns: [t.name, t.version] }),
    index('plugin_releases_name_state_idx').on(t.name, t.state),
  ],
)

export const pluginReleaseAssets = sqliteTable(
  'plugin_release_assets',
  {
    name: text('name').notNull(),
    version: text('version').notNull(),
    platform: text('platform', {
      enum: ['macos-arm64', 'linux-x86_64', 'linux-aarch64', 'windows-x86_64', 'macos-x86_64'],
    }).notNull(),
    sha256: text('sha256').notNull(),
    sizeBytes: integer('size_bytes').notNull(),
    storagePath: text('storage_path').notNull(),
  },
  (t) => [
    primaryKey({ columns: [t.name, t.version, t.platform] }),
    foreignKey({
      columns: [t.name, t.version],
      foreignColumns: [pluginReleases.name, pluginReleases.version],
    }),
  ],
)
