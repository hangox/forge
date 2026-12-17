package com.hangox.intellij.forge.deploy

/**
 * T12 纯 AVD boot 状态机（06 §一 / UC-07 / UC-08）。
 *
 * 关键不变量（10 篇 3.2 反证）：**boot() 返回 ≠ 设备已 online**。`BootReturned` 只表示
 * 启动请求完成/Deferred 完成，必须继续等待 ddmlib `IDevice.isOnline` 的独立确认
 * （[BootEvent.OnlineDetected]）才到 [BootPhase.ONLINE]。一个「boot 一返回就判 online」的
 * 笨实现会被「boot 返回后仍 BOOTING」这条断言当场拦住。
 *
 * 时间显式由 [BootEvent.Elapsed] 喂入（不读时钟），超时判定是纯函数、可直接单测。
 */

/** AVD boot 阶段。 */
enum class BootPhase {
    /** 尚未开始。 */
    PENDING,

    /** 已调用 boot()，等待 ddmlib online 确认（boot 返回后仍停留在此阶段）。 */
    BOOTING,

    /** ddmlib IDevice.isOnline 已确认。 */
    ONLINE,

    /** boot 失败（AVD_BOOT_FAILED）。 */
    FAILED,

    /** 等待 online 超时（AVD_BOOT_TIMEOUT）。 */
    TIMEOUT,

    /** 用户取消。 */
    CANCELLED,

    /** 设备物理断开（DEVICE_OFFLINE）。 */
    DISCONNECTED,
}

/** boot 状态机的输入事件。 */
sealed interface BootEvent {
    /** boot() 被调用。 */
    data object BootStarted : BootEvent

    /** boot() 返回 / Deferred 完成——设备进程可能已起，但**不等于 online**。 */
    data object BootReturned : BootEvent

    /** ddmlib `IDevice.isOnline == true` 的独立确认。 */
    data object OnlineDetected : BootEvent

    /** 时间流逝（毫秒）；纯函数不读时钟，由调用方喂 delta。 */
    data class Elapsed(val deltaMs: Long) : BootEvent

    /** boot 失败，带错误码。 */
    data class BootFailed(val errorCode: String) : BootEvent

    /** 用户取消。 */
    data object Cancelled : BootEvent

    /** 设备物理断开。 */
    data object Disconnected : BootEvent
}

/** boot 状态（不可变）。 */
data class BootState(
    val phase: BootPhase = BootPhase.PENDING,
    val errorCode: String? = null,
    val elapsedMs: Long = 0,
) {
    val terminal: Boolean get() = phase in TERMINAL_PHASES

    companion object {
        private val TERMINAL_PHASES = setOf(
            BootPhase.ONLINE, BootPhase.FAILED, BootPhase.TIMEOUT, BootPhase.CANCELLED, BootPhase.DISCONNECTED,
        )
    }
}

/**
 * 单步状态转移。终态不再变；非法转移（事件与当前阶段不匹配）保持原态不抛错。
 *
 * @param timeoutMs 等待 online 的超时上限（06 §一：默认 120s，可配置）。
 */
fun bootTransition(state: BootState, event: BootEvent, timeoutMs: Long): BootState {
    if (state.terminal) return state
    return when (event) {
        is BootEvent.BootStarted ->
            if (state.phase == BootPhase.PENDING) state.copy(phase = BootPhase.BOOTING) else state

        // ⚠️ 反证核心：boot 返回不推进到 ONLINE，仍停留 BOOTING，等 OnlineDetected。
        is BootEvent.BootReturned -> state

        is BootEvent.OnlineDetected ->
            if (state.phase == BootPhase.BOOTING) state.copy(phase = BootPhase.ONLINE) else state

        is BootEvent.Elapsed -> {
            val elapsed = state.elapsedMs + event.deltaMs
            when {
                state.phase == BootPhase.BOOTING && elapsed >= timeoutMs ->
                    state.copy(phase = BootPhase.TIMEOUT, elapsedMs = elapsed)
                else -> state.copy(elapsedMs = elapsed)
            }
        }

        is BootEvent.BootFailed ->
            if (state.phase == BootPhase.BOOTING) state.copy(phase = BootPhase.FAILED, errorCode = event.errorCode) else state

        is BootEvent.Cancelled ->
            if (state.phase == BootPhase.BOOTING) state.copy(phase = BootPhase.CANCELLED) else state

        is BootEvent.Disconnected ->
            if (state.phase == BootPhase.BOOTING) state.copy(phase = BootPhase.DISCONNECTED) else state
    }
}

/** 依次喂一串事件，返回最终状态（测试辅助，也供适配层复用）。 */
fun bootSequence(events: List<BootEvent>, timeoutMs: Long, initial: BootState = BootState()): BootState =
    events.fold(initial) { state, event -> bootTransition(state, event, timeoutMs) }
