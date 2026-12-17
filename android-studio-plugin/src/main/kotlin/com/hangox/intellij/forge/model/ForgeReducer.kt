package com.hangox.intellij.forge.model

/**
 * T8 纯 reducer：`reduce(snapshot, event) -> ReducerStep`。
 *
 * 不依赖 IntelliJ 运行时、不读时钟、不产生随机数——只做「给定当前快照 + 一个事件，算出下一个
 * 快照 + 是否产生新的终态通知」。与 forge 主仓 Rust 侧 reducer 的哲学一致（模型测试的组件级
 * 落地）：时间戳来自事件自身字段，事件之外没有隐式状态。
 *
 * 两个关键不变量（有测试钉住）：
 * 1. 四层事实互不覆盖，[summarize] 只生成摘要——`ARTIFACT_FAILED` 不把远程层改成失败，
 *    `PARTIAL_FAILURE` 不改写远程 succeeded。
 * 2. 终态去重：同一终态重复到达不重复触发通知（[ReducerStep.terminalNotified] 只在首次到达为 true）。
 */

/** Dashboard 摘要事件的上限：日志行不进快照，只保留有界摘要（03.md §3.4）。 */
const val RECENT_EVENTS_LIMIT = 200

/** 空快照（无活动会话）。 */
val EMPTY_SNAPSHOT = ForgeSnapshot()

/**
 * 总体摘要推导（ADR-03 §3.3 表）。纯函数，可直接单测。远端成功后用户主动中止本地部署时，
 * [LocalTerminalOutcome] 映射为 [OverallResult.LOCAL_DEPLOYMENT_ABORTED]，不伪装成成功或远端取消。
 *
 * ⚠️ `ARTIFACT_FAILED` 判据唯一：远程 [TerminalJobStatus.SUCCEEDED] 且 `plan.pullRequired`
 * 且产物层 `failed`。产物层 `failed` 只由「succeeded + exitCode!=0」这一条事实置位（见
 * [reduce] 里对 `completed` 的处理），与 SUCCEEDED（pull 完成 / 不要求 pull）互斥，与
 * BUILD_FAILED（failed/expired）互斥——三个条件两两不相交。
 */
fun summarize(session: SessionState): OverallResult {
    val terminal = session.remote.terminal

    // ① 远端已确认取消——最强的终态事实，优先于「本地取消失败」的待确认态。
    if (terminal == TerminalJobStatus.CANCELED) return OverallResult.CANCELED

    // ② 本地要求取消但远端无法确认——CANCEL_UNCONFIRMED（保留 jobId 与再次检查入口）。
    // ⚠️ 顺序是有意的：本分支排在 terminal==SUCCEEDED 之前——「本地取消未确认 + 远端实际
    // succeeded」会被判为 CANCEL_UNCONFIRMED 而非 SUCCEEDED。意图是优先保留用户「我想取消」
    // 这一未决事实，宁可保守也不让一个后到的成功把取消意图静默吞掉。该语义待 T12（取消
    // 闭环）复核，复核结论出来前不改变此顺序。
    if (session.remoteCancelUnconfirmed) return OverallResult.CANCEL_UNCONFIRMED

    // CLI 可能在提交前或收到 jobId 后异常退出。没有远端 completed 不能据此改写远端状态。
    if (terminal == null) {
        return if (session.localFailure == null) OverallResult.IN_PROGRESS else OverallResult.LOCAL_EXECUTION_FAILED
    }

    return when (terminal) {
        TerminalJobStatus.FAILED,
        TerminalJobStatus.EXPIRED,
        -> OverallResult.BUILD_FAILED

        TerminalJobStatus.SUCCEEDED -> {
            // ① 用户明确停止本地阶段 / 取消 APK 选择：远程成功事实不变，但绝不能把本次用户中止写成成功。
            if (session.localTerminalOutcome != null) {
                return OverallResult.LOCAL_DEPLOYMENT_ABORTED
            }
            // ② 要求的 pull 失败 → ARTIFACT_FAILED（远程维度保持 succeeded，见 remote 层不被改写）。
            if (session.plan.pullRequired && session.artifacts.failed) {
                return OverallResult.ARTIFACT_FAILED
            }
            if (session.localFailure != null) return OverallResult.LOCAL_EXECUTION_FAILED
            // ② 不要求部署、不要求 Debug：Gradle 源配置默认路径，pull 完成后即成功。
            if (!session.plan.deployRequired && !session.plan.debugRequired) {
                return if (session.plan.pullRequired && !session.artifacts.completed) {
                    OverallResult.IN_PROGRESS // 要求 pull 但 pull 事件还没到齐
                } else {
                    OverallResult.SUCCEEDED
                }
            }
            // ③ 要求部署或 Debug：按要求的设备/Debug 结果判断。
            val requiredSerials = session.plan.deployTargets
            val deviceFailed = requiredSerials.any { serial ->
                session.devices.devices[serial]?.anyFailed() == true
            }
            val debugFailed = session.plan.debugRequired && session.debug.status == StepStatus.FAILED
            if (deviceFailed || debugFailed) return OverallResult.PARTIAL_FAILURE

            val devicesDone = requiredSerials.all { serial ->
                session.devices.devices[serial]?.allSucceeded() == true
            }
            val debugDone = !session.plan.debugRequired || session.debug.status == StepStatus.SUCCEEDED

            if (devicesDone && debugDone) OverallResult.SUCCEEDED else OverallResult.IN_PROGRESS
        }

        TerminalJobStatus.CANCELED -> OverallResult.CANCELED // 已在顶部处理，编译器穷举兜底
    }
}

/**
 * 折叠一个事件进快照。`snapshot` 为输入（不可变，不原地修改），返回新快照 + 终态通知标志。
 *
 * 没有活动会话时，纯信息事件（session_started/context/log/warning/error）**不会**凭空创建会话
 * （否则一条日志就能把 IDLE 翻成 IN_PROGRESS）；只有会话域事件（job 锚定 / 计划 / 设备 / Debug /
 * 取消）才开启会话。
 */
/**
 * 兼容旧 JVM 测试的未 scoped 入口。生产执行必须使用 [reduce] 的 [ScopedForgeEvent] 重载：0 generation
 * 没有跨执行隔离能力，只允许历史纯函数用例维持原有构造方式。
 */
fun reduce(snapshot: ForgeSnapshot, event: ForgeEvent): ReducerStep =
    reduce(snapshot, ScopedForgeEvent(LEGACY_EXECUTION_GENERATION, event))

/**
 * 折叠带 execution generation 的事件。新 generation 的 SessionPlan 立即建一份全新 pending session；
 * 其它 generation/jobId 不归属的迟到事件是严格 no-op——不得进入 recentEvents、不得增加 version、不得
 * 通知 UI/audit。
 */
fun reduce(snapshot: ForgeSnapshot, scoped: ScopedForgeEvent): ReducerStep {
    val event = scoped.event
    val existing = snapshot.session
    // generation 必须单调递增：旧 controller 迟到的 SessionPlan 不能把当前会话反向重开。
    val isNewGenerationPlan = event is SessionPlanEvent &&
        event.executionGeneration == scoped.executionGeneration &&
        (existing == null || scoped.executionGeneration > existing.plan.executionGeneration)

    // 已建立会话的同 generation 二次 plan 也必须拒绝：plan 是 beginExecution 的一次性能力，不能在远程
    // 已成功、设备仍未部署时被后到 plan 改写为「无需部署」并伪造 SUCCEEDED。
    if (event is SessionPlanEvent && (
            event.executionGeneration != scoped.executionGeneration ||
                existing?.plan?.executionGeneration == scoped.executionGeneration
            )
    ) {
        return ReducerStep(snapshot, terminalNotified = false)
    }
    if (!isNewGenerationPlan && !belongsToActiveExecution(existing, scoped)) {
        return ReducerStep(snapshot, terminalNotified = false)
    }

    val updated: SessionState? = when {
        isNewGenerationPlan -> SessionState(
            plan = SessionPlan(
                pullRequired = event.pullRequired,
                deployTargets = event.deployTargets,
                debugRequired = event.debugRequired,
                executionGeneration = scoped.executionGeneration,
            ),
        )
        existing != null -> applyEvent(existing, event)
        isSessionScoped(event) -> applyEvent(SessionState(), event)
        else -> null
    }
    val overall = updated?.let(::summarize) ?: OverallResult.IDLE
    val reachedTerminal = overall != OverallResult.IN_PROGRESS && overall != OverallResult.IDLE
    val previousTerminal = if (isNewGenerationPlan) null else snapshot.lastTerminalResult

    // 终态去重：只有首次到达某个终态（或 lastTerminalResult 为空）才通知；同一终态重复事件不再通知。
    val terminalNotified = reachedTerminal && previousTerminal != overall
    val changed = updated != existing
    val newSnapshot = ForgeSnapshot(
        version = if (changed) snapshot.version + 1 else snapshot.version,
        session = updated,
        recentEvents = if (isNewGenerationPlan) listOf(event) else (snapshot.recentEvents + event).takeLast(RECENT_EVENTS_LIMIT),
        lastTerminalResult = if (terminalNotified) overall else previousTerminal,
    )
    return ReducerStep(newSnapshot, terminalNotified)
}

/** 当前 generation 与已锚定 jobId 的归属校验。 */
private fun belongsToActiveExecution(session: SessionState?, scoped: ScopedForgeEvent): Boolean {
    if (session == null) return isSessionScoped(scoped.event) && scoped.executionGeneration == LEGACY_EXECUTION_GENERATION
    if (session.plan.executionGeneration != scoped.executionGeneration) return false
    if (scoped.executionGeneration == LEGACY_EXECUTION_GENERATION) return true

    return when (val event = scoped.event) {
        is JobSubmittedEvent -> session.jobId == null || session.jobId == event.jobId
        is ForgeCliEvent -> event.jobId == null || (session.jobId != null && session.jobId == event.jobId)
        is LocalCancelRequestedEvent -> session.jobId != null && session.jobId == event.jobId
        is RemoteCancelUnconfirmedEvent -> session.jobId != null && session.jobId == event.jobId
        else -> true
    }
}

/** 会开启/修改会话的事件（job 锚定、计划、设备、Debug、取消）；纯信息事件不在此列。 */
private fun isSessionScoped(event: ForgeEvent): Boolean = when (event) {
    is SessionStartedEvent, is ContextEvent, is LogEvent, is WarningEvent, is ErrorEvent,
    is HookStepStartedEvent, is HookStepFinishedEvent -> false
    else -> true
}

/** 把事件的事实写进对应层（不改写其它层）。 */
private fun applyEvent(session: SessionState, event: ForgeEvent): SessionState = when (event) {
    is SessionPlanEvent -> session.copy(
        plan = SessionPlan(
            pullRequired = event.pullRequired,
            deployTargets = event.deployTargets,
            debugRequired = event.debugRequired,
            executionGeneration = event.executionGeneration,
        ),
    )

    is JobSubmittedEvent -> {
        // 新 job（event.jobId 与当前会话不同，含首个 job 时 session.jobId==null）：整个会话重建、
        // 只保留 plan（plan 由先到的 SessionPlanEvent 设置，必须先于 CLI 事件，不能清）。
        // 否则连续两次 Run 时，上一个 job 的 remote/产物/设备/Debug/取消标志会跨会话残留——
        // 最危险的是 remoteCancelUnconfirmed：run 1 以 CANCEL_UNCONFIRMED 结束后，run 2 一提交
        // 会被 summarize 立即误判成 CANCEL_UNCONFIRMED（直接判错结果，非展示层错误）；同族还有
        // localCancelRequested/cancelSource 误判取消来源、artifacts.verified 只增不清、devices 的
        // 「幽灵设备」、debug.status 残留（QA + reviewer 实锤的整类泄漏）。
        if (session.jobId != event.jobId) {
            session.copy(
                jobId = event.jobId,
                remote = RemoteBuildLayer(status = event.status),
                artifacts = ArtifactLayer(),
                devices = DeviceDeploymentLayer(),
                debug = DebugLayer(),
                localTerminalOutcome = null,
                localFailure = null,
                localCancelRequested = false,
                remoteCancelUnconfirmed = false,
                cancelSource = null,
            )
        } else {
            session.copy(jobId = event.jobId, remote = session.remote.copy(status = event.status))
        }
    }

    is RunnerAllocatedEvent -> session.copy(
        remote = session.remote.copy(runnerId = event.runnerId, runnerName = event.runnerName),
    )

    is StatusEvent -> session.copy(
        remote = session.remote.copy(
            status = event.jobStatus,
            runnerPhase = event.runnerPhase ?: session.remote.runnerPhase,
        ),
    )

    is QueueEvent -> session.copy(
        remote = session.remote.copy(status = JobStatus.QUEUED),
    )

    is UncertainEvent -> session.copy(
        remote = session.remote.copy(uncertainSince = event.uncertainSince, status = JobStatus.UNCERTAIN),
    )

    is SyncCompletedEvent -> session.copy(
        remote = session.remote.copy(status = JobStatus.QUEUED),
    )

    is ExecutionStatsEvent -> session.copy(
        remote = session.remote.copy(status = session.remote.status ?: JobStatus.RUNNING),
    )

    is ArtifactStartedEvent -> session

    is ArtifactCompletedEvent -> session.copy(
        artifacts = session.artifacts.copy(
            verified = session.artifacts.verified + ArtifactRef(
                index = event.index,
                name = event.name,
                relativePath = event.relativePath,
                localPath = event.localPath,
                sha256 = event.sha256,
            ),
        ),
    )

    is CompletedEvent -> {
        // ARTIFACT_FAILED 的唯一事实来源：远程 succeeded 且 exitCode!=0（CLI 把 pull 退出码塞进
        // completed.exitCode，见 ForgeEvent.kt 里 CompletedEvent 的注释）。远程 failed/expired/canceled
        // 不触碰产物层——它们是 BUILD_FAILED/CANCELED 的事实，与产物无关。
        val pullOutcome = event.jobStatus == TerminalJobStatus.SUCCEEDED
        val confirmedCancel = event.jobStatus == TerminalJobStatus.CANCELED
        session.copy(
            remote = session.remote.copy(
                status = terminalToStatus(event.jobStatus),
                terminal = event.jobStatus,
                terminalExitCode = event.exitCode,
                durationMs = event.durationMs,
            ),
            artifacts = if (pullOutcome) {
                session.artifacts.copy(
                    failed = event.exitCode != 0L,
                    completed = event.exitCode == 0L,
                )
            } else {
                session.artifacts
            },
            cancelSource = if (confirmedCancel) {
                if (session.localCancelRequested) CancelSource.LOCAL else CancelSource.REMOTE
            } else {
                session.cancelSource
            },
        )
    }

    is DeviceStepResultEvent -> {
        val prev = session.devices.devices[event.serial] ?: DeviceDeployment(serial = event.serial)
        val device = when (event.step) {
            DeviceStep.BOOT -> prev.copy(boot = event.status)
            DeviceStep.INSTALL -> prev.copy(install = event.status)
            DeviceStep.LAUNCH -> prev.copy(launch = event.status)
        }
        session.copy(devices = session.devices.copy(devices = session.devices.devices + (event.serial to device)))
    }

    is DebugResultEvent -> session.copy(debug = DebugLayer(status = event.status, code = event.code))

    // 断点命中 enrich：只更新 DebugLayer.suspendTopFrame，不改 status——attach 完成即 SUCCEEDED，
    // 断点命中是展示信息不是终态（T14 裁决 + T17 ⑪）。
    is DebugSuspendEnrichEvent -> session.copy(debug = session.debug.copy(suspendTopFrame = event.topFrame))

    is RecoveryJobAnchoredEvent -> session.copy(jobId = event.jobId)

    is LocalExecutionCanceledEvent -> session.copy(localTerminalOutcome = LocalTerminalOutcome.CANCELED)

    is LocalExecutionFailedEvent -> session.copy(localFailure = event.reason)

    is DeploymentSkippedByUserEvent -> session.copy(localTerminalOutcome = LocalTerminalOutcome.SKIPPED_BY_USER)

    is LocalCancelRequestedEvent -> session.copy(jobId = event.jobId, localCancelRequested = true)

    is RemoteCancelUnconfirmedEvent -> session.copy(jobId = event.jobId, remoteCancelUnconfirmed = true)

    // 钩子退出码只反映对应步骤的结果，远程构建终态由 completed 决定。
    is SessionStartedEvent, is ContextEvent, is LogEvent, is WarningEvent, is ErrorEvent,
    is HookStepStartedEvent, is HookStepFinishedEvent -> session
}

private fun terminalToStatus(terminal: TerminalJobStatus): JobStatus = when (terminal) {
    TerminalJobStatus.SUCCEEDED -> JobStatus.SUCCEEDED
    TerminalJobStatus.FAILED -> JobStatus.FAILED
    TerminalJobStatus.EXPIRED -> JobStatus.EXPIRED
    TerminalJobStatus.CANCELED -> JobStatus.CANCELED
}
