package com.hangox.intellij.forge.model

import com.google.gson.annotations.SerializedName

/**
 * forge CLI ↔ IDE 协议的事件模型（Kotlin 侧手写，与 `ide-protocol/src/events.ts` / T5 Rust 侧
 * `crates/forge-client/src/ide/events.rs` 逐一对齐）。
 *
 * 对齐规则：数据类属性名 = JSON camelCase 字段名；枚举字面量 = zod 字面量（小写/kebab-case，
 * 用 [SerializedName] 钉住）；可空性一致。**不重新生成一套**——手写是为了把协议隔离在
 * `ide-protocol/`（ADR-05），不让 IDE 协议污染 manager↔runner 的 typify 生成链；字段一旦漂移，
 * 由 `ForgeCliEventParserTest` 用 fixture 往返比对当场抓住。
 *
 * 模型本身不依赖 IntelliJ 运行时（reducer 是纯函数）；Gson 注解只是解析器的序列化标记。
 */

// ─────────────────────────────────────────────
// 枚举（wire 字面量与 ide-protocol 一致）
// ─────────────────────────────────────────────

/** 远程 job 状态（12 值，含 `uncertain`——IDE 协议必须保留 runner 失联这一事实）。 */
enum class JobStatus {
    @SerializedName("waiting") WAITING,
    @SerializedName("leased") LEASED,
    @SerializedName("syncing") SYNCING,
    @SerializedName("ready") READY,
    @SerializedName("queued") QUEUED,
    @SerializedName("assigned") ASSIGNED,
    @SerializedName("running") RUNNING,
    @SerializedName("succeeded") SUCCEEDED,
    @SerializedName("failed") FAILED,
    @SerializedName("expired") EXPIRED,
    @SerializedName("canceled") CANCELED,
    @SerializedName("uncertain") UNCERTAIN,
}

/** 终态 job 状态（`completed` 事件的 `jobStatus` 取值域，4 值）。 */
enum class TerminalJobStatus {
    @SerializedName("succeeded") SUCCEEDED,
    @SerializedName("failed") FAILED,
    @SerializedName("expired") EXPIRED,
    @SerializedName("canceled") CANCELED,
}

/** runner 执行阶段（image-build/running/collecting，kebab-case）。 */
enum class RunnerPhase {
    @SerializedName("image-build") IMAGE_BUILD,
    @SerializedName("running") RUNNING,
    @SerializedName("collecting") COLLECTING,
}

enum class SyncMode {
    @SerializedName("incremental") INCREMENTAL,
    @SerializedName("full") FULL,
    @SerializedName("git-base") GIT_BASE,
    @SerializedName("none") NONE,
}

enum class LogSource {
    @SerializedName("client") CLIENT,
    @SerializedName("runner") RUNNER,
}

enum class LogStream {
    @SerializedName("stdout") STDOUT,
    @SerializedName("stderr") STDERR,
}

/** runner 日志的恢复路径：活跃 job 走原 job transport，历史翻查走 manager 代理。 */
enum class LogTransport {
    @SerializedName("job-transport") JOB_TRANSPORT,
    @SerializedName("manager-proxy") MANAGER_PROXY,
}

enum class ArtifactMode {
    @SerializedName("delta") DELTA,
    @SerializedName("full") FULL,
}

enum class HookOn {
    @SerializedName("client") CLIENT,
    @SerializedName("runner") RUNNER,
}

enum class HookPhase {
    @SerializedName("before") BEFORE,
    @SerializedName("after") AFTER,
}

// ─────────────────────────────────────────────
// 事件联合
// ─────────────────────────────────────────────

/** 事件总联合：CLI NDJSON 事件（[ForgeCliEvent]）+ 插件本地事实（[ForgeLocalEvent]）。 */
sealed interface ForgeEvent

/** CLI NDJSON 事件，与 ide-protocol 逐一对齐。 */
sealed interface ForgeCliEvent : ForgeEvent {
    /** 大多数事件带 jobId；session_started/context 等提交前事件不带。 */
    val jobId: String?
}

/** 插件本地事实（设备部署 / Debug / 取消意图）——不在 CLI NDJSON 里，由 T12/T13/T14 产出。 */
sealed interface ForgeLocalEvent : ForgeEvent

data class SessionStartedEvent(
    val protocolVersion: Long,
    val clientVersion: String,
    val cwd: String,
    val command: List<String>,
) : ForgeCliEvent {
    override val jobId: String? = null
}

data class ContextEvent(
    val project: String,
    val workspaceTag: String?,
    val gitHead: String?,
    val dirty: Boolean,
) : ForgeCliEvent {
    override val jobId: String? = null
}

data class JobSubmittedEvent(
    override val jobId: String,
    val status: JobStatus,
    val workspaceQueuePosition: Long?,
    val runnerQueuePosition: Long?,
    val etaSeconds: Long?,
) : ForgeCliEvent

data class RunnerAllocatedEvent(
    override val jobId: String,
    val runnerId: String,
    val runnerName: String,
) : ForgeCliEvent

data class StatusEvent(
    override val jobId: String,
    val jobStatus: JobStatus,
    val runnerPhase: RunnerPhase?,
    val timestamp: Long,
    val errorCode: String?,
) : ForgeCliEvent

/** 两个排队位次恰好一个非空（manager 事件协议的同一不变量）。 */
data class QueueEvent(
    override val jobId: String,
    val workspaceQueuePosition: Long?,
    val runnerQueuePosition: Long?,
    val etaSeconds: Long?,
) : ForgeCliEvent

data class UncertainEvent(
    override val jobId: String,
    val uncertainSince: Long,
    val lastKnownStatus: JobStatus,
    val runnerId: String?,
) : ForgeCliEvent

data class SyncCompletedEvent(
    override val jobId: String,
    val mode: SyncMode,
    val files: Long,
    val bytes: Long,
    val durationMs: Long,
    val throughputBytesPerSecond: Double,
) : ForgeCliEvent

data class ExecutionStatsEvent(
    override val jobId: String,
    val imageBuilt: Boolean,
    val durationMs: Long,
    val logTruncated: Boolean,
) : ForgeCliEvent

/** runner 日志，`source=client|runner` 区分本地与远端；seq 在同一 source+job 内严格递增。 */
data class LogEvent(
    override val jobId: String?,
    val source: LogSource,
    val transport: LogTransport?,
    val stream: LogStream,
    val seq: Long,
    val line: String,
) : ForgeCliEvent

/** 客户端的前置钩子在提交前就能执行，jobId 此时为空。 */
data class HookStepStartedEvent(
    override val jobId: String?,
    val on: HookOn,
    val phase: HookPhase,
    val stepIndex: Long,
    val attemptId: String,
) : ForgeCliEvent

data class HookStepFinishedEvent(
    override val jobId: String?,
    val on: HookOn,
    val phase: HookPhase,
    val stepIndex: Long,
    val attemptId: String,
    val exitCode: Long?,
    val signal: Long?,
    val durationMs: Long,
    val resultDir: String?,
) : ForgeCliEvent

data class ArtifactStartedEvent(
    override val jobId: String,
    val index: Long,
    val name: String,
    val size: Long,
) : ForgeCliEvent

data class ArtifactCompletedEvent(
    override val jobId: String,
    val index: Long,
    val name: String,
    val relativePath: String,
    val localPath: String,
    val sha256: String,
    val mode: ArtifactMode,
    val bytesTransferred: Long,
    val savedBytes: Long,
) : ForgeCliEvent

data class WarningEvent(
    override val jobId: String?,
    val code: String,
    val message: String,
    val retryable: Boolean,
    val actionHint: String?,
) : ForgeCliEvent

data class ErrorEvent(
    override val jobId: String?,
    val stage: String,
    val code: String,
    val message: String,
    val retryable: Boolean,
    val exitCode: Long,
) : ForgeCliEvent

/**
 * `completed` 是远程事实的终态信号：`jobStatus + exitCode + durationMs`。
 *
 * ⚠️ ARTIFACT_FAILED 的唯一判据就藏在这里（T8 关键不变量）：CLI 在远程 succeeded 后若要求
 * pull，会把 pull 的退出码塞进 `exitCode`（`jobStatus=succeeded` 且 `exitCode != 0` ⟺ pull
 * 失败）；`--no-pull` 或 pull 成功时 `exitCode == 0`。所以「远程 succeeded + exitCode!=0」
 * 只能解释成产物下载/校验失败，不能解释成远程失败（远程失败走 jobStatus=failed/expired）。
 */
data class CompletedEvent(
    override val jobId: String?,
    val jobStatus: TerminalJobStatus,
    val exitCode: Long,
    val durationMs: Long,
) : ForgeCliEvent

// ─────────────────────────────────────────────
// 插件本地事件（设备部署 / Debug / 取消，T12/T13/T14 产出）
// ─────────────────────────────────────────────

/** 设备部署某一步的结果。step 与 03.md §3.2 的 boot/install/launch 对齐。 */
data class DeviceStepResultEvent(
    val serial: String,
    val step: DeviceStep,
    val status: StepStatus,
    val code: String? = null,
    /** 具体失败文本（如 am 的 `Error: Activity class ... does not exist` 行），供 UI 展示；成功时 null。 */
    val detail: String? = null,
) : ForgeLocalEvent

enum class DeviceStep {
    @SerializedName("boot") BOOT,
    @SerializedName("install") INSTALL,
    @SerializedName("launch") LAUNCH,
}

enum class StepStatus {
    @SerializedName("pending") PENDING,
    @SerializedName("running") RUNNING,
    @SerializedName("succeeded") SUCCEEDED,
    @SerializedName("failed") FAILED,
    @SerializedName("skipped") SKIPPED,
}

/** Debug 附加结果（主调试设备）。 */
data class DebugResultEvent(
    val status: StepStatus,
    val code: String? = null,
) : ForgeLocalEvent

/**
 * 真实断点命中的可观测 enrich（T14 裁决后新增，T17 ⑪）：attach 完成即 SUCCEEDED，
 * 断点命中只作展示信息，**不改变 Debug 终态**。topFrame 形如 "MainActivity.kt:18"；null 表示
 * 读取时尚未命中（调用方自行决定何时再读，不阻塞）。
 */
data class DebugSuspendEnrichEvent(
    val topFrame: String?,
) : ForgeLocalEvent

/**
 * 带 execution generation 的 reducer 输入。
 *
 * generation 由每次 Forge 执行在启动 CLI 前分配，所有 CLI / 设备 / Debug 异步回调都必须经这个
 * 包装进入 reducer。它防的是 Run #1 已在飞的回调在 Run #2 建立新会话后写入新快照；jobId 只能在
 * job 已提交后识别归属，无法覆盖「新 plan 已开始、jobId 尚未产生」的窗口。
 */
data class ScopedForgeEvent(
    val executionGeneration: Long,
    val event: ForgeEvent,
)

/** 本次执行的需求计划（Run 配置解析结果，T10 在启动 CLI 前产出）。 */
data class SessionPlanEvent(
    val pullRequired: Boolean,
    val deployTargets: List<String> = emptyList(),
    val debugRequired: Boolean,
    /** 与 [ScopedForgeEvent.executionGeneration] 必须一致；0 仅兼容既有纯 reducer 测试。 */
    val executionGeneration: Long = LEGACY_EXECUTION_GENERATION,
) : ForgeLocalEvent

/** 旧的未 scoped 纯 reducer 调用的兼容 generation；生产执行不得使用。 */
const val LEGACY_EXECUTION_GENERATION = 0L

/**
 * 恢复 attach 在不重发 JobSubmittedEvent 的情况下预先锚定持久化 jobId。
 *
 * 这使同 generation 的 attach status/completed 事件可被 reducer 接受，同时仍拒绝其它 job 的迟到事件。
 */
data class RecoveryJobAnchoredEvent(val jobId: String) : ForgeLocalEvent

/**
 * 远程 job 已成功后，用户停止本地 Boot/Install/Launch/Debug 阶段。
 *
 * 不能只把各步骤标成 SKIPPED：SKIPPED 在「该步骤不需要执行」时是成功语义，若复用它会把用户明确
 * Stop 错报成 SUCCEEDED。
 */
data object LocalExecutionCanceledEvent : ForgeLocalEvent

/** 本地进程启动、协议或执行失败。CLI 可能尚未拿到 jobId，不能由此推断远端 job 的结果。 */
data class LocalExecutionFailedEvent(val reason: String) : ForgeLocalEvent

/** 用户在多个 APK 候选选择器中取消；远程构建和下载保持成功，但本次部署被用户跳过。 */
data object DeploymentSkippedByUserEvent : ForgeLocalEvent

/** 本地用户请求取消（Stop）。是否真正取消成功由后续 inspect 确认，见 [RemoteCancelUnconfirmedEvent]。 */
data class LocalCancelRequestedEvent(val jobId: String) : ForgeLocalEvent

/** 本地取消但远端取消失败/无法确认——进入 CANCEL_UNCONFIRMED，保留 jobId 与再次检查入口。 */
data class RemoteCancelUnconfirmedEvent(val jobId: String) : ForgeLocalEvent
