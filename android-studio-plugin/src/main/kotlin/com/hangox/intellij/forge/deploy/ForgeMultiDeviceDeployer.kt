package com.hangox.intellij.forge.deploy

import com.android.ddmlib.IDevice
import com.hangox.intellij.forge.model.DeviceStep
import com.hangox.intellij.forge.model.DeviceStepResultEvent
import com.hangox.intellij.forge.model.StepStatus
import com.intellij.openapi.diagnostic.Logger
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit

/**
 * T13 AS 适配层：多设备有界并发部署（06 §一.7：默认并发 3，取消停全部子任务）。
 *
 * 编排逻辑（汇总、错误码）在纯模型 [ForgeDeploy.kt] 里、可单测；这里只做
 * ddmlib 收口与线程池调度。每台设备一个任务（install → launch），成功/失败各自 emit
 * [DeviceStepResultEvent]，一台失败不阻塞其它设备；取消时尚未开始的任务直接 SKIPPED。
 *
 * ⚠️ 有界并发 = 固定线程池（size = concurrency）的 streaming 效果——往池里 submit 全部设备
 * 任务，池同时只跑 concurrency 个，不是显式分批；ddmlib 阻塞安装中的强制中断（真·取消进行中
 * 的 install）是 T17 sandbox 验收点。
 *
 * T17 遗留⑦⑧：泛型编排核心 [deployBounded] 可注入 deployOne，使「覆盖每台设备 + 有界并发」
 * 有 JVM 自动化测试（此前完全无覆盖）；[timeoutMs] 补齐「一个 install 卡住会无限等」的超时
 * 边界（此前 `awaitTermination(Long.MAX_VALUE)`）。
 */
class ForgeMultiDeviceDeployer(
    private val installer: ForgeApkInstaller,
    private val launcher: ForgeAppLauncher,
) {

    private val log = Logger.getInstance(ForgeMultiDeviceDeployer::class.java)

    /** 部署入口：返回逐设备汇总，步骤结果经 [onStep] 外发（喂 reducer）。 */
    fun deploy(
        devices: List<Pair<String, IDevice>>,
        apkPath: String,
        component: String,
        concurrency: Int = 3,
        isCancelled: () -> Boolean = { false },
        onStep: (DeviceStepResultEvent) -> Unit = {},
        timeoutMs: Long = DEFAULT_DEPLOY_TIMEOUT_MS,
    ): DeploySummary = deployBounded(
        devices = devices,
        concurrency = concurrency,
        isCancelled = isCancelled,
        onStep = onStep,
        timeoutMs = timeoutMs,
    ) { serial, device, emit -> deployOne(serial, device, apkPath, component, emit) }

    /**
     * 泛型编排核心（internal 供 JVM 单测注入 fake deployOne）：
     * 往固定线程池 submit 全部设备 → 有界并发跑 → 超时兜底 → 保序汇总。
     *
     * @param deployOne 每台设备的部署动作；`emit` 是步骤结果外发通道（经 [onStep] 转发给调用方、
     *   同时登记进 per-serial-per-step 终态账本，供超时兜底判断「哪一步还没报终态」）。
     * @param timeoutMs 全部设备任务的总等待上限。超时后 [java.util.concurrent.ExecutorService.shutdownNow]
     *   强制中断仍在跑的 install（能否真正中断 ddmlib 阻塞调用是 QA 真机验收点）；对尚未报出
     *   终态的**单步**补终态——install 未报则 FAILED(INSTALL_TIMEOUT)，launch 未报则 SKIPPED。
     */
    internal fun <T> deployBounded(
        devices: List<Pair<String, T>>,
        concurrency: Int,
        isCancelled: () -> Boolean,
        onStep: (DeviceStepResultEvent) -> Unit,
        timeoutMs: Long,
        deployOne: (serial: String, device: T, emit: (DeviceStepResultEvent) -> Unit) -> DeviceDeployResult,
    ): DeploySummary {
        val results = java.util.concurrent.ConcurrentHashMap<String, DeviceDeployResult>()
        // 每台设备每步（install/launch）的终态事实。只凭「deployOne 是否整体返回」判断超时补发，
        // 会误伤「install 已成功、launch 卡住」的设备（QA ⑧真机实锤：install 报过 SUCCEEDED 后
        // launch 超时，超时分支却补发一条矛盾的 INSTALL FAILED）。
        val stepResults = java.util.concurrent.ConcurrentHashMap<String, java.util.concurrent.ConcurrentHashMap<DeviceStep, DeviceStepResultEvent>>()
        // first-write-wins：同一 (serial, step) 只认第一个终态。僵尸线程在超时补偿之后才迟到完成的
        // 重复写被丢弃（保留 log.warn 诊断）——账本/summary/事件流三处永远一致，构造上保证，
        // 不依赖 QA 真机撞见才发现（reviewer ⑧复验补的第二处）。
        val emit: (DeviceStepResultEvent) -> Unit = { event ->
            val steps = stepResults.computeIfAbsent(event.serial) { java.util.concurrent.ConcurrentHashMap() }
            val previous = steps.putIfAbsent(event.step, event)
            if (previous == null) {
                onStep(event)
            } else {
                log.warn(
                    "丢弃迟到的重复步骤终态 serial=${event.serial} step=${event.step} 新=${event.status}（已有=${previous.status}）",
                )
            }
        }
        val pool = Executors.newFixedThreadPool(concurrency)

        for ((serial, device) in devices) {
            pool.submit {
                if (isCancelled()) {
                    // 取消：尚未开始的设备 SKIPPED（不 install 也不 launch）。
                    emit(DeviceStepResultEvent(serial, DeviceStep.INSTALL, StepStatus.SKIPPED, null))
                    emit(DeviceStepResultEvent(serial, DeviceStep.LAUNCH, StepStatus.SKIPPED, null))
                    results[serial] = DeviceDeployResult(serial, StepStatus.SKIPPED, null, StepStatus.SKIPPED, null)
                    return@submit
                }
                // putIfAbsent 与超时分支对称：僵尸线程超时后才返回时，不覆盖超时分支已补偿的结果。
                results.putIfAbsent(serial, deployOne(serial, device, emit))
            }
        }

        pool.shutdown()
        val finished = pool.awaitTermination(timeoutMs, TimeUnit.MILLISECONDS)
        if (!finished) {
            // ⑧：一个 install 卡住不能无限等。shutdownNow 尝试中断阻塞中的 install；对**尚未报出
            // 终态的单步**补终态——按步判断而不是按「deployOne 整体返回」判断（install 已成功的
            // 设备只补 launch，不重报 install）。putIfAbsent 防竞态覆盖，任务恰好在中断边界完成时
            // 以它的结果为准。
            pool.shutdownNow()
            for ((serial, _) in devices) {
                if (results.containsKey(serial)) continue
                val steps = stepResults.computeIfAbsent(serial) { java.util.concurrent.ConcurrentHashMap() }
                if (steps[DeviceStep.INSTALL] == null) {
                    emit(DeviceStepResultEvent(serial, DeviceStep.INSTALL, StepStatus.FAILED, INSTALL_TIMEOUT))
                }
                if (steps[DeviceStep.LAUNCH] == null) {
                    emit(DeviceStepResultEvent(serial, DeviceStep.LAUNCH, StepStatus.SKIPPED, null))
                }
                val install = steps[DeviceStep.INSTALL]!!.status
                val installCode = steps[DeviceStep.INSTALL]!!.code
                val launch = steps[DeviceStep.LAUNCH]!!.status
                val launchCode = steps[DeviceStep.LAUNCH]!!.code
                results.putIfAbsent(
                    serial,
                    DeviceDeployResult(serial, install, installCode, launch, launchCode),
                )
            }
        }

        // 保序汇总（ConcurrentHashMap 不保序，按 devices 顺序重排）。
        val ordered = devices.map { (serial, _) -> results[serial]!! }
        return summarizeDeploy(ordered)
    }

    /** 单台设备：install →（成功才）launch，各 emit 一步结果。 */
    private fun deployOne(
        serial: String,
        device: IDevice,
        apkPath: String,
        component: String,
        emit: (DeviceStepResultEvent) -> Unit,
    ): DeviceDeployResult {
        val install = installer.install(device, apkPath)
        emit(
            DeviceStepResultEvent(
                serial = serial,
                step = DeviceStep.INSTALL,
                status = if (install.success) StepStatus.SUCCEEDED else StepStatus.FAILED,
                code = if (install.success) null else installErrorCode(1, install.errorText ?: ""),
                detail = if (install.success) null else install.errorText,
            ),
        )

        return if (!install.success) {
            // 安装失败不启动：launch SKIPPED。
            emit(DeviceStepResultEvent(serial, DeviceStep.LAUNCH, StepStatus.SKIPPED, null))
            DeviceDeployResult(serial, StepStatus.FAILED, installErrorCode(1, install.errorText ?: ""), StepStatus.SKIPPED, null)
        } else {
            val launch = launcher.launch(device, component)
            emit(
                DeviceStepResultEvent(
                    serial = serial,
                    step = DeviceStep.LAUNCH,
                    status = if (launch.success) StepStatus.SUCCEEDED else StepStatus.FAILED,
                    code = if (launch.success) null else launchErrorCode(1),
                    detail = if (launch.success) null else launch.errorText,
                ),
            )
            DeviceDeployResult(serial, StepStatus.SUCCEEDED, null, if (launch.success) StepStatus.SUCCEEDED else StepStatus.FAILED, if (launch.success) null else launchErrorCode(1))
        }
    }
}
