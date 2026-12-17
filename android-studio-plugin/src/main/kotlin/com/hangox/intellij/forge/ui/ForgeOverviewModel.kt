package com.hangox.intellij.forge.ui

import com.hangox.intellij.forge.model.ForgeSnapshot
import com.hangox.intellij.forge.model.OverallResult
import com.hangox.intellij.forge.model.SessionState
import com.hangox.intellij.forge.model.StepStatus
import com.hangox.intellij.forge.run.renderConsoleEvent

/**
 * T17 纯模型：Tool Window Overview / Logs 的渲染视图模型。
 *
 * 只依赖 T8 的 [ForgeSnapshot] / [SessionState]（均无 AS 依赖）与 T11 的 [renderLog]，可普通 JVM
 * 单测——UI 层（Swing 适配）只做「视图模型 → 组件」，不自己再算一遍显示逻辑。这样
 * RemoteRobot 在 black-box lane 断言画面时，文案与状态映射有 JVM 级判据兜底。
 */

/** Overview 一行的设备部署状态。 */
data class DeviceOverviewLine(
    val serial: String,
    val boot: StepStatus,
    val install: StepStatus,
    val launch: StepStatus,
)

/** Overview 视图模型：仅包含「事件里真实存在的字段」，无字段不得虚构。 */
data class OverviewViewModel(
    /** 总体结果（英文枚举名，UI 层再做本地化/着色）。 */
    val overall: String,
    val jobId: String?,
    val remoteStatus: String?,
    val runnerPhase: String?,
    /** runner 失联覆盖态的时间戳；非空表示 uncertain。 */
    val uncertainSince: Long?,
    val devices: List<DeviceOverviewLine>,
    val debugStatus: String?,
    /** pull 失败（ARTIFACT_FAILED 判据之一）。 */
    val artifactFailed: Boolean,
    /** 已校验产物数量。 */
    val artifactCount: Int,
    val localFailure: String? = null,
)

/**
 * [ForgeSnapshot] → Overview 视图模型（纯）。空闲快照（无会话）产出「IDLE + 空字段」，
 * 不虚构 jobId / serial 等字段——对应 10 篇 §1.9「字段仅在事件存在时关联」的 UI 侧要求。
 */
fun renderOverview(snapshot: ForgeSnapshot): OverviewViewModel {
    val session = snapshot.session
    if (session == null) {
        return OverviewViewModel(
            overall = OverallResult.IDLE.name,
            jobId = null,
            remoteStatus = null,
            runnerPhase = null,
            uncertainSince = null,
            devices = emptyList(),
            debugStatus = null,
            artifactFailed = false,
            artifactCount = 0,
        )
    }
    return OverviewViewModel(
        overall = snapshot.overall.name,
        jobId = session.jobId,
        remoteStatus = session.remote.status?.name,
        runnerPhase = session.remote.runnerPhase?.name,
        uncertainSince = session.remote.uncertainSince,
        devices = session.devices.devices.values.map { device ->
            DeviceOverviewLine(
                serial = device.serial,
                boot = device.boot,
                install = device.install,
                launch = device.launch,
            )
        }.sortedBy { it.serial },
        debugStatus = session.debug.status.takeIf {
            session.plan.debugRequired && !(session.localFailure != null && it == StepStatus.PENDING)
        }?.name,
        artifactFailed = session.artifacts.failed,
        artifactCount = session.artifacts.verified.size,
        localFailure = session.localFailure,
    )
}

/** Logs 视图模型：最近诊断渲染成的控制台行（Log/Warning/Error 复用 Run Console 的统一约定）。 */
data class LogsViewModel(
    val lines: List<String>,
)

/** [ForgeSnapshot] → Logs 视图模型：保留所有可渲染诊断，按到达顺序展示（recentEvents 已有界）。 */
fun renderLogs(snapshot: ForgeSnapshot): LogsViewModel = LogsViewModel(
    lines = snapshot.recentEvents.mapNotNull(::renderConsoleEvent).map { it.text },
)

/**
 * [ForgeSnapshot] → Overview 文本行（纯）。Overview Tab 用它在「构造时先渲染当前快照」和
 * 「订阅后每次快照变化重渲染」共用同一份逻辑——T17 阶段 3 MINOR 的反证落点：构建已到终态后
 * 用户才首次打开 Tool Window 时，不再依赖「未来事件」触发渲染，构造时就把当前快照画出来。
 */
fun overviewLines(snapshot: ForgeSnapshot): List<String> {
    val vm = renderOverview(snapshot)
    return buildList {
        add("总体：${vm.overall}")
        if (vm.localFailure != null) add("本地执行失败：${vm.localFailure}")
        if (vm.jobId != null) add("Job：${vm.jobId}")
        if (vm.remoteStatus != null) {
            add(if (vm.localFailure == null) "远端：${vm.remoteStatus}" else "远端最后状态：${vm.remoteStatus}")
        }
        if (vm.runnerPhase != null) add("Runner 阶段：${vm.runnerPhase}")
        if (vm.uncertainSince != null) add("失联于：${vm.uncertainSince}")
        if (vm.artifactFailed) add("产物：拉取失败")
        add("产物：${vm.artifactCount} 个已校验")
        if (vm.debugStatus != null) add("Debug：${vm.debugStatus}")
        for (device in vm.devices) {
            add("设备 ${device.serial}：boot=${device.boot} install=${device.install} launch=${device.launch}")
        }
    }
}
