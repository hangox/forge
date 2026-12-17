package com.hangox.intellij.forge.deploy

import com.hangox.intellij.forge.model.DeviceStep
import com.hangox.intellij.forge.model.DeviceStepResultEvent
import com.hangox.intellij.forge.model.StepStatus
import java.util.concurrent.CountDownLatch
import java.util.concurrent.atomic.AtomicInteger
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertTrue

/**
 * T17 遗留⑦⑧ 的 JVM 覆盖：泛型编排核心 [ForgeMultiDeviceDeployer.deployBounded] 可注入
 * fake deployOne，直接验证「覆盖每台设备 + 有界并发」与「超时兜底」——此前这两条 T13 硬要求
 * 完全无自动化测试（真实调度在 deploy() 的固定线程池里，语义 streaming 不是 waves）。
 *
 * 真机侧（ddmlib 阻塞 install 能否被 shutdownNow 真正中断）由 QA sandbox lane 验证，不在这里。
 */
class ForgeMultiDeviceDeployerTest {

    private val deployer = ForgeMultiDeviceDeployer(ForgeApkInstaller(), ForgeAppLauncher())

    private fun success(serial: String) = DeviceDeployResult(
        serial = serial,
        install = StepStatus.SUCCEEDED,
        installErrorCode = null,
        launch = StepStatus.SUCCEEDED,
        launchErrorCode = null,
    )

    private fun failed(serial: String) = DeviceDeployResult(
        serial = serial,
        install = StepStatus.FAILED,
        installErrorCode = INSTALL_UNKNOWN,
        launch = StepStatus.SKIPPED,
        launchErrorCode = null,
    )

    @Test
    fun `反证——覆盖每台设备：3 台全部被部署，不是只部署第一台`() {
        val deployed = java.util.Collections.synchronizedList(mutableListOf<String>())
        val devices = listOf("s1" to "d1", "s2" to "d2", "s3" to "d3")

        val summary = deployer.deployBounded(
            devices = devices,
            concurrency = 3,
            isCancelled = { false },
            onStep = {},
            timeoutMs = 10_000,
        ) { serial, _, _ ->
            deployed.add(serial)
            success(serial)
        }

        assertEquals(3, summary.total)
        assertEquals(3, summary.succeeded)
        assertEquals(3, deployed.size, "必须覆盖全部设备，不能只部署第一台")
        assertEquals(setOf("s1", "s2", "s3"), deployed.toSet())
    }

    @Test
    fun `有界并发——concurrency=2 时同一时刻最多 2 个任务在跑`() {
        val running = AtomicInteger(0)
        val peak = AtomicInteger(0)
        // 每个任务占用一会儿，制造并发重叠窗口。
        val devices = listOf("s1" to "d1", "s2" to "d2", "s3" to "d3", "s4" to "d4")

        deployer.deployBounded(
            devices = devices,
            concurrency = 2,
            isCancelled = { false },
            onStep = {},
            timeoutMs = 10_000,
        ) { serial, _, _ ->
            val now = running.incrementAndGet()
            peak.updateAndGet { max -> maxOf(max, now) }
            Thread.sleep(50)
            running.decrementAndGet()
            success(serial)
        }

        assertTrue(peak.get() <= 2, "有界并发被突破：峰值 ${peak.get()} > 2")
    }

    @Test
    fun `一台失败不阻塞其它设备`() {
        val summary = deployer.deployBounded(
            devices = listOf("s1" to "d1", "s2" to "d2"),
            concurrency = 2,
            isCancelled = { false },
            onStep = {},
            timeoutMs = 10_000,
        ) { serial, _, _ ->
            if (serial == "s1") failed(serial) else success(serial)
        }

        assertEquals(2, summary.total)
        assertEquals(1, summary.succeeded)
        assertEquals(1, summary.failed)
        assertTrue(summary.partial, "一台失败一台成功必须是 partial")
    }

    @Test
    fun `取消时尚未开始的任务 SKIPPED`() {
        // s1 一开始就让 isCancelled 返回 true，全部任务应 SKIPPED（无论是否已开始）。
        val events = java.util.Collections.synchronizedList(mutableListOf<DeviceStepResultEvent>())
        val summary = deployer.deployBounded(
            devices = listOf("s1" to "d1", "s2" to "d2"),
            concurrency = 2,
            isCancelled = { true },
            onStep = { events.add(it) },
            timeoutMs = 10_000,
        ) { serial, _, _ -> success(serial) }

        assertEquals(2, summary.total)
        assertEquals(2, summary.skipped)
        assertTrue(summary.allSkipped, "取消场景必须是 allSkipped")
        assertTrue(events.all { it.status == StepStatus.SKIPPED })
    }

    @Test
    fun `超时兜底——install 卡住时超时返回并补 INSTALL_TIMEOUT，不无限等`() {
        val hang = CountDownLatch(1)
        val start = System.currentTimeMillis()

        val summary = deployer.deployBounded(
            devices = listOf("s1" to "d1", "s2" to "d2"),
            concurrency = 2,
            isCancelled = { false },
            onStep = {},
            timeoutMs = 500,
        ) { serial, _, _ ->
            if (serial == "s1") {
                hang.await() // 模拟卡死的 install，永不返回
                success(serial)
            } else {
                success(serial)
            }
        }

        val elapsed = System.currentTimeMillis() - start
        assertTrue(elapsed < 5_000, "超时兜底应快速返回，实际耗时 $elapsed ms（无限等的笨实现会被这条拦住）")
        assertEquals(2, summary.total)
        assertEquals(1, summary.succeeded, "正常完成的 s2 应成功")
        assertEquals(1, summary.failed, "卡死的 s1 应补 INSTALL_TIMEOUT 失败")
        hang.countDown()
    }

    @Test
    fun `反证——install 已报 SUCCEEDED 后 launch 卡住超时：不得再补一条矛盾的 INSTALL`() {
        // QA ⑧真机实锤的缺陷：install 成功后 launch 卡住超时，超时分支只看 deployOne 是否整体
        // 返回，误判「这台设备毫无进展」补发 INSTALL FAILED(INSTALL_TIMEOUT)——与刚报过的
        // INSTALL SUCCEEDED 直接矛盾。笨实现（只凭 results.containsKey）会在这条反证里红。
        val hang = CountDownLatch(1)
        val events = java.util.Collections.synchronizedList(mutableListOf<DeviceStepResultEvent>())

        val summary = deployer.deployBounded(
            devices = listOf("s1" to "d1", "s2" to "d2"),
            concurrency = 2,
            isCancelled = { false },
            onStep = { events.add(it) },
            timeoutMs = 500,
        ) { serial, _, emit ->
            if (serial == "s1") {
                // install 立即成功并报 SUCCEEDED，然后 launch 卡死永不返回。
                emit(DeviceStepResultEvent(serial, DeviceStep.INSTALL, StepStatus.SUCCEEDED, null))
                hang.await()
                success(serial)
            } else {
                emit(DeviceStepResultEvent(serial, DeviceStep.INSTALL, StepStatus.SUCCEEDED, null))
                emit(DeviceStepResultEvent(serial, DeviceStep.LAUNCH, StepStatus.SUCCEEDED, null))
                success(serial)
            }
        }

        val s1Install = events.filter { it.serial == "s1" && it.step == DeviceStep.INSTALL }
        assertEquals(1, s1Install.size, "s1 的 INSTALL 只能报一次，不得补发矛盾的 INSTALL_TIMEOUT")
        assertEquals(StepStatus.SUCCEEDED, s1Install.single().status)

        val s1Launch = events.filter { it.serial == "s1" && it.step == DeviceStep.LAUNCH }
        assertEquals(1, s1Launch.size, "s1 的 launch 未报过终态，超时只补一条 SKIPPED")
        assertEquals(StepStatus.SKIPPED, s1Launch.single().status)

        assertEquals(2, summary.total)
        assertEquals(1, summary.succeeded, "s2 完整成功")
        assertEquals(1, summary.failed, "s1 install 成功但 launch 未完成，整机算 failed 不算 succeeded")
        hang.countDown()
    }

    @Test
    fun `反证——僵尸线程在超时补偿之后才迟到完成：late 结果被丢弃，不覆盖补偿`() {
        // reviewer ⑧复验补的场景（与「僵尸在超时之前完成」对称）：shutdownNow 中断不了 ddmlib
        // 阻塞调用（真机实况），僵尸线程直到超时补偿写完才返回。笨实现（emit 无条件覆盖 +
        // results 普通赋值）会让 late SUCCEEDED 覆盖掉补偿的 INSTALL_TIMEOUT，账本/summary/事件流
        // 三处打架——这条反证锁定 first-write-wins。
        val release = CountDownLatch(1)
        val zombieDone = CountDownLatch(1)
        val events = java.util.Collections.synchronizedList(mutableListOf<DeviceStepResultEvent>())

        val summary = deployer.deployBounded(
            devices = listOf("s1" to "d1", "s2" to "d2"),
            concurrency = 2,
            isCancelled = { false },
            onStep = { events.add(it) },
            timeoutMs = 500,
        ) { serial, _, emit ->
            if (serial == "s1") {
                // 僵尸线程：忽略 shutdownNow 的中断，直到 release 才「迟到完成」。
                while (true) {
                    try {
                        release.await()
                        break
                    } catch (_: InterruptedException) {
                        // 对应真机 ddmlib 阻塞调用不受中断影响，继续等。
                    }
                }
                emit(DeviceStepResultEvent(serial, DeviceStep.INSTALL, StepStatus.SUCCEEDED, null))
                zombieDone.countDown()
                success(serial)
            } else {
                emit(DeviceStepResultEvent(serial, DeviceStep.INSTALL, StepStatus.SUCCEEDED, null))
                emit(DeviceStepResultEvent(serial, DeviceStep.LAUNCH, StepStatus.SUCCEEDED, null))
                success(serial)
            }
        }

        // deployBounded 已返回（超时补偿应已写入 s1）。放行僵尸线程，模拟超时补偿之后的迟到完成。
        release.countDown()
        assertTrue(zombieDone.await(5, java.util.concurrent.TimeUnit.SECONDS), "僵尸线程应被放行并迟到完成")

        val s1Install = events.filter { it.serial == "s1" && it.step == DeviceStep.INSTALL }
        assertEquals(1, s1Install.size, "s1 的 INSTALL 只保留超时补偿的一条，late SUCCEEDED 必须被丢弃")
        assertEquals(StepStatus.FAILED, s1Install.single().status)
        assertEquals(INSTALL_TIMEOUT, s1Install.single().code)

        assertEquals(2, summary.total)
        assertEquals(1, summary.succeeded, "s2 正常成功")
        assertEquals(1, summary.failed, "s1 保持超时补偿的 failed，不被僵尸线程的 late success 覆盖")
    }
}
