package com.hangox.intellij.forge.run

import java.nio.file.Path

import com.hangox.intellij.forge.model.ErrorEvent
import com.hangox.intellij.forge.model.ForgeEvent
import com.hangox.intellij.forge.model.HookOn
import com.hangox.intellij.forge.model.HookPhase
import com.hangox.intellij.forge.model.HookStepFinishedEvent
import com.hangox.intellij.forge.model.HookStepStartedEvent
import com.hangox.intellij.forge.model.LogEvent
import com.hangox.intellij.forge.model.LogSource
import com.hangox.intellij.forge.model.LogStream
import com.hangox.intellij.forge.model.WarningEvent
import com.hangox.intellij.forge.model.SessionState
import com.hangox.intellij.forge.model.StepStatus

/**
 * T11 纯逻辑：Stop 决策、远端 cancel 命令构造、日志渲染。
 *
 * 不依赖 IntelliJ 运行时，可单测。Stop 语义逐条对应 ADR-07 §3.7 的表；cancel 命令面对齐
 * 05-CLI与IDE协议.md §二（`forge cancel <job_id> [--force] --output json`）。
 */

/**
 * Stop 决策结果。四类动作互斥，ProcessHandler 只按它行动，不自己再判一次。
 */
sealed interface StopAction {
    /** 只停本地进程/解析，不碰远端。message 用于 UI 提示。 */
    data class LocalOnly(val message: String) : StopAction

    /** 远端 job 非终态：调 `forge cancel <jobId> --output json`。 */
    data class CancelRemote(val jobId: String) : StopAction

    /** runner uncertain：需用户确认后调 `forge cancel <jobId> --force --output json`（fenced=true 才算成功）。 */
    data class ForceCancel(val jobId: String) : StopAction

    /** Debug 已 attached：结束 debugger session，不调远端 cancel（真正结束逻辑在 T14）。 */
    data class EndDebugger(val jobId: String) : StopAction
}

/**
 * ADR-07 §3.7 Stop 语义。输入当前会话事实，输出唯一动作。
 *
 * 顺序即优先级：debug attached > 尚无 jobId > 远端已终态（只看本地阶段）> uncertain > 非终态。
 * - 尚无 jobId：只停本地（G5：jobId 前 Stop 只停本地）。
 * - job 非终态：远端取消。
 * - runner uncertain：强制取消需确认（G5：--force 前显示双执行风险；T11 无确认对话框，AS 层
 *   收到 [StopAction.ForceCancel] 时只停本地并提示，不静默带 --force）。
 * - job 已终态但本地阶段（Download/Boot/Install/Launch/Debug）进行中：跳过远端 cancel（G5：
 *   INSTALLING 阶段 Stop 不调用 cancel，不能出现 ALREADY_TERMINAL）。
 * - cancel 无法确认 → CANCEL_UNCONFIRMED 由 reducer 处理，不在本决策里。
 */
fun decideStop(session: SessionState?, debugAttached: Boolean): StopAction {
    val jobId = session?.jobId
    if (debugAttached && jobId != null) return StopAction.EndDebugger(jobId)
    if (jobId == null) return StopAction.LocalOnly("未提交远程构建")

    val terminal = session.remote.terminal
    if (terminal == null) {
        // 远端未终态。
        return if (session.remote.uncertainSince != null) {
            StopAction.ForceCancel(jobId)
        } else {
            StopAction.CancelRemote(jobId)
        }
    }

    // 远端已终态：只需决定要不要停本地阶段。
    return if (isLocalPhaseActive(session)) {
        StopAction.LocalOnly("远端已终态，仅停止本地阶段")
    } else {
        StopAction.LocalOnly("远端已终态")
    }
}

/** 本地阶段是否进行中：pull 未完成、任一设备 boot/install/launch 未终态、或 debug 未终态。 */
fun isLocalPhaseActive(session: SessionState): Boolean {
    val artifactsActive = session.plan.pullRequired && !session.artifacts.completed && !session.artifacts.failed
    val devicesActive = session.devices.devices.values.any { !it.allSettled() }
    val debugActive = session.plan.debugRequired &&
        (session.debug.status == StepStatus.PENDING || session.debug.status == StepStatus.RUNNING)
    return artifactsActive || devicesActive || debugActive
}

/** forge cancel 命令 argv（05 §二命令面：`forge cancel <job_id> [--force] --output json`）。 */
fun cancelCommand(forgeExecutable: Path, jobId: String, force: Boolean): List<String> = buildList {
    add(forgeExecutable.toString())
    add("cancel")
    add(jobId)
    if (force) add("--force")
    add("--output")
    add("json")
}

/**
 * 日志渲染：LogEvent → console 行。
 *
 * runner 日志原样；client 日志（IDE 本地日志）加 `[forge] ` 前缀区分来源。stderr 单独标 errorStream，
 * console 据此着色（05 §四：stream 保留来源，插件据此着色）。
 */
data class ConsoleLine(
    val text: String,
    val errorStream: Boolean,
)

fun renderLog(event: LogEvent): ConsoleLine {
    val prefix = if (event.source == LogSource.CLIENT) "[forge] " else ""
    return ConsoleLine(
        text = prefix + event.line,
        errorStream = event.stream == LogStream.STDERR,
    )
}

/**
 * 所有用户可见诊断都必须有 Run Console fallback。Warning/Error 不能只进入 reducer recentEvents：若 UI
 * listener/Tool Window 尚未打开或异常，它们仍要在当前 Run Console 里可见。
 */
fun renderConsoleEvent(event: ForgeEvent): ConsoleLine? = when (event) {
    is LogEvent -> renderLog(event)
    is HookStepStartedEvent -> ConsoleLine(
        "${hookLabel(event.on, event.phase, event.stepIndex, event.attemptId)} 开始",
        errorStream = false,
    )
    is HookStepFinishedEvent -> {
        val result = when {
            event.signal != null -> "信号 ${event.signal}"
            event.exitCode != null -> "退出码 ${event.exitCode}"
            else -> "未取得退出码"
        }
        ConsoleLine(
            "${hookLabel(event.on, event.phase, event.stepIndex, event.attemptId)} 结束（$result，${event.durationMs} ms）",
            errorStream = event.signal != null || event.exitCode != 0L,
        )
    }
    is WarningEvent -> ConsoleLine("[forge][warning:${event.code}] ${event.message}", errorStream = false)
    is ErrorEvent -> ConsoleLine("[forge][error:${event.stage}/${event.code}] ${event.message}", errorStream = true)
    else -> null
}

private fun hookLabel(on: HookOn, phase: HookPhase, index: Long, attemptId: String): String {
    val origin = if (on == HookOn.CLIENT) "客户端" else "构建机"
    val timing = if (phase == HookPhase.BEFORE) "前置" else "后置"
    return "[forge] $origin${timing}钩子第 ${index + 1} 步（$attemptId）"
}
