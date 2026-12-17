package com.hangox.intellij.forge.deploy

import com.android.ddmlib.AndroidDebugBridge
import com.android.ddmlib.IDevice
import com.android.tools.idea.run.DeviceHandleAndroidDevice
import kotlinx.coroutines.Deferred

/**
 * T12 AS 适配层：AVD 启动与 ddmlib online 等待（06 §一 / UC-07 / UC-08）。
 *
 * 核心不变量（10 篇 3.2 反证）：`boot*()` 返回的 [Deferred] 完成 ≠ 设备 online，必须继续
 * 轮询 ddmlib `IDevice.isOnline` 直到为真（或超时/取消/断开）。状态推进全部走纯状态机
 * [bootTransition]，这里只做 AS / ddmlib / 协程收口。
 *
 * 运行时正确性由 T17 sandbox 验证（真实 AVD boot → ddmlib online 链路）。
 */
/** boot 状态和可供 installer/debug 使用的真实 ddmlib 设备；非 ONLINE 一律没有 device。 */
data class BootOutcome(
    val state: BootState,
    val device: IDevice?,
)

class ForgeDeviceBootCoordinator {

    /**
     * 启动离线 AVD 并等待 online。
     *
     * @param device AS 的离线 AVD 设备句柄。
     * @param bootOption 启动方式（default/cold/snapshot）。
     * @param timeoutMs online 等待上限（06 §一：默认 120s，可配置）。
     * @param pollIntervalMs ddmlib isOnline 轮询间隔。
     * @param isCancelled 轮询每拍检查一次；返回 true 时终止等待判 CANCELLED。
     * @param onState 每步状态变化回调（适配层把 BootState 渲染成 UI / 写审计）。
     *
     * ⚠️ 反证落点：boot*() 之后**不会**立即判 ONLINE——先喂 [BootEvent.BootReturned]（仍 BOOTING），
     * 只有 ddmlib isOnline 为真才喂 [BootEvent.OnlineDetected]。想「boot 一返回就判 online」的
     * 笨实现绕不过这条。
     */
    suspend fun bootAndAwaitOnline(
        device: DeviceHandleAndroidDevice,
        bootRequest: AvdBootRequest,
        timeoutMs: Long,
        pollIntervalMs: Long = 500L,
        isCancelled: () -> Boolean = { false },
        onState: (BootState) -> Unit = {},
    ): BootOutcome {
        var state = bootTransition(BootState(), BootEvent.BootStarted, timeoutMs)
        onState(state)

        // ① 发起 boot：当前 AS 261 + 本机 Handle 实测三种方法都存在；Cold/Snapshot 的 selector 触发路径
        // 尚未真机验证。Snapshot 没有对象时 fail-closed，绝不降级成 Default Boot。
        val booted: Deferred<IDevice> = when (bootRequest.option) {
            AvdBootOption.DEFAULT -> device.bootDefault()
            AvdBootOption.COLD_BOOT -> device.coldBoot()
            AvdBootOption.SNAPSHOT -> bootRequest.snapshot?.let(device::bootFromSnapshot)
                ?: return finish(state, BootEvent.BootFailed("AVD_BOOT_SNAPSHOT_MISSING"), timeoutMs, onState)
        }

        // ② boot Deferred 自身也必须可取消/超时，不能只给其后的 isOnline 轮询设 timeout。每拍检查
        // isCancelled；超时主动 cancel Deferred，避免一个卡住的 emulator launch 永久占住部署会话。
        var bootElapsed = 0L
        while (!booted.isCompleted) {
            if (isCancelled()) {
                booted.cancel()
                return finish(state, BootEvent.Cancelled, timeoutMs, onState)
            }
            kotlinx.coroutines.delay(pollIntervalMs)
            bootElapsed += pollIntervalMs
            if (bootElapsed >= timeoutMs) {
                booted.cancel()
                return finish(state, BootEvent.Elapsed(timeoutMs), timeoutMs, onState)
            }
        }

        // ③ boot Deferred 完成 ≠ online：只喂 BootReturned（状态机仍停留 BOOTING）。
        val result = runCatching { booted.await() }
        if (result.isFailure) {
            return finish(state, BootEvent.BootFailed("AVD_BOOT_FAILED"), timeoutMs, onState)
        }
        val ddmlibDevice = result.getOrThrow()
        state = bootTransition(state, BootEvent.BootReturned, timeoutMs)
        onState(state)

        // ④ 轮询 ddmlib isOnline，直到真 / 超时 / 取消 / 断开。
        var onlineElapsed = 0L
        while (true) {
            if (isCancelled()) {
                return finish(state, BootEvent.Cancelled, timeoutMs, onState)
            }
            val online = runCatching { ddmlibDevice.isOnline }.getOrElse { false }
            if (online) {
                state = bootTransition(state, BootEvent.OnlineDetected, timeoutMs)
                onState(state)
                return BootOutcome(state, ddmlibDevice)
            }
            // 物理断开探针（T17 遗留④ 修复）：设备对象是否已从 ddmlib 设备表消失。
            // QA 真机实锤（2026-08-31）：`serialNumber` 是构造期字段，进程被杀后仍保持非 null，故按
            // serial 查 AndroidDebugBridge 设备表成员资格；查不到 bridge/查询异常时保守视为仍在。
            val stillPresent = runCatching {
                AndroidDebugBridge.getBridge()?.devices?.any { it.serialNumber == ddmlibDevice.serialNumber } == true
            }.getOrDefault(true)
            if (!stillPresent) {
                return finish(state, BootEvent.Disconnected, timeoutMs, onState)
            }
            kotlinx.coroutines.delay(pollIntervalMs)
            onlineElapsed += pollIntervalMs
            state = bootTransition(state, BootEvent.Elapsed(pollIntervalMs), timeoutMs)
            onState(state)
            if (onlineElapsed >= timeoutMs || state.phase == BootPhase.TIMEOUT) return BootOutcome(state, null)
        }
    }

    private fun finish(
        state: BootState,
        event: BootEvent,
        timeoutMs: Long,
        onState: (BootState) -> Unit,
    ): BootOutcome {
        val terminal = bootTransition(state, event, timeoutMs)
        onState(terminal)
        return BootOutcome(terminal, null)
    }
}
