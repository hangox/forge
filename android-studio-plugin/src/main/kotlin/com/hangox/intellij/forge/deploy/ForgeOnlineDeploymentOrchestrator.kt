package com.hangox.intellij.forge.deploy

import com.android.ddmlib.IDevice
import com.hangox.intellij.forge.ForgeProjectService
import com.hangox.intellij.forge.debug.DEBUG_ATTACH_FAILED
import com.hangox.intellij.forge.debug.DEBUG_ATTACH_TIMEOUT
import com.hangox.intellij.forge.debug.DEBUG_CLIENT_TIMEOUT
import com.hangox.intellij.forge.debug.DebugState
import com.hangox.intellij.forge.debug.debugTerminalResult
import com.hangox.intellij.forge.model.ArtifactRef
import com.hangox.intellij.forge.model.DebugResultEvent
import com.hangox.intellij.forge.model.DeviceStep
import com.hangox.intellij.forge.model.DeviceStepResultEvent
import com.hangox.intellij.forge.model.LocalExecutionCanceledEvent
import com.hangox.intellij.forge.model.StepStatus
import java.nio.file.Files
import java.nio.file.InvalidPathException
import java.nio.file.Path
import java.util.concurrent.CompletableFuture
import java.util.concurrent.CompletionStage
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.ExecutorService
import java.util.concurrent.Executors
import java.util.concurrent.Future
import java.util.concurrent.FutureTask
import java.util.concurrent.atomic.AtomicBoolean

/**
 * 已在线设备的安装、启动、主设备调试编排。
 *
 * 设计意图是把「每个计划设备最终都有完整步骤事实」和「handler 一定能拿到完成句柄」做成结构保证：
 * 调用方只得到 [CompletionStage]，最终 ProcessHandler 终态由 handler 统一收束；本类无 complete callback。
 */
class ForgeOnlineDeploymentOrchestrator(
    private val runner: OnlineDeviceRunner,
    private val executorFactory: (Int) -> ExecutorService = { parallelism ->
        Executors.newFixedThreadPool(parallelism)
    },
) {

    fun start(
        request: OnlineDeploymentRequest,
        sink: ForgeProjectService.ExecutionEventSink,
        cancellation: LocalStageCancellation,
        onDiagnostic: (String) -> Unit = {},
    ): CompletionStage<OnlineDeploymentOutcome> {
        val targetSerials = request.targets.map(IDevice::getSerialNumber)
        // 严格使用提交前选中的设备序列号，不按设备列表顺序猜测。
        check(targetSerials == request.planDeployTargets) {
            "plan.deployTargets 与运行时 IDevice.serialNumber 不一致：plan=${request.planDeployTargets} runtime=$targetSerials"
        }

        validateRequest(request)?.let { reason ->
            onDiagnostic("无法部署：$reason")
            return CompletableFuture.completedFuture(OnlineDeploymentOutcome.Blocked(reason))
        }

        val planKeys = request.planDeployTargets.toSet()
        val stepResults = ConcurrentHashMap<String, ConcurrentHashMap<DeviceStep, DeviceStepResultEvent>>()
        val emit: (String, DeviceStepResultEvent) -> Unit = { ownerSerial, event ->
            check(event.serial == ownerSerial) {
                "设备任务 $ownerSerial 试图写入其它 key：${event.serial}"
            }
            check(event.serial in planKeys) {
                "DeviceStep key 不在 plan.deployTargets：${event.serial}"
            }
            val steps = stepResults.computeIfAbsent(event.serial) { ConcurrentHashMap() }
            val previous = steps.putIfAbsent(event.step, event)
            if (previous == null) {
                sink.ingest(event)
                if (event.status == StepStatus.FAILED) {
                    val operation = when (event.step) {
                        DeviceStep.BOOT -> "开机"
                        DeviceStep.INSTALL -> "安装"
                        DeviceStep.LAUNCH -> "启动"
                    }
                    onDiagnostic("${event.serial} $operation 失败：${event.code} ${event.detail.orEmpty()}")
                }
                if (event.serial == request.debug?.serial && event.step == DeviceStep.LAUNCH &&
                    event.status != StepStatus.SUCCEEDED
                ) {
                    sink.ingest(DebugResultEvent(StepStatus.SKIPPED))
                }
            } else {
                onDiagnostic(
                    "丢弃重复设备步骤终态 serial=${event.serial} step=${event.step} " +
                        "新=${event.status} 已有=${previous.status}",
                )
            }
        }

        request.targets.forEach { device ->
            emit(
                device.serialNumber,
                DeviceStepResultEvent(device.serialNumber, DeviceStep.BOOT, StepStatus.SKIPPED),
            )
        }

        val artifact = selectSingleApk(request.artifacts)
        if (artifact is ApkSelection.Failed) {
            request.targets.forEach { device ->
                emit(
                    device.serialNumber,
                    DeviceStepResultEvent(
                        serial = device.serialNumber,
                        step = DeviceStep.INSTALL,
                        status = StepStatus.FAILED,
                        code = artifact.code,
                        detail = artifact.reason,
                    ),
                )
                emit(
                    device.serialNumber,
                    DeviceStepResultEvent(device.serialNumber, DeviceStep.LAUNCH, StepStatus.SKIPPED),
                )
            }
            assertCompleteLedger(planKeys, stepResults)
            return CompletableFuture.completedFuture(OnlineDeploymentOutcome.Failed(artifact.reason))
        }
        artifact as ApkSelection.Ready

        val executor = runCatching { executorFactory(request.installParallelism) }.getOrElse { error ->
            cancellation.sealRegistrations()
            if (cancellation.finish()) {
                request.targets.forEach { device ->
                    settleCanceled(device.serialNumber, stepResults) { event -> emit(device.serialNumber, event) }
                }
                assertCompleteLedger(planKeys, stepResults)
                sink.ingest(LocalExecutionCanceledEvent)
                return CompletableFuture.completedFuture(OnlineDeploymentOutcome.Cancelled)
            }
            request.targets.forEach { device ->
                settleUnexpectedFailure(
                    serial = device.serialNumber,
                    detail = error.message ?: error.javaClass.simpleName,
                    launch = request.launch,
                    stepResults = stepResults,
                ) { event -> emit(device.serialNumber, event) }
            }
            assertCompleteLedger(planKeys, stepResults)
            return CompletableFuture.completedFuture(
                OnlineDeploymentOutcome.Failed(error.message ?: error.javaClass.simpleName),
            )
        }
        val tasks = request.targets.map { device ->
            val serial = device.serialNumber
            TrackedDeviceTask(
                action = {
                    deployOne(
                        device = device,
                        prepareApk = { request.prepareApk(artifact.artifact) },
                        launch = request.launch,
                        debug = request.debug?.takeIf { it.serial == serial },
                        sink = sink,
                        cancellation = cancellation,
                        emit = { event -> emit(serial, event) },
                        stepResults = stepResults,
                        onDiagnostic = onDiagnostic,
                    )
                },
                cancelledResult = {
                    settleCanceled(serial, stepResults) { event -> emit(serial, event) }
                    resultFromLedger(serial, stepResults)
                },
            ).also { task ->
                cancellation.register(task) { task.trulyTerminated }
            }
        }
        cancellation.sealRegistrations()

        tasks.forEach { task ->
            runCatching { executor.execute(task) }
                .onFailure(task::reject)
        }
        executor.shutdown()

        val result = CompletableFuture<OnlineDeploymentOutcome>()
        CompletableFuture.allOf(*tasks.map { it.completion }.toTypedArray())
            .whenComplete { _, error ->
                val outcome = runCatching {
                    if (error != null) {
                        request.targets.forEach { device ->
                            settleUnexpectedFailure(
                                serial = device.serialNumber,
                                detail = error.message ?: error.javaClass.simpleName,
                                launch = request.launch,
                                stepResults = stepResults,
                            ) { event -> emit(device.serialNumber, event) }
                        }
                    }

                    // 运行中 emit 已逐条限制在 plan 内；终态再做反向集合相等，防只部署第一台。
                    assertCompleteLedger(planKeys, stepResults)
                    val cancelled = cancellation.finish()
                    if (cancelled) {
                        sink.ingest(LocalExecutionCanceledEvent)
                        OnlineDeploymentOutcome.Cancelled
                    } else {
                        val ordered = request.targets.map { device ->
                            resultFromLedger(device.serialNumber, stepResults)
                        }
                        if (error == null) {
                            val debugStatus = request.debug?.let {
                                sink.currentSession()?.debug?.status ?: StepStatus.FAILED
                            }
                            OnlineDeploymentOutcome.Installed(ordered, debugStatus)
                        } else {
                            OnlineDeploymentOutcome.Failed(error.message ?: error.javaClass.simpleName)
                        }
                    }
                }.getOrElse { failure ->
                    onDiagnostic("本地部署结果异常：${failure.message ?: failure.javaClass.simpleName}")
                    OnlineDeploymentOutcome.Failed(failure.message ?: failure.javaClass.simpleName)
                }
                result.complete(outcome)
            }
        return result
    }

    private fun deployOne(
        device: IDevice,
        prepareApk: () -> String,
        launch: OnlineLaunch,
        debug: OnlineDebugTarget?,
        sink: ForgeProjectService.ExecutionEventSink,
        cancellation: LocalStageCancellation,
        emit: (DeviceStepResultEvent) -> Unit,
        stepResults: ConcurrentHashMap<String, ConcurrentHashMap<DeviceStep, DeviceStepResultEvent>>,
        onDiagnostic: (String) -> Unit,
    ): DeviceDeployResult {
        val serial = device.serialNumber
        try {
            if (cancellation.isCancellationRequested()) {
                settleCanceled(serial, stepResults, emit)
                return resultFromLedger(serial, stepResults)
            }

            val apkPath = prepareApk()
            if (cancellation.isCancellationRequested()) {
                settleCanceled(serial, stepResults, emit)
                return resultFromLedger(serial, stepResults)
            }
            onDiagnostic("正在安装到 $serial：$apkPath")
            val install = runner.install(device, apkPath)
            emit(
                DeviceStepResultEvent(
                    serial = serial,
                    step = DeviceStep.INSTALL,
                    status = if (install.success) StepStatus.SUCCEEDED else StepStatus.FAILED,
                    code = if (install.success) null else installErrorCode(1, install.errorText.orEmpty()),
                    detail = install.errorText,
                ),
            )

            if (!install.success || cancellation.isCancellationRequested()) {
                emit(DeviceStepResultEvent(serial, DeviceStep.LAUNCH, StepStatus.SKIPPED))
                return resultFromLedger(serial, stepResults)
            }

            when (launch) {
                OnlineLaunch.Skip -> emit(
                    DeviceStepResultEvent(serial, DeviceStep.LAUNCH, StepStatus.SKIPPED),
                )
                is OnlineLaunch.ResolveComponent -> {
                    val component = launch.resolve(device, apkPath)
                    if (cancellation.isCancellationRequested()) {
                        settleCanceled(serial, stepResults, emit)
                        return resultFromLedger(serial, stepResults)
                    }
                    onDiagnostic("$serial 已安装，正在启动 $component" + if (debug == null) "" else " 并等待调试器")
                    val launched = if (debug == null) runner.launch(device, component) else debug.launch(device, component)
                    emit(
                        DeviceStepResultEvent(
                            serial = serial,
                            step = DeviceStep.LAUNCH,
                            status = if (launched.success) StepStatus.SUCCEEDED else StepStatus.FAILED,
                            code = if (launched.success) null else LAUNCH_FAILED,
                            detail = launched.errorText,
                        ),
                    )
                    if (launched.success && debug != null) {
                        attachDebugger(debug, device, component, sink, cancellation, onDiagnostic)
                    } else if (launched.success) {
                        onDiagnostic("$serial 已启动 $component")
                    }
                }
            }
        } catch (error: Throwable) {
            // runner / component resolver 的任何异常都必须落成完整逐设备事实，不能让 results[serial]!! NPE。
            val detail = error.message ?: error.javaClass.simpleName
            onDiagnostic("设备 $serial 本地部署异常：$detail")
            if (cancellation.isCancellationRequested()) {
                settleCanceled(serial, stepResults, emit)
            } else {
                settleUnexpectedFailure(serial, detail, launch, stepResults, emit)
            }
        }
        return resultFromLedger(serial, stepResults)
    }

    /** 附加失败只改变 Debug 结果，保留已安装、已启动以及其它设备的事实。 */
    private fun attachDebugger(
        debug: OnlineDebugTarget,
        device: IDevice,
        component: String,
        sink: ForgeProjectService.ExecutionEventSink,
        cancellation: LocalStageCancellation,
        onDiagnostic: (String) -> Unit,
    ) {
        sink.ingest(DebugResultEvent(StepStatus.RUNNING))
        val result = try {
            val state = debug.attach(device, component.substringBefore('/'))
            checkNotNull(debugTerminalResult(state)) { "调试器未返回终态：${state.phase}" }
        } catch (error: Throwable) {
            if (cancellation.isCancellationRequested()) {
                DebugResultEvent(StepStatus.SKIPPED)
            } else {
                onDiagnostic("调试器异常：${error.message ?: error.javaClass.simpleName}")
                DebugResultEvent(StepStatus.FAILED, DEBUG_ATTACH_FAILED)
            }
        }
        sink.ingest(result)
        when (result.status) {
            StepStatus.SUCCEEDED -> onDiagnostic("${debug.serial} 已连接 Java 调试器")
            StepStatus.FAILED -> {
                val reason = when (result.code) {
                    DEBUG_CLIENT_TIMEOUT -> "等待应用进入调试状态超时，请确认 APK 可调试"
                    DEBUG_ATTACH_TIMEOUT -> "等待 JDWP 连接超时，请检查设备连接"
                    else -> "请检查设备连接和调试器设置"
                }
                onDiagnostic("${debug.serial} 调试器附加失败（${result.code}），$reason")
            }
            else -> onDiagnostic("${debug.serial} 已取消调试")
        }
    }

    private fun validateRequest(request: OnlineDeploymentRequest): String? = when {
        request.targets.isEmpty() -> "未选择任何已在线设备"
        !request.installApk -> "未启用 APK 安装，请检查 Forge 运行配置"
        request.installParallelism < 1 -> "安装并发数必须 ≥ 1，实际为 ${request.installParallelism}"
        request.targets.any { it.serialNumber.isBlank() } -> "在线设备缺少序列号"
        request.targets.map { it.serialNumber }.distinct().size != request.targets.size ->
            "在线设备序列号重复，请去重后再提交"
        request.debug != null && request.debug.serial !in request.planDeployTargets ->
            "主调试设备不在选中设备中"
        request.debug != null && request.launch == OnlineLaunch.Skip -> "Debug 必须启动应用"
        else -> null
    }

    private fun selectSingleApk(artifacts: List<ArtifactRef>): ApkSelection {
        val apks = artifacts.filter { artifact ->
            artifact.name.endsWith(".apk", ignoreCase = true) ||
                artifact.localPath.endsWith(".apk", ignoreCase = true)
        }
        if (apks.size != 1) {
            val code = if (apks.isEmpty()) NO_APK else MULTIPLE_APKS_NEED_CHOOSER
            val reason = if (apks.isEmpty()) "未找到可安装的 APK" else "找到了 ${apks.size} 个 APK"
            return ApkSelection.Failed(code, "$reason，请在 Forge 运行配置的「产物路径」中指定一个 APK")
        }
        val artifact = apks.single()
        val exists = try {
            Files.isRegularFile(Path.of(artifact.localPath))
        } catch (_: InvalidPathException) {
            false
        }
        return if (exists) {
            ApkSelection.Ready(artifact)
        } else {
            ApkSelection.Failed(
                ARTIFACT_LOCAL_MISSING,
                "APK 本地路径不存在：${artifact.localPath}，请重新构建并下载",
            )
        }
    }

    private fun settleCanceled(
        serial: String,
        stepResults: ConcurrentHashMap<String, ConcurrentHashMap<DeviceStep, DeviceStepResultEvent>>,
        emit: (DeviceStepResultEvent) -> Unit,
    ) {
        val steps = stepResults[serial].orEmpty()
        if (DeviceStep.INSTALL !in steps) {
            emit(DeviceStepResultEvent(serial, DeviceStep.INSTALL, StepStatus.SKIPPED))
        }
        if (DeviceStep.LAUNCH !in steps) {
            emit(DeviceStepResultEvent(serial, DeviceStep.LAUNCH, StepStatus.SKIPPED))
        }
    }

    private fun settleUnexpectedFailure(
        serial: String,
        detail: String,
        launch: OnlineLaunch,
        stepResults: ConcurrentHashMap<String, ConcurrentHashMap<DeviceStep, DeviceStepResultEvent>>,
        emit: (DeviceStepResultEvent) -> Unit,
    ) {
        val steps = stepResults[serial].orEmpty()
        if (DeviceStep.INSTALL !in steps) {
            emit(
                DeviceStepResultEvent(
                    serial = serial,
                    step = DeviceStep.INSTALL,
                    status = StepStatus.FAILED,
                    code = INSTALL_UNKNOWN,
                    detail = detail,
                ),
            )
        }
        if (DeviceStep.LAUNCH !in steps) {
            val installSucceeded = stepResults[serial]?.get(DeviceStep.INSTALL)?.status == StepStatus.SUCCEEDED
            if (installSucceeded && launch is OnlineLaunch.ResolveComponent) {
                emit(
                    DeviceStepResultEvent(
                        serial = serial,
                        step = DeviceStep.LAUNCH,
                        status = StepStatus.FAILED,
                        code = LAUNCH_FAILED,
                        detail = detail,
                    ),
                )
            } else {
                emit(DeviceStepResultEvent(serial, DeviceStep.LAUNCH, StepStatus.SKIPPED))
            }
        }
    }

    private fun assertCompleteLedger(
        planKeys: Set<String>,
        stepResults: ConcurrentHashMap<String, ConcurrentHashMap<DeviceStep, DeviceStepResultEvent>>,
    ) {
        val settledKeys = stepResults.entries
            .filter { (_, steps) ->
                DeviceStep.entries.all { step ->
                    steps[step]?.status?.let { status ->
                        status != StepStatus.PENDING && status != StepStatus.RUNNING
                    } == true
                }
            }
            .mapTo(linkedSetOf()) { (serial, _) -> serial }
        check(settledKeys == planKeys) {
            "设备部署结果不完整：planned=$planKeys settled=$settledKeys"
        }
    }

    private fun resultFromLedger(
        serial: String,
        stepResults: ConcurrentHashMap<String, ConcurrentHashMap<DeviceStep, DeviceStepResultEvent>>,
    ): DeviceDeployResult {
        val steps = stepResults[serial].orEmpty()
        val install = checkNotNull(steps[DeviceStep.INSTALL]) { "设备 $serial 缺少 INSTALL 终态" }
        val launch = checkNotNull(steps[DeviceStep.LAUNCH]) { "设备 $serial 缺少 LAUNCH 终态" }
        return DeviceDeployResult(
            serial = serial,
            install = install.status,
            installErrorCode = install.code,
            launch = launch.status,
            launchErrorCode = launch.code,
        )
    }
}

data class OnlineDeploymentRequest(
    val targets: List<IDevice>,
    val planDeployTargets: List<String>,
    val artifacts: List<ArtifactRef>,
    val installApk: Boolean,
    val installParallelism: Int,
    val launch: OnlineLaunch,
    val debug: OnlineDebugTarget? = null,
    val prepareApk: (ArtifactRef) -> String = { it.localPath },
)

/** 选择后冻结主设备，不能在下载完成后重新读取选择器。 */
data class OnlineDebugTarget(
    val serial: String,
    val launch: (IDevice, String) -> OnlineOperationOutcome,
    val attach: (IDevice, String) -> DebugState,
)

sealed interface OnlineLaunchResolution {
    data class Ready(val launch: OnlineLaunch) : OnlineLaunchResolution
    data class Unsupported(val reason: String) : OnlineLaunchResolution
}

sealed interface OnlineLaunch {
    /** 用户本来就没有要求启动；LAUNCH 必须显式写 SKIPPED，不能漏发而永久 IN_PROGRESS。 */
    data object Skip : OnlineLaunch

    /** 只支持 Default Activity 和 Specific Activity。 */
    class ResolveComponent(
        val resolve: (device: IDevice, apkPath: String) -> String,
    ) : OnlineLaunch
}

sealed interface OnlineDeploymentOutcome {
    val exitCode: Int

    data class Blocked(val reason: String) : OnlineDeploymentOutcome {
        override val exitCode: Int = 1
    }

    data class Installed(
        val devices: List<DeviceDeployResult>,
        val debugStatus: StepStatus? = null,
    ) : OnlineDeploymentOutcome {
        val fullySucceeded: Boolean = (debugStatus == null || debugStatus == StepStatus.SUCCEEDED) &&
            devices.isNotEmpty() && devices.all { device ->
            device.install == StepStatus.SUCCEEDED &&
                (device.launch == StepStatus.SUCCEEDED || device.launch == StepStatus.SKIPPED)
        }
        override val exitCode: Int = if (fullySucceeded) 0 else 1
    }

    data object Cancelled : OnlineDeploymentOutcome {
        override val exitCode: Int = 0
    }

    data class Failed(val reason: String) : OnlineDeploymentOutcome {
        override val exitCode: Int = 1
    }
}

data class OnlineOperationOutcome(
    val success: Boolean,
    val errorText: String? = null,
)

/** fake runner 可直接注入；生产 adapter 只把既有 ddmlib installer/launcher 归约成同一结果。 */
interface OnlineDeviceRunner {
    fun install(device: IDevice, apkPath: String): OnlineOperationOutcome
    fun launch(device: IDevice, component: String): OnlineOperationOutcome
}

class DdmlibOnlineDeviceRunner(
    private val installer: ForgeApkInstaller = ForgeApkInstaller(),
    private val launcher: ForgeAppLauncher = ForgeAppLauncher(),
) : OnlineDeviceRunner {
    override fun install(device: IDevice, apkPath: String): OnlineOperationOutcome =
        installer.install(device, apkPath).let { OnlineOperationOutcome(it.success, it.errorText) }

    override fun launch(device: IDevice, component: String): OnlineOperationOutcome =
        launcher.launch(device, component).let { OnlineOperationOutcome(it.success, it.errorText) }
}

/**
 * Execution-scoped 本地取消句柄。
 *
 * cancel 先在锁内写入 intent，再取消已注册的真实 Future；后注册 Future 会在 register 后立即复查 intent。
 * 注册关闭后，如果所有 worker 已真正退出，晚到 Stop 只返回 false，不把已完成成功改写成 canceled。
 */
class LocalStageCancellation {
    private val lock = Any()
    private val termination = CompletableFuture<Unit>()
    private val registrations = mutableListOf<CancellationRegistration>()
    private var cancelRequested = false
    private var registrationsSealed = false
    private var finished = false

    fun register(future: Future<*>, isTerminated: () -> Boolean) {
        val shouldCancel = synchronized(lock) {
            check(!registrationsSealed) { "本次部署已停止，不能添加新任务" }
            registrations += CancellationRegistration(
                cancel = { future.cancel(true) },
                isTerminated = isTerminated,
            )
            cancelRequested && !finished
        }
        if (shouldCancel) runCatching { future.cancel(true) }
    }

    fun sealRegistrations() {
        synchronized(lock) {
            registrationsSealed = true
            completeTerminationIfPossible()
        }
    }

    /**
     * project owner 替换 generation 时调用：原子阻止旧执行继续注册 Future，取消已注册 Future，
     * 并返回只有在 worker 真正终止后才完成的 stage。
     */
    fun cancelAndPreventRegistration(): CompletionStage<Unit> {
        val actions = synchronized(lock) {
            if (finished) return termination.apply { complete(Unit) }
            cancelRequested = true
            registrationsSealed = true
            registrations.map(CancellationRegistration::cancel)
        }
        actions.forEach { action -> runCatching(action) }
        synchronized(lock) { completeTerminationIfPossible() }
        return termination
    }

    /** 返回 true 表示本次 Stop 成功建立了取消意图；false 表示任务已全部真实结束。 */
    fun cancel(): Boolean {
        val actions = synchronized(lock) {
            if (finished) return false
            if (registrationsSealed && registrations.all { it.terminated() }) {
                finished = true
                termination.complete(Unit)
                return false
            }
            cancelRequested = true
            registrations.map(CancellationRegistration::cancel)
        }
        actions.forEach { action -> runCatching(action) }
        return true
    }

    fun isCancellationRequested(): Boolean = synchronized(lock) { cancelRequested }

    /** 只允许在所有 completion 已结束后调用；返回本次执行是否曾收到有效取消意图。 */
    fun finish(): Boolean = synchronized(lock) {
        check(registrationsSealed) { "本次部署尚未完成任务注册" }
        check(registrations.all { it.terminated() }) { "仍有设备部署任务在执行" }
        finished = true
        termination.complete(Unit)
        cancelRequested
    }

    private fun completeTerminationIfPossible() {
        if (registrationsSealed && registrations.all { it.terminated() }) {
            finished = true
            termination.complete(Unit)
        }
    }

    private data class CancellationRegistration(
        val cancel: () -> Unit,
        val isTerminated: () -> Boolean,
    ) {
        fun terminated(): Boolean = runCatching(isTerminated).getOrDefault(false)
    }
}

/** Future.cancel(true) 会先把 Future 标成 done；completion 只在 run() 真正返回后完成，避免假取消。 */
private class TrackedDeviceTask(
    private val action: () -> DeviceDeployResult,
    private val cancelledResult: () -> DeviceDeployResult,
) : FutureTask<DeviceDeployResult>(action) {
    val completion = CompletableFuture<DeviceDeployResult>()
    private val workerFinished = AtomicBoolean(false)

    val trulyTerminated: Boolean
        get() = workerFinished.get() || (isDone && !isCancelled)

    override fun run() {
        try {
            super.run()
        } finally {
            workerFinished.set(true)
            if (isCancelled) {
                runCatching(cancelledResult).fold(completion::complete, completion::completeExceptionally)
            } else {
                runCatching { get() }.fold(completion::complete, completion::completeExceptionally)
            }
        }
    }

    /** execute() 拒绝任务时没有 worker 会进入 run()；显式完成，交由统一 C 层补账。 */
    fun reject(error: Throwable) {
        workerFinished.set(true)
        completion.completeExceptionally(error)
    }
}

private sealed interface ApkSelection {
    data class Ready(val artifact: ArtifactRef) : ApkSelection
    data class Failed(val code: String, val reason: String) : ApkSelection
}

const val NO_APK = "NO_APK"
const val MULTIPLE_APKS_NEED_CHOOSER = "MULTIPLE_APKS_NEED_CHOOSER"
const val ARTIFACT_LOCAL_MISSING = "ARTIFACT_LOCAL_MISSING"
