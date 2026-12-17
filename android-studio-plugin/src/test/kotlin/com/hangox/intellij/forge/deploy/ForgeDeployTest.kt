package com.hangox.intellij.forge.deploy

import com.android.ddmlib.IDevice
import com.android.ddmlib.IShellOutputReceiver
import com.hangox.intellij.forge.context.androidComponentName
import com.hangox.intellij.forge.model.StepStatus
import java.lang.reflect.Proxy
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertFailsWith
import kotlin.test.assertNull
import kotlin.test.assertTrue

/**
 * T13 局部失败汇总 + 错误码映射的正反对照（06-多设备与AVD.md）。
 *
 * 重点：2/3 install 成功 → partial（供 reducer 判 PARTIAL_FAILURE、禁 BUILD_FAILED）；
 * 取消场景全 SKIPPED 单独成桶、不落入 allFailed/partial；未知安装文本不误分类成确定性拒绝。
 */
class ForgeDeploySummaryTest {

    private fun result(serial: String, install: StepStatus, launch: StepStatus) = DeviceDeployResult(
        serial = serial,
        install = install,
        installErrorCode = if (install == StepStatus.FAILED) "INSTALL_UNKNOWN" else null,
        launch = launch,
        launchErrorCode = if (launch == StepStatus.FAILED) "LAUNCH_FAILED" else null,
    )

    @Test
    fun `2-3 安装成功 → partial，不是全部成功`() {
        val summary = summarizeDeploy(
            listOf(
                result("s1", StepStatus.SUCCEEDED, StepStatus.SUCCEEDED),
                result("s2", StepStatus.SUCCEEDED, StepStatus.SUCCEEDED),
                result("s3", StepStatus.FAILED, StepStatus.SKIPPED),
            ),
        )
        assertEquals(3, summary.total)
        assertEquals(2, summary.succeeded)
        assertEquals(1, summary.failed)
        assertEquals(0, summary.skipped)
        assertTrue(summary.partial, "2/3 成功必须是 partial（局部失败），供 reducer 判 PARTIAL_FAILURE")
        assertFalse(summary.allSucceeded)
        assertFalse(summary.allFailed)
    }

    @Test
    fun `全部成功 → allSucceeded`() {
        val summary = summarizeDeploy(
            listOf(
                result("s1", StepStatus.SUCCEEDED, StepStatus.SUCCEEDED),
                result("s2", StepStatus.SUCCEEDED, StepStatus.SUCCEEDED),
            ),
        )
        assertTrue(summary.allSucceeded)
        assertFalse(summary.partial)
        assertEquals(0, summary.skipped)
    }

    @Test
    fun `一台失败不阻塞其它设备——succeeded 照常累计`() {
        val summary = summarizeDeploy(
            listOf(
                result("s1", StepStatus.SUCCEEDED, StepStatus.SUCCEEDED),
                result("s2", StepStatus.FAILED, StepStatus.SKIPPED),
                result("s3", StepStatus.SUCCEEDED, StepStatus.SUCCEEDED),
            ),
        )
        assertEquals(2, summary.succeeded)
        assertEquals(1, summary.failed)
        assertEquals(0, summary.skipped)
    }

    @Test
    fun `全部失败 → allFailed`() {
        val summary = summarizeDeploy(
            listOf(
                result("s1", StepStatus.FAILED, StepStatus.SKIPPED),
                result("s2", StepStatus.FAILED, StepStatus.SKIPPED),
            ),
        )
        assertTrue(summary.allFailed)
        assertFalse(summary.partial)
    }

    @Test
    fun `取消场景全 SKIPPED 不算 failed`() {
        val summary = summarizeDeploy(
            listOf(
                result("s1", StepStatus.SKIPPED, StepStatus.SKIPPED),
                result("s2", StepStatus.SKIPPED, StepStatus.SKIPPED),
                result("s3", StepStatus.SKIPPED, StepStatus.SKIPPED),
            ),
        )
        assertEquals(3, summary.skipped)
        assertEquals(0, summary.failed)
        assertTrue(summary.allSkipped, "全跳过必须是 allSkipped，而不是 allFailed")
        assertFalse(summary.allFailed, "取消场景不得算全部失败")
        assertFalse(summary.partial, "全跳过不是局部失败")
    }

    @Test
    fun `部分成功部分跳过 → skipped 单独成桶，不落入 failed`() {
        val summary = summarizeDeploy(
            listOf(
                result("s1", StepStatus.SUCCEEDED, StepStatus.SUCCEEDED),
                result("s2", StepStatus.SKIPPED, StepStatus.SKIPPED),
            ),
        )
        assertEquals(1, summary.succeeded)
        assertEquals(0, summary.failed)
        assertEquals(1, summary.skipped)
        assertFalse(summary.partial, "有成功有跳过但无失败，不是 partial")
    }
}

class ForgeInstallErrorTest {

    @Test
    fun `install exit 0 → 无错误码`() {
        assertNull(installErrorCode(0, ""))
    }

    @Test
    fun `install 已知 INSTALL_FAILED_ 前缀 → INSTALL_REJECTED`() {
        assertEquals(INSTALL_REJECTED, installErrorCode(1, "Failure [INSTALL_FAILED_VERSION_DOWNGRADE]"))
    }

    @Test
    fun `install 未知失败文本 → INSTALL_UNKNOWN，不误分类成确定性拒绝`() {
        assertEquals(INSTALL_UNKNOWN, installErrorCode(1, "some weird localized error 安装失败"))
    }

    @Test
    fun `install 非 0 但空 stderr → INSTALL_UNKNOWN`() {
        assertEquals(INSTALL_UNKNOWN, installErrorCode(1, ""))
    }

    @Test
    fun `launch exit 0 → 无错误码，非 0 → LAUNCH_FAILED`() {
        assertNull(launchErrorCode(0))
        assertEquals(LAUNCH_FAILED, launchErrorCode(1))
    }
}

/**
 * T13 MAJOR「launch 假成功」修复的正反对照（10 篇 3.2 反证）：
 * 反证——只扫 Starting 不看 Error 的笨实现，会在 Activity 不存在的真实 am 输出上照样报成功；
 * 空/截断输出不得误判成功（双侧扫描）。
 */
class ForgeLaunchCommandTest {

    @Test
    fun `applicationId 与 Activity 类包不同时仍用真实 applicationId 组 component`() {
        assertEquals(
            "com.example.app.debug/com.example.app.MainActivity",
            androidComponentName(
                applicationId = "com.example.app.debug",
                activityFqcn = "com.example.app.MainActivity",
            ),
        )
    }

    @Test
    fun `ForgeAppLauncher 实际发送含斜杠的 real package-FQCN 命令`() {
        var capturedCommand: String? = null
        val device = Proxy.newProxyInstance(
            IDevice::class.java.classLoader,
            arrayOf(IDevice::class.java),
        ) { proxy, method, args ->
            when (method.name) {
                "executeShellCommand" -> {
                    capturedCommand = args!![0] as String
                    val receiver = args[1] as IShellOutputReceiver
                    val output = "Starting: Intent { cmp=com.example.app.debug/com.example.app.MainActivity }"
                        .toByteArray()
                    receiver.addOutput(output, 0, output.size)
                    receiver.flush()
                    null
                }
                "hashCode" -> System.identityHashCode(proxy)
                "equals" -> proxy === args?.firstOrNull()
                "toString" -> "LaunchCommandDevice"
                else -> primitiveDefault(method.returnType)
            }
        } as IDevice
        val component = androidComponentName(
            applicationId = "com.example.app.debug",
            activityFqcn = "com.example.app.MainActivity",
        )

        val result = ForgeAppLauncher().launch(device, component)

        assertTrue(result.success)
        assertEquals(
            "am start -n com.example.app.debug/com.example.app.MainActivity",
            capturedCommand,
        )
    }

    @Test
    fun `Debug 强制新进程等待调试，Run 普通启动，Activity 中的美元符号不可展开`() {
        val component = "com.example.app/com.example.app.Main\$Inner"
        assertEquals("am start -S -D -n com.example.app/com.example.app.Main\\\$Inner", amStartCommand(component, true))
        assertEquals("am start -n com.example.app/com.example.app.Main\\\$Inner", amStartCommand(component, false))
        assertFailsWith<IllegalArgumentException> { amStartCommand("com.example.app/.Activity extra", true) }
        assertFailsWith<IllegalArgumentException> { amStartCommand("com.example.app/.One/.Two") }
    }

    @Test
    fun `纯 Activity FQCN 不能直接作为 am start component`() {
        assertFailsWith<IllegalArgumentException> {
            amStartCommand("com.example.app.MainActivity")
        }
    }

    private fun primitiveDefault(type: Class<*>): Any? = when (type) {
        java.lang.Boolean.TYPE -> false
        java.lang.Byte.TYPE -> 0.toByte()
        java.lang.Short.TYPE -> 0.toShort()
        java.lang.Integer.TYPE -> 0
        java.lang.Long.TYPE -> 0L
        java.lang.Float.TYPE -> 0f
        java.lang.Double.TYPE -> 0.0
        java.lang.Character.TYPE -> '\u0000'
        else -> null
    }
}

class ForgeAmStartParseTest {

    @Test
    fun `反证——Activity 不存在时 Error 前缀必须判 FAILED，不许报成功`() {
        // am 的真实失败输出：先打 Starting（Intent 构造成功）、再打 Error 两行（应用层启动失败）。
        // 若解析只看 Starting 不看 Error，这里会被误判 success——这条测试就是防回归到「永远成功」。
        val result = parseAmStartOutput(
            "Starting: Intent { act=android.intent.action.MAIN cat=[android.intent.category.LAUNCHER] cmp=com.foo/.MainActivity }\n" +
                "Error type 3\n" +
                "Error: Activity class {com.foo/.MainActivity} does not exist.",
        )
        assertFalse(result.success, "Error 前缀必须判 FAILED，不得报成功")
        assertTrue(result.errorText!!.startsWith("Error:"), "失败文本应保留 Error: 那行")
    }

    @Test
    fun `扫到 Starting 且无 Error → SUCCEEDED`() {
        val result = parseAmStartOutput("Starting: Intent { act=android.intent.action.MAIN cmp=com.foo/.MainActivity }")
        assertTrue(result.success)
        assertNull(result.errorText)
    }

    @Test
    fun `空输出 → FAILED，不得误判成功`() {
        assertFalse(parseAmStartOutput("").success, "空输出必须失败（双侧扫描，防空输出误判）")
    }

    @Test
    fun `被截断输出（无 Starting 无 Error）→ FAILED`() {
        assertFalse(parseAmStartOutput("partial garbage without confirmation").success, "无确认行必须失败")
    }

    @Test
    fun `⑩ App 已在前台——Warning brought to the front 判 SUCCEEDED 不误报失败`() {
        // am 对「已在运行/已在前台」的 app 打 `Warning: Activity not started`（如「its current task has
        // been brought to the front」/「delivered to currently running top-most instance」），不打
        // Starting: Intent {——启动意图已满足，不得判 FAILED（安全方向的假阴性）。
        val result = parseAmStartOutput(
            "Warning: Activity not started, its current task has been brought to the front",
        )
        assertTrue(result.success, "App 已在前台应判 SUCCEEDED")
        assertNull(result.errorText)
    }

    @Test
    fun `⑩ 已运行变体——delivered to running instance 也判 SUCCEEDED`() {
        val result = parseAmStartOutput(
            "Warning: Activity not started, intent has been delivered to currently running top-most instance.",
        )
        assertTrue(result.success)
    }
}
