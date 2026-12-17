package com.hangox.intellij.forge.model

/**
 * T8 快照与四层结果模型（ADR-03）。
 *
 * 一次 Forge 执行永久保存四层互不覆盖的事实：远程构建、本地产物、设备部署、Debug。
 * reducer 只生成总体摘要，不改写底层事实——`ARTIFACT_FAILED` 是终态摘要，不是远程 job 状态。
 */

/**
 * 总体结果（ADR-03 §3.3 / 12-实现ADR.md §3.3 的分层摘要）。
 *
 * - [BUILD_FAILED]：远程 failed/expired，不显示虚构的设备步骤。
 * - [LOCAL_EXECUTION_FAILED]：本次客户端执行异常结束，保留远程最后已知的状态。
 * - [CANCELED]：远端 canceled（注明来源）。
 * - [LOCAL_DEPLOYMENT_ABORTED]：远端和产物成功，但用户主动中止本地部署或 APK 选择；保留远端成功事实。
 * - [ARTIFACT_FAILED]：远程 succeeded，但要求 pull 的产物下载/sha256 校验失败——远程维度保持
 *   SUCCEEDED，不进入设备安装。判据唯一：远程 succeeded 且 `completed.exitCode != 0`。
 * - [SUCCEEDED]：远程 succeeded，不要求部署且要求的 pull 已完成；或要求的设备全部成功。
 * - [PARTIAL_FAILURE]：远程 succeeded，任一设备或 Debug 失败。
 * - [CANCEL_UNCONFIRMED]：本地取消但远端取消失败，保留 jobId 与再次检查入口。
 * - [IN_PROGRESS]：尚未到终态（等待分配/构建/设备结果/取消确认）。
 * - [IDLE]：尚无活动会话。
 */
enum class OverallResult {
    IDLE,
    IN_PROGRESS,
    BUILD_FAILED,
    LOCAL_EXECUTION_FAILED,
    CANCELED,
    /** 远端构建和产物均成功，但用户中止本地部署或 APK 选择；保留远端成功事实。 */
    LOCAL_DEPLOYMENT_ABORTED,
    ARTIFACT_FAILED,
    SUCCEEDED,
    PARTIAL_FAILURE,
    CANCEL_UNCONFIRMED,
}

/** 远端 job 未取消时的本地终态事实。 */
enum class LocalTerminalOutcome { CANCELED, SKIPPED_BY_USER }

/** 取消来源（ADR-03 要求 CANCELED 注明来源）。 */
enum class CancelSource { LOCAL, REMOTE }

/** 远程构建层：从 CLI `status`/`queue`/`uncertain`/`completed` 事件归纳。 */
data class RemoteBuildLayer(
    /** 最后已知的远程 job 状态（含中间态）。 */
    val status: JobStatus? = null,
    /** runner 执行阶段（image-build/running/collecting），展示用。 */
    val runnerPhase: RunnerPhase? = null,
    /** runner 失联覆盖态的时间戳；非空时不自动判失败或重派。 */
    val uncertainSince: Long? = null,
    val runnerId: String? = null,
    val runnerName: String? = null,
    /** 终态信号（`completed`）；非空即远程已尘埃落定。 */
    val terminal: TerminalJobStatus? = null,
    /** `completed.exitCode`——远程 succeeded 时的 pull 结果（0=pull 成功/无需 pull，非 0=pull 失败）。 */
    val terminalExitCode: Long? = null,
    val durationMs: Long? = null,
)

/** 本地产物层：从 `artifact_started`/`artifact_completed` 与 `completed.exitCode` 归纳。 */
data class ArtifactLayer(
    /** 是否要求 pull（来自 SessionPlan）。 */
    val pullRequired: Boolean = false,
    /** 已下载并 sha256 校验通过的产物。 */
    val verified: List<ArtifactRef> = emptyList(),
    /** pull 失败（下载或 sha256 校验）——仅当远程 succeeded 且 exitCode!=0 时为 true。 */
    val failed: Boolean = false,
    /** pull 是否已经完成（exitCode==0 且要求的产物已校验）。 */
    val completed: Boolean = false,
)

/** 已校验产物的最小事实（安装阶段 T13 会读取）。 */
data class ArtifactRef(
    val index: Long,
    val name: String,
    val relativePath: String,
    val localPath: String,
    val sha256: String,
)

/** 设备部署层：每台设备 boot/install/launch 独立保存（03.md §3.2）。 */
data class DeviceDeploymentLayer(
    val devices: Map<String, DeviceDeployment> = emptyMap(),
) {
    /** 任一设备任一已要求步骤失败。 */
    fun anyFailed(): Boolean = devices.values.any { it.anyFailed() }

    /** 所有设备的已要求步骤是否都已终态（succeeded/skipped/failed 都算终态，不再 pending/running）。 */
    fun allSettled(): Boolean = devices.values.all { it.allSettled() }

    fun allSucceeded(): Boolean = devices.values.all { it.allSucceeded() }
}

data class DeviceDeployment(
    val serial: String,
    val boot: StepStatus = StepStatus.PENDING,
    val install: StepStatus = StepStatus.PENDING,
    val launch: StepStatus = StepStatus.PENDING,
) {
    fun anyFailed(): Boolean =
        listOf(boot, install, launch).any { it == StepStatus.FAILED }

    fun allSettled(): Boolean =
        listOf(boot, install, launch).none { it == StepStatus.PENDING || it == StepStatus.RUNNING }

    fun allSucceeded(): Boolean =
        listOf(boot, install, launch).all { it == StepStatus.SUCCEEDED || it == StepStatus.SKIPPED }
}

/** Debug 层：主调试设备的 wait/client/XDebug（ADR-03）。 */
data class DebugLayer(
    val status: StepStatus = StepStatus.PENDING,
    val code: String? = null,
    /** 真实断点命中的可观测 enrich（"已命中 MainActivity.kt:18"）；不改变 [status]、不影响终态（T14 裁决）。 */
    val suspendTopFrame: String? = null,
)

/** 当前会话的四层事实 + 需求计划。 */
data class SessionState(
    val jobId: String? = null,
    val plan: SessionPlan = SessionPlan(),
    val remote: RemoteBuildLayer = RemoteBuildLayer(),
    val artifacts: ArtifactLayer = ArtifactLayer(),
    val devices: DeviceDeploymentLayer = DeviceDeploymentLayer(),
    val debug: DebugLayer = DebugLayer(),
    /** 远端已成功后本地阶段的明确终态；与步骤 SKIPPED 的「无需执行」语义区分。 */
    val localTerminalOutcome: LocalTerminalOutcome? = null,
    /** 本地失败详情只在本次会话展示，不写入远端记录。 */
    val localFailure: String? = null,
    /** 本地取消意图（Stop）。 */
    val localCancelRequested: Boolean = false,
    /** 本地取消但远端取消失败/无法确认。 */
    val remoteCancelUnconfirmed: Boolean = false,
    /** 远端确认取消时的来源（仅 terminal==canceled 时有意义）。 */
    val cancelSource: CancelSource? = null,
)

/** 需求计划：Run/Debug 配置解析的产物，决定总体摘要走哪条分支。 */
data class SessionPlan(
    val pullRequired: Boolean = true,
    /** 要求部署的目标设备 serial 列表；空 = 不要求部署（Gradle 源配置默认路径）。 */
    val deployTargets: List<String> = emptyList(),
    val debugRequired: Boolean = false,
    /** 此 plan 所属执行 generation；生产异步事件必须与它相同。 */
    val executionGeneration: Long = LEGACY_EXECUTION_GENERATION,
) {
    val deployRequired: Boolean get() = deployTargets.isNotEmpty()
}

/**
 * 不可变快照：reducer 的输出，T10/T11 的 UI 消费它。
 *
 * [version] 单调递增，UI 据此判断是否有新内容；[session] 为 null 表示空闲。
 * [recentEvents] 是**有界**摘要（Dashboard 不保存全量日志，见 03.md §3.4）。
 */
data class ForgeSnapshot(
    val version: Long = 0,
    val session: SessionState? = null,
    val recentEvents: List<ForgeEvent> = emptyList(),
    /** 最近一次到达的终态摘要（终态去重用：同一终态重复事件不再产生新通知）。 */
    val lastTerminalResult: OverallResult? = null,
) {
    val overall: OverallResult
        get() = session?.let(::summarize) ?: OverallResult.IDLE
}

/** reducer 单步结果：新快照 + 本次应触发的 UI 通知（终态去重后可能为空）。 */
data class ReducerStep(
    val snapshot: ForgeSnapshot,
    /** 本次事件是否产生了新的终态通知（重复终态事件时为 false）。 */
    val terminalNotified: Boolean,
)
