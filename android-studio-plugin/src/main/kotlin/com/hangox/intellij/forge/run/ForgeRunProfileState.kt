package com.hangox.intellij.forge.run

import com.hangox.intellij.forge.ForgeCliEventParser
import com.hangox.intellij.forge.ForgeProjectService
import com.hangox.intellij.forge.context.AndroidStudio261Adapter
import com.hangox.intellij.forge.context.BeforeRunResolution
import com.hangox.intellij.forge.context.BeforeRunTaskResolver
import com.hangox.intellij.forge.context.ForgeCommandPlanner
import com.hangox.intellij.forge.debug.ForgeDebugSessionManager
import com.hangox.intellij.forge.deploy.ForgeAppLauncher
import com.hangox.intellij.forge.deploy.LocalDebugApk
import com.hangox.intellij.forge.deploy.OnlineDebugTarget
import com.hangox.intellij.forge.deploy.OnlineOperationOutcome
import com.hangox.intellij.forge.model.DebugSuspendEnrichEvent
import com.hangox.intellij.forge.model.SessionPlanEvent
import com.intellij.execution.DefaultExecutionResult
import com.intellij.execution.ExecutionException
import com.intellij.execution.ExecutionResult
import com.intellij.execution.Executor
import com.intellij.execution.configurations.RunProfileState
import com.intellij.execution.filters.TextConsoleBuilderFactory
import com.intellij.execution.runners.ProgramRunner
import com.intellij.execution.ui.ConsoleView
import com.intellij.execution.ui.ConsoleViewContentType
import com.intellij.openapi.ui.Messages
import com.intellij.openapi.util.Computable
import com.intellij.util.ui.UIUtil

/**
 * Run 执行状态（11-实施任务清单 §1.2）。
 *
 * execute 流程：提交前校验（Debug 加 Java 限制）→ 源配置事实归约 → Before-Run 解析（循环/
 * 未知类型阻断）→ 命令规划 → 喂 SessionPlanEvent → 启动 forge CLI 子进程（[ForgeProcessHandler]）
 * → console 展示日志流。Stop/Rerun 语义由 ForgeProcessHandler + ForgeStopDecider 承担。
 */
class ForgeRunProfileState(
    private val configuration: ForgeRunConfiguration,
    private val executor: Executor,
    private val environment: com.intellij.execution.runners.ExecutionEnvironment,
) : RunProfileState {

    private val isDebug: Boolean
        get() = executor.id == com.intellij.execution.executors.DefaultDebugExecutor.EXECUTOR_ID

    override fun execute(executor: Executor, runner: ProgramRunner<*>): ExecutionResult {
        val configState = configuration.state
        val options = configState.options
        val source = configuration.sourceRef()
        val resolvedKind = configuration.resolveSourceKindFor(source)
        val errors = validateForgeRun(
            source = source,
            resolvedSourceKind = resolvedKind,
            isDebug = isDebug,
            options = options,
            invalid = configState.invalid,
            invalidReason = configState.invalidReason,
        )
        if (errors.isNotEmpty()) {
            throw ExecutionException("Forge 校验失败：" + errors.joinToString("；"))
        }

        // 上下文解析：源配置事实 → Before-Run 递归展开 → 有序远程任务。
        val projectRootPath = configuration.project.basePath?.let { java.nio.file.Path.of(it) }
            ?: throw ExecutionException("无法确定工程根目录")
        val adapter = AndroidStudio261Adapter(configuration.project)
        val resolvedSource = source?.let { adapter.lookupSource(it, options, projectRootPath) }
            ?: throw ExecutionException("源配置不存在：${source?.name}")
        val facts = resolvedSource.facts
        if (resolvedKind == com.hangox.intellij.forge.context.SourceConfigKind.ANDROID_APP && facts.gradleTasks.isEmpty()) {
            throw ExecutionException("无法确定应用模块的 Gradle 任务，请完成 Gradle Sync 后重试")
        }
        val resolution = BeforeRunTaskResolver(adapter::lookupConfig).resolve(facts)
        val orderedTasks = when (resolution) {
            is BeforeRunResolution.Tasks -> resolution.orderedTasks
            is BeforeRunResolution.Blocked -> throw ExecutionException(
                "Before-Run 无法迁移：" + describeBlock(resolution.reason),
            )
        }
        forgeMissingGradleTasksReason(orderedTasks)?.let { reason ->
            throw ExecutionException(reason)
        }

        val cli = when (
            val resolution = configuration.project
                .getService(com.hangox.intellij.forge.cli.ForgeCliSettingsService::class.java)
                .resolve(projectRootPath)
        ) {
            is com.hangox.intellij.forge.cli.ForgeCliRuntimeResolution.Ready -> resolution
            is com.hangox.intellij.forge.cli.ForgeCliRuntimeResolution.Blocked ->
                throw ExecutionException(resolution.reason)
        }

        // 设备和主调试目标只在提交前读取一次。任何校验失败或取消选择都不会提交远程任务。
        val onlineDeployment = activateOnlineDeployment(
            resolveOnlineDeployment(adapter, source, resolvedKind, options),
        )
        val manager = if (isDebug) ForgeDebugSessionManager(configuration.project) else null
        val debugger = manager?.prepare(source)
        val primarySerial = if (isDebug) {
            val serials = checkNotNull(onlineDeployment).serials
            selectPrimaryDebugDevice(serials) {
                val labels = onlineDeployment.devices.map { "${it.name}  (${it.serialNumber})" }.toTypedArray()
                UIUtil.invokeAndWaitIfNeeded(Computable {
                    Messages.showChooseDialog(
                        configuration.project, "其它选中设备将正常安装和启动", "选择主调试设备",
                        Messages.getQuestionIcon(), labels, labels.first(),
                    )
                })
            } ?: throw ExecutionException("已取消 Debug，未选择主调试设备，未提交构建")
        } else null

        val plan = ForgeCommandPlanner(cli.executable).plan(
            projectRoot = projectRootPath,
            options = resolvedSource.apkSelector?.let { options.copy(artifactSelector = it) } ?: options,
            orderedTasks = orderedTasks,
        )

        val projectService = configuration.project.getService(ForgeProjectService::class.java)
        val localCancellation = com.hangox.intellij.forge.deploy.LocalStageCancellation()

        // 需求计划先于 CLI 事件进 reducer（reducer 靠它决定总体结果走哪条分支）。每次 Run 拿到独立
        // generation-bound sink；旧 CLI / 设备 / Debug 回调只能写回自己的 generation，不能污染新 Run。
        val eventSink = try {
            projectService.beginExecution(
                plan = SessionPlanEvent(
                    pullRequired = options.pullArtifacts,
                    deployTargets = onlineDeployment?.serials.orEmpty(),
                    debugRequired = isDebug,
                ),
                localExecutionController = com.hangox.intellij.forge.ForgeLocalExecutionController {
                    manager?.stopSession()
                    localCancellation.cancelAndPreventRegistration()
                },
            )
        } catch (error: com.hangox.intellij.forge.ForgePreviousLocalExecutionActiveException) {
            throw ExecutionException(error.message ?: "上一轮 Forge 本地部署尚未结束")
        }

        // Run console + ProcessHandler：stdout NDJSON → reducer + 日志行；Stop 走 Stop 决策。
        val console: ConsoleView = TextConsoleBuilderFactory.getInstance()
            .createBuilder(configuration.project)
            .console
        fun diagnostic(message: String) {
            console.print("[Forge] $message\n", ConsoleViewContentType.SYSTEM_OUTPUT)
        }
        resolvedSource.apkSelector?.let { diagnostic("已按当前变体自动匹配 APK 路径：$it") }

        val debugTarget = if (manager != null && debugger != null && primarySerial != null) {
            diagnostic("主调试设备：$primarySerial，${debugger.debugger.displayName} → Java")
            OnlineDebugTarget(
                serial = primarySerial,
                launch = { device, component ->
                    val result = ForgeAppLauncher().launch(device, component, waitForDebugger = true)
                    OnlineOperationOutcome(result.success, result.errorText)
                },
                attach = { device, packageName ->
                    manager.attachAndAwaitAttached(
                        device, packageName, debugger,
                        isCancelled = localCancellation::isCancellationRequested,
                        onPause = {
                            manager.readSuspendTopFrame()?.let { frame ->
                                eventSink.ingest(DebugSuspendEnrichEvent(frame))
                            }
                        },
                        onDiagnostic = ::diagnostic,
                    )
                },
            )
        } else null

        val orchestrator = onlineDeployment?.let {
            com.hangox.intellij.forge.deploy.ForgeOnlineDeploymentOrchestrator(
                com.hangox.intellij.forge.deploy.DdmlibOnlineDeviceRunner(),
            )
        }
        val processHandler = ForgeProcessHandler.start(
            forgeExecutable = cli.executable,
            command = plan.argv,
            cwd = plan.cwd,
            parser = ForgeCliEventParser.default,
            onEvent = eventSink::ingest,
            sessionProvider = eventSink::currentSession,
            cancelLocalStage = {
                localCancellation.cancel()
                manager?.stopSession()
            },
            onCliTerminated = { termination ->
                val session = eventSink.currentSession()
                if (session?.remote?.terminal != com.hangox.intellij.forge.model.TerminalJobStatus.SUCCEEDED) {
                    diagnostic("当前执行已失效或远程结果不匹配，已跳过本地部署")
                    java.util.concurrent.CompletableFuture.completedFuture(1)
                } else if (onlineDeployment == null) {
                    java.util.concurrent.CompletableFuture.completedFuture(
                        finalizeNotRequestedExecution(termination.exitCode, ::clearRecoveryState),
                    )
                } else {
                    val apk = LocalDebugApk(
                        resolvedSource.expectedApp,
                        resolvedSource.useLocalDebugIdentity,
                        com.intellij.openapi.application.PathManager.getConfigDir()
                            .resolve("forge-debug").resolve(configuration.project.locationHash),
                        ::diagnostic,
                    )
                    orchestrator!!.start(
                        request = com.hangox.intellij.forge.deploy.OnlineDeploymentRequest(
                            targets = onlineDeployment.devices,
                            planDeployTargets = session.plan.deployTargets,
                            artifacts = session.artifacts.verified,
                            installApk = options.installApk,
                            installParallelism = options.installParallelism,
                            launch = onlineDeployment.launch,
                            debug = debugTarget,
                            prepareApk = apk::prepare,
                        ),
                        sink = eventSink,
                        cancellation = localCancellation,
                        onDiagnostic = ::diagnostic,
                    ).whenComplete { _, _ -> apk.close() }.thenApply { outcome ->
                        finalizeOnlineDeployment(outcome, ::clearRecoveryState)
                    }
                }
            },
        )
        console.attachToProcess(processHandler)

        return DefaultExecutionResult(console, processHandler)
    }

    private fun clearRecoveryState() {
        val recovery = com.hangox.intellij.forge.recovery.ForgeSessionRecoveryService
            .getInstance(configuration.project)
        recovery.clear()
        recovery.setDecision(com.hangox.intellij.forge.recovery.RecoveryDecision.None)
    }

    private fun resolveOnlineDeployment(
        adapter: AndroidStudio261Adapter,
        source: SourceConfigRef?,
        sourceKind: com.hangox.intellij.forge.context.SourceConfigKind?,
        options: com.hangox.intellij.forge.context.ForgeRunOptions,
    ): OnlineDeploymentEligibility {
        if (!options.installApk) return OnlineDeploymentEligibility.NotRequested
        requestedDeploymentSourceUnsupportedReason(source, sourceKind)?.let { reason ->
            return OnlineDeploymentEligibility.Unsupported(reason)
        }
        checkNotNull(source)
        // resolveOnlineLaunch() 内部直接静态引用 ActivityLaunchOptionState/AndroidRunConfiguration
        // 等 AS 平台类型（不是反射）；跨版本时目标类/方法缺失会在这次调用里同步抛 LinkageError 族，
        // 不能让它逃出 execute() 变成一条没有诊断信息的裸崩溃。与下面设备选择器的收口共用同一套机制，
        // 但诊断文案分开——这条是「启动状态解析」不兼容，不是「设备选择器」不兼容，指向不同的排查方向。
        val onlineLaunchResolution = try {
            com.hangox.intellij.forge.deploy.withAndroidStudioApiFailureHandling(
                diagnosticMessage = "当前 Android Studio 的 Run Configuration 启动状态解析 API 与本插件不兼容",
            ) { adapter.resolveOnlineLaunch(source, options.launchApp) }
        } catch (error: Exception) {
            throw ExecutionException(
                "当前 Android Studio 的 Activity 启动 API 与本插件不兼容，未提交 Forge 构建：${error.message}。" +
                    "使用 Run 并关闭「安装到设备」后可只做远程构建。",
            )
        }
        val launch = when (onlineLaunchResolution) {
            is com.hangox.intellij.forge.deploy.OnlineLaunchResolution.Ready -> onlineLaunchResolution.launch
            is com.hangox.intellij.forge.deploy.OnlineLaunchResolution.Unsupported ->
                return OnlineDeploymentEligibility.Unsupported(onlineLaunchResolution.reason)
        }
        val selected = try {
            com.hangox.intellij.forge.deploy.ForgeDeviceTargetResolver(configuration.project).resolveSelectedTargets()
        } catch (error: Exception) {
            throw ExecutionException(
                "当前 Android Studio 的设备选择器 API 与本插件不兼容，未提交 Forge 构建：${error.message}。" +
                    "使用 Run 并关闭「安装到设备」后可只做远程构建。",
            )
        }
        val unavailable = selected.filter { target ->
            target.target.kind != com.hangox.intellij.forge.deploy.DeviceTargetKind.ONLINE ||
                target.ddmlibDevice?.isOnline != true
        }
        selectedTargetsUnsupportedReason(selected.size, unavailable.size)?.let { reason ->
            return OnlineDeploymentEligibility.Unsupported(reason)
        }
        val devices = selected.map { target ->
            target.ddmlibDevice ?: error("ONLINE target 缺少 ddmlib IDevice")
        }.distinctBy { device -> device.serialNumber }
        if (devices.isEmpty() || devices.any { device -> device.serialNumber.isBlank() }) {
            throw ExecutionException("在线设备缺少有效序列号，未提交 Forge 构建")
        }
        return OnlineDeploymentEligibility.Ready(OnlineDeploymentPreparation(devices, launch))
    }

    private fun describeBlock(reason: com.hangox.intellij.forge.context.BlockReason): String = when (reason) {
        is com.hangox.intellij.forge.context.BlockReason.Cycle ->
            "Before-Run 配置存在循环：${reason.path.joinToString(" → ")}"
        is com.hangox.intellij.forge.context.BlockReason.UnsupportedStep ->
            "无法迁移 Before-Run 步骤：${reason.description}"
        is com.hangox.intellij.forge.context.BlockReason.NonGradleReference ->
            "引用非 Gradle 配置：${reason.configName}（${reason.configTypeId}）"
        is com.hangox.intellij.forge.context.BlockReason.UnknownConfig ->
            "引用的配置不存在：${reason.configName}"
    }
}

internal fun requestedDeploymentSourceUnsupportedReason(
    source: SourceConfigRef?,
    sourceKind: com.hangox.intellij.forge.context.SourceConfigKind?,
): String? = when {
    source == null -> "未绑定可用于设备安装的 Android App 源配置"
    sourceKind != com.hangox.intellij.forge.context.SourceConfigKind.ANDROID_APP ->
        "源配置类型 ${source.typeId} 不支持 APK 设备安装；请选择 Android App 配置"
    else -> null
}

internal fun selectedTargetsUnsupportedReason(selectedCount: Int, unavailableCount: Int): String? = when {
    selectedCount == 0 -> "未选择目标设备；请选择至少一台已在线设备"
    unavailableCount > 0 -> "所选设备中有 $unavailableCount 台当前不在线，请连接手机或启动模拟器后重试"
    else -> null
}

internal fun selectPrimaryDebugDevice(serials: List<String>, choose: () -> Int): String? = when (serials.size) {
    0 -> null
    1 -> serials.single()
    else -> serials.getOrNull(choose())
}

internal sealed interface OnlineDeploymentEligibility {
    data object NotRequested : OnlineDeploymentEligibility
    data class Ready(val plan: OnlineDeploymentPreparation) : OnlineDeploymentEligibility
    data class Unsupported(val reason: String) : OnlineDeploymentEligibility
}

internal fun activateOnlineDeployment(
    eligibility: OnlineDeploymentEligibility,
): OnlineDeploymentPreparation? = when (eligibility) {
    OnlineDeploymentEligibility.NotRequested -> null
    is OnlineDeploymentEligibility.Ready -> eligibility.plan
    is OnlineDeploymentEligibility.Unsupported -> throw ExecutionException(
        "Forge 设备部署未执行：${eligibility.reason}",
    )
}

internal data class OnlineDeploymentPreparation(
    val devices: List<com.android.ddmlib.IDevice>,
    val launch: com.hangox.intellij.forge.deploy.OnlineLaunch,
) {
    /** 同一份 serial 列表同时写 SessionPlan 并由 terminal continuation 复核，避免两处独立派生漂移。 */
    val serials: List<String> = devices.map { device -> device.serialNumber }
}

internal fun finalizeOnlineDeployment(
    outcome: com.hangox.intellij.forge.deploy.OnlineDeploymentOutcome,
    clearRecovery: () -> Unit,
): Int {
    if (outcome is com.hangox.intellij.forge.deploy.OnlineDeploymentOutcome.Installed && outcome.fullySucceeded) {
        clearRecovery()
    }
    return outcome.exitCode
}

internal fun finalizeNotRequestedExecution(
    exitCode: Int,
    clearRecovery: () -> Unit,
): Int {
    if (exitCode == 0) clearRecovery()
    return exitCode
}
