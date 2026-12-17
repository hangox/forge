package com.hangox.intellij.forge.debug

import com.hangox.intellij.forge.model.DebugResultEvent
import com.hangox.intellij.forge.model.StepStatus

/**
 * T14 纯模型：debuggable 判定 + Java Debug attach 状态机（07-Debug执行器.md / ADR-04）。
 *
 * 只依赖纯 Kotlin + T8 的 [StepStatus]（本身无 AS 依赖），可普通 JVM 单测。两条反证
 * （10 篇 3.2 + 00-概述 5.2）都钉在这里：
 *
 * 1. **不能按 build type 名称判 debuggable**——[judgeDebuggable] 只看 [DebuggableFact.debuggable]
 *    这个真实标志（applicationInfo.flags 的 DEBUGGABLE 位 / `IdeBuildType.isDebuggable()`），
 *    不看 [DebuggableFact.buildTypeName]。名字叫 `debug` 但标志为 false 的笨实现会被反证测试拦住。
 *
 * 2. **attach 完成（[DebugPhase.ATTACHED]）才是 Debug 成功终态，产品所有者已裁决**——运行时会话
 *    到「JDWP / XDebug 连接建立」即 SUCCEEDED（UC-09「Debug Tool Window 出现，断点可命中」）。
 *    反证防的是更弱的笨实现：**App 进程启动 / ddmlib Client 出现（[DebugEvent.ClientDetected]）
 *    后仍非终态**——不能连 attach 都没做就判成功。
 *
 * 真实断点命中的可观测信息（suspend + top frame）不作为本状态机的终态——它是 T3/T17/T18 验收层
 * 的证据要求（ADR-04），生产运行时终态语义与验收证据解耦；suspend enrich 展示留 T17 接真实
 * XDebuggerManager 时再补，不在本纯模型里制造一个无人消费的字段。
 *
 * 时间显式由 [DebugEvent.Elapsed] 喂入（不读时钟），超时判定是纯函数、可直接单测。
 */

/** Debug 层错误码（07 §UC-11 / UC-36 / T17 遗留⑫）。 */
const val VARIANT_NOT_DEBUGGABLE = "VARIANT_NOT_DEBUGGABLE"
const val DEBUG_CLIENT_TIMEOUT = "DEBUG_CLIENT_TIMEOUT"
const val DEBUG_ATTACH_FAILED = "DEBUG_ATTACH_FAILED"
const val DEBUG_ATTACH_TIMEOUT = "DEBUG_ATTACH_TIMEOUT"

/**
 * 从 AS 适配层归约出的可调试性事实。
 *
 * @param buildTypeName build type 名称，仅作诊断展示，**绝不参与判定**。
 * @param debuggable 真实可调试标志——`applicationInfo.flags & FLAG_DEBUGGABLE` 或
 *   `IdeBuildType.isDebuggable()`；null = Sync 未就绪 / 标志读不到。
 */
data class DebuggableFact(
    val buildTypeName: String,
    val debuggable: Boolean?,
)

/** debuggable 判定结果。 */
sealed interface DebuggableVerdict {
    /** 真实标志为 true：允许 Debug。 */
    data object Debuggable : DebuggableVerdict

    /** 真实标志为 false：构建前阻断，不提交远程 job。 */
    data object NotDebuggable : DebuggableVerdict

    /** 标志读不到（Sync 未就绪等）：同样阻断，宁可保守也不放行一个无法确认可调试性的 variant。 */
    data object Unknown : DebuggableVerdict
}

/**
 * 纯函数：只按真实 [DebuggableFact.debuggable] 标志判定，不看 build type 名称。
 *
 * 反证落点：`DebuggableFact(buildTypeName="debug", debuggable=false)` → [DebuggableVerdict.NotDebuggable]
 * ——「名称等于 debug 就判可调试」的笨实现在这里会错判成 Debuggable，被反证测试拦住。
 */
fun judgeDebuggable(fact: DebuggableFact): DebuggableVerdict = when (fact.debuggable) {
    true -> DebuggableVerdict.Debuggable
    false -> DebuggableVerdict.NotDebuggable
    null -> DebuggableVerdict.Unknown
}

/**
 * Debug 提交前阻断文案（UC-11）：判定通过返回 null；非 Debuggable 返回阻断原因。
 *
 * [DebuggableFact] 为 null（Sync 未就绪 / 读不到 module）同样阻断——宁可保守，也不放行一个
 * 无法确认可调试性的 variant。
 */
fun debugPrecheckBlockReason(fact: DebuggableFact?): String? = when (judgeDebuggable(
    fact ?: DebuggableFact(buildTypeName = "unknown", debuggable = null),
)) {
    DebuggableVerdict.Debuggable -> null
    DebuggableVerdict.NotDebuggable ->
        "$VARIANT_NOT_DEBUGGABLE — ${fact?.buildTypeName ?: "unknown"} 的 debuggable=false"
    DebuggableVerdict.Unknown ->
        "无法确认 variant 可调试性（Gradle Sync 未就绪或读不到 module）"
}

/**
 * 从 AS 适配层归约出的 debugger 事实。
 *
 * @param debuggerId [AndroidDebugger.getId] 的字符串——AS 261 实测字面量：`Java` / `Native` /
 *   `Hybrid` / `Auto`（Detect automatically）。null = 没有解析出任何 debugger。
 * @param isNative [AndroidDebugger.isNative] 的解析结果——只有 `Auto` 用它把「Detect automatically
 *   最终解析为 Java」和「最终解析为 native」区分开；null = 读不到。
 */
data class DebuggerFact(
    val debuggerId: String?,
    val isNative: Boolean?,
)

/** debugger 类别判定结果。 */
sealed interface DebuggerVerdict {
    /** 最终解析为 Java debugger（含 Detect automatically 解析为 Java）：允许。 */
    data object Java : DebuggerVerdict

    /** Native debugger：构建前阻断（07 §一.3）。 */
    data object Native : DebuggerVerdict

    /** Hybrid debugger：构建前阻断。 */
    data object Hybrid : DebuggerVerdict

    /** 无法解析（无 debugger / 未知 id / Auto 解析不出结果）：构建前阻断。 */
    data object Unresolved : DebuggerVerdict
}

/**
 * 纯函数：按 [DebuggerFact] 的真实 id + isNative 分类，不猜。
 *
 * `Auto`（Detect automatically）按 [DebuggerFact.isNative] 落到 Java / Native：
 * 07 §一.3「Detect automatically 最终解析为 Java：允许」——isNative=false 即 Java；
 * isNative=true 即 Native（阻断）；isNative=null 解析不出，按 Unresolved 阻断。
 */
fun classifyDebugger(fact: DebuggerFact?): DebuggerVerdict = when (fact?.debuggerId) {
    null -> DebuggerVerdict.Unresolved
    "Java" -> DebuggerVerdict.Java
    "Native" -> DebuggerVerdict.Native
    "Hybrid" -> DebuggerVerdict.Hybrid
    "Auto" -> when (fact.isNative) {
        false -> DebuggerVerdict.Java
        true -> DebuggerVerdict.Native
        null -> DebuggerVerdict.Unresolved
    }
    else -> DebuggerVerdict.Unresolved
}

/**
 * Debug 提交前 debugger 类别阻断文案（07 §一.3 / UC-11）：Java 返回 null；Native / Hybrid /
 * 无法解析返回阻断原因。与 [debugPrecheckBlockReason] 是同一位置、同一性质的成对前置闸门。
 */
fun debuggerPrecheckBlockReason(fact: DebuggerFact?): String? = when (classifyDebugger(fact)) {
    DebuggerVerdict.Java -> null
    DebuggerVerdict.Native -> "当前 Debugger 暂不支持：检测结果 Native，Forge V1 仅支持 Java debugger"
    DebuggerVerdict.Hybrid -> "当前 Debugger 暂不支持：检测结果 Hybrid，Forge V1 仅支持 Java debugger"
    DebuggerVerdict.Unresolved -> "无法解析 Debugger 类型，Forge V1 仅支持 Java debugger"
}

/** Debug attach 阶段。 */
enum class DebugPhase {
    /** 尚未开始。 */
    PENDING,

    /** wait-for-debugger 已启动，等待目标 applicationId 的 ddmlib [Client] 出现。 */
    WAITING_FOR_DEBUGGER,

    /** Client 已出现，正在建立 JDWP / XDebug 连接。 */
    ATTACHING,

    /** JDWP / XDebug 连接已建立——成功终态（产品所有者裁决：attach 完成即 SUCCEEDED，UC-09）。 */
    ATTACHED,

    /** attach 失败（DEBUG_ATTACH_FAILED）。 */
    FAILED,

    /** 等待 Client 超时（DEBUG_CLIENT_TIMEOUT）。 */
    TIMEOUT,

    /** 用户取消。 */
    CANCELLED,
}

/** attach 状态机的输入事件。 */
sealed interface DebugEvent {
    /** wait-for-debugger 启动请求已发出（App 已在等待 debugger）。 */
    data object WaitDebuggerStarted : DebugEvent

    /** ddmlib [Client] 出现（目标 applicationId 的可调试进程）。 */
    data object ClientDetected : DebugEvent

    /** JDWP / XDebug 连接建立——推进到成功终态 [DebugPhase.ATTACHED]。 */
    data object DebuggerAttached : DebugEvent

    /** 时间流逝（毫秒）；纯函数不读时钟，由调用方喂 delta。 */
    data class Elapsed(val deltaMs: Long) : DebugEvent

    /** attach 失败，带错误码。 */
    data class AttachFailed(val errorCode: String) : DebugEvent

    /** 用户取消。 */
    data object Cancelled : DebugEvent
}

/** attach 状态（不可变）。 */
data class DebugState(
    val phase: DebugPhase = DebugPhase.PENDING,
    val errorCode: String? = null,
    val elapsedMs: Long = 0,
) {
    val terminal: Boolean get() = phase in TERMINAL_PHASES

    companion object {
        private val TERMINAL_PHASES = setOf(
            DebugPhase.ATTACHED, DebugPhase.FAILED, DebugPhase.TIMEOUT, DebugPhase.CANCELLED,
        )
    }
}

/**
 * 单步状态转移。终态不再变；非法转移（事件与当前阶段不匹配）保持原态不抛错。
 *
 * 成功语义（产品所有者裁决）：`DebuggerAttached` 把 ATTACHING → ATTACHED（**终态**）。
 * 反证防更弱的笨实现：`ClientDetected` 只到 ATTACHING，**连 attach 都没做不得判成功**——
 * 「App 进程一出现就判 Debug 成功」的笨实现会被 `ClientDetected 后仍非终态` 这条断言拦住。
 *
 * @param clientTimeoutMs 等待 Client 的超时上限（07 §一：默认 60s，可配置）。
 */
fun debugTransition(state: DebugState, event: DebugEvent, clientTimeoutMs: Long): DebugState {
    if (state.terminal) return state
    return when (event) {
        is DebugEvent.WaitDebuggerStarted ->
            if (state.phase == DebugPhase.PENDING) state.copy(phase = DebugPhase.WAITING_FOR_DEBUGGER) else state

        is DebugEvent.ClientDetected ->
            if (state.phase == DebugPhase.WAITING_FOR_DEBUGGER) state.copy(phase = DebugPhase.ATTACHING) else state

        // 成功终态：JDWP / XDebug 连接建立即 SUCCEEDED。
        is DebugEvent.DebuggerAttached ->
            if (state.phase == DebugPhase.ATTACHING) state.copy(phase = DebugPhase.ATTACHED) else state

        is DebugEvent.Elapsed -> {
            val elapsed = state.elapsedMs + event.deltaMs
            when {
                state.phase == DebugPhase.WAITING_FOR_DEBUGGER && elapsed >= clientTimeoutMs ->
                    state.copy(phase = DebugPhase.TIMEOUT, errorCode = DEBUG_CLIENT_TIMEOUT, elapsedMs = elapsed)
                else -> state.copy(elapsedMs = elapsed)
            }
        }

        is DebugEvent.AttachFailed ->
            if (state.phase == DebugPhase.ATTACHING) {
                state.copy(phase = DebugPhase.FAILED, errorCode = event.errorCode)
            } else {
                state
            }

        is DebugEvent.Cancelled ->
            if (!state.terminal) state.copy(phase = DebugPhase.CANCELLED) else state
    }
}

/** 依次喂一串事件，返回最终状态（测试辅助，也供适配层复用）。 */
fun debugSequence(events: List<DebugEvent>, clientTimeoutMs: Long, initial: DebugState = DebugState()): DebugState =
    events.fold(initial) { state, event -> debugTransition(state, event, clientTimeoutMs) }

/**
 * 终态 → reducer 的 [DebugResultEvent]（非终态返回 null）。
 *
 * - [DebugPhase.ATTACHED] → SUCCEEDED（attach 完成即 Debug 成功，产品所有者裁决）。
 * - [DebugPhase.FAILED] / [DebugPhase.TIMEOUT] → FAILED + 错误码。
 * - [DebugPhase.CANCELLED] → SKIPPED（取消不算失败，整体取消由 reducer 的 CANCELED 路径处理）。
 */
fun debugTerminalResult(state: DebugState): DebugResultEvent? = when (state.phase) {
    DebugPhase.ATTACHED -> DebugResultEvent(status = StepStatus.SUCCEEDED, code = null)
    DebugPhase.FAILED -> DebugResultEvent(status = StepStatus.FAILED, code = state.errorCode ?: DEBUG_ATTACH_FAILED)
    DebugPhase.TIMEOUT -> DebugResultEvent(status = StepStatus.FAILED, code = DEBUG_CLIENT_TIMEOUT)
    DebugPhase.CANCELLED -> DebugResultEvent(status = StepStatus.SKIPPED, code = null)
    else -> null
}
