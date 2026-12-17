package com.hangox.intellij.forge.deploy

import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertTrue

/**
 * T12 完成标准的五类路径（在线/离线/超时/取消/物理断开）+ 10 篇 3.2 反证的正反对照。
 *
 * 反证核心：一个「boot() 一返回就判 online」的笨实现，会被 `BootReturned 后仍 BOOTING` 这条
 * 断言拦住——boot 返回只是启动请求完成，不等于 ddmlib online。
 */
class ForgeDeviceModelTest {

    @Test
    fun `在线设备解析为 ONLINE`() {
        val target = resolveDeviceTarget(DeviceTargetFact("emulator-5554", online = true, virtual = true), null)
        assertEquals(DeviceTargetKind.ONLINE, target.kind)
        assertFalse(target.requiresBoot)
        assertFalse(target.unavailable)
    }

    @Test
    fun `离线虚拟设备解析为 OFFLINE_AVD 且带 boot option`() {
        val target = resolveDeviceTarget(DeviceTargetFact("Pixel_9_API_35", online = false, virtual = true), AvdBootOption.COLD_BOOT)
        assertEquals(DeviceTargetKind.OFFLINE_AVD, target.kind)
        assertEquals(AvdBootOption.COLD_BOOT, target.bootOption)
        assertTrue(target.requiresBoot)
    }

    @Test
    fun `离线虚拟设备缺 boot option 回退 DEFAULT`() {
        val target = resolveDeviceTarget(DeviceTargetFact("Pixel_9_API_35", online = false, virtual = true), null)
        assertEquals(AvdBootOption.DEFAULT, target.bootOption)
    }

    @Test
    fun `断开的物理设备解析为 DISCONNECTED_PHYSICAL（不能自动启动）`() {
        val target = resolveDeviceTarget(DeviceTargetFact("SAMSUNG_S23", online = false, virtual = false), null)
        assertEquals(DeviceTargetKind.DISCONNECTED_PHYSICAL, target.kind)
        assertTrue(target.unavailable)
        assertFalse(target.requiresBoot)
    }

    @Test
    fun `批量解析保留顺序且单台断开不影响其它设备`() {
        val targets = resolveDeviceTargets(
            listOf(
                DeviceTargetFact("emulator-5554", online = true, virtual = true),
                DeviceTargetFact("SAMSUNG_S23", online = false, virtual = false),
                DeviceTargetFact("Pixel_9_API_35", online = false, virtual = true),
            ),
        ) { AvdBootOption.DEFAULT }
        assertEquals(listOf("emulator-5554", "SAMSUNG_S23", "Pixel_9_API_35"), targets.map { it.id })
        assertEquals(DeviceTargetKind.ONLINE, targets[0].kind)
        assertEquals(DeviceTargetKind.DISCONNECTED_PHYSICAL, targets[1].kind)
        assertEquals(DeviceTargetKind.OFFLINE_AVD, targets[2].kind)
    }
}

class ForgeAvdBootTest {

    private val timeoutMs = 120_000L

    @Test
    fun `反证——boot 返回后仍 BOOTING，不是 ONLINE`() {
        val afterReturn = bootSequence(
            listOf(BootEvent.BootStarted, BootEvent.BootReturned),
            timeoutMs,
        )
        assertEquals(BootPhase.BOOTING, afterReturn.phase, "boot() 返回 ≠ 设备已 online，笨实现会被这条拦住")
    }

    @Test
    fun `离线 AVD 完整链路——boot 开始→返回→ddmlib online 确认→ONLINE`() {
        val online = bootSequence(
            listOf(
                BootEvent.BootStarted,
                BootEvent.BootReturned,
                BootEvent.Elapsed(18_000), // 已等待 18s，仍未 online
                BootEvent.OnlineDetected,
            ),
            timeoutMs,
        )
        assertEquals(BootPhase.ONLINE, online.phase)
        assertTrue(online.terminal)
    }

    @Test
    fun `超时——BOOTING 累计超过 timeoutMs 判 TIMEOUT`() {
        val timedOut = bootSequence(
            listOf(BootEvent.BootStarted, BootEvent.Elapsed(60_000), BootEvent.Elapsed(60_001)),
            timeoutMs,
        )
        assertEquals(BootPhase.TIMEOUT, timedOut.phase)
        assertTrue(timedOut.terminal)
    }

    @Test
    fun `超时前到达 ONLINE 不误判 TIMEOUT`() {
        val online = bootSequence(
            listOf(BootEvent.BootStarted, BootEvent.Elapsed(119_999), BootEvent.OnlineDetected),
            timeoutMs,
        )
        assertEquals(BootPhase.ONLINE, online.phase)
    }

    @Test
    fun `取消——BOOTING 中取消判 CANCELLED`() {
        val cancelled = bootSequence(listOf(BootEvent.BootStarted, BootEvent.Cancelled), timeoutMs)
        assertEquals(BootPhase.CANCELLED, cancelled.phase)
        assertTrue(cancelled.terminal)
    }

    @Test
    fun `物理断开——BOOTING 中断开判 DISCONNECTED`() {
        val disconnected = bootSequence(listOf(BootEvent.BootStarted, BootEvent.Disconnected), timeoutMs)
        assertEquals(BootPhase.DISCONNECTED, disconnected.phase)
    }

    @Test
    fun `ONLINE 是 boot 阶段的终态，后续安装期断开由 T13 处理`() {
        val online = bootSequence(listOf(BootEvent.BootStarted, BootEvent.OnlineDetected), timeoutMs)
        assertEquals(BootPhase.ONLINE, online.phase)
        assertTrue(online.terminal)
    }

    @Test
    fun `boot 失败带错误码`() {
        val failed = bootSequence(
            listOf(BootEvent.BootStarted, BootEvent.BootFailed("AVD_BOOT_FAILED")),
            timeoutMs,
        )
        assertEquals(BootPhase.FAILED, failed.phase)
        assertEquals("AVD_BOOT_FAILED", failed.errorCode)
    }

    @Test
    fun `终态不再被后续事件改变`() {
        val online = bootSequence(listOf(BootEvent.BootStarted, BootEvent.OnlineDetected), timeoutMs)
        val stillOnline = bootTransition(online, BootEvent.Cancelled, timeoutMs)
        assertEquals(BootPhase.ONLINE, stillOnline.phase)
    }

    @Test
    fun `未开始的 Elapsed 事件只累计时间不推进阶段`() {
        val pending = bootTransition(BootState(), BootEvent.Elapsed(5_000), timeoutMs)
        assertEquals(BootPhase.PENDING, pending.phase)
        assertEquals(5_000, pending.elapsedMs)
    }
}
