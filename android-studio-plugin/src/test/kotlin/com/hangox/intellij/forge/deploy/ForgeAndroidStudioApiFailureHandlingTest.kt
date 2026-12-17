package com.hangox.intellij.forge.deploy

import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFailsWith
import kotlin.test.assertSame

/**
 * [withAndroidStudioApiFailureHandling] 的收口行为——本插件跨版本调用 AS 平台 API 时唯一的失败出口，
 * 有两个调用方：[ForgeDeviceTargetResolver.resolveSelectedTargets]（反射调用 selector API）和
 * `ForgeRunProfileState.resolveOnlineDeployment`（直接静态引用 `ActivityLaunchOptionState` 等类型
 * 解析启动状态）。两者失败形态不同（反射多半是 [Exception]，静态引用多半是 [LinkageError]），
 * 但收口到同一套机制、同一条契约。
 *
 * 不依赖真实 `Project`/AS SDK：用合成的抛异常 lambda 直接驱动这个纯函数，
 * 覆盖两类调用方各自最典型的失败——反射常见的 [Exception]，静态引用常见的 [LinkageError]族
 * （`NoClassDefFoundError` / `ExceptionInInitializerError` / `NoSuchMethodError`）——
 * 都必须收口成同一条可见的 [IllegalStateException]；同时反证 [OutOfMemoryError] 这类无关的 [Error]
 * 绝不能被一起吞掉伪装成「版本不兼容」。
 */
class ForgeAndroidStudioApiFailureHandlingTest {

    private val diagnosticMessage = "当前 Android Studio 的某个平台 API 与本插件不兼容（测试用消息）"

    @Test
    fun `NoClassDefFoundError 被收口成可见的 IllegalStateException`() {
        val linkageError = NoClassDefFoundError("跨版本 ABI 缺失：DevicesSelectedService")

        val thrown = assertFailsWith<IllegalStateException> {
            withAndroidStudioApiFailureHandling(diagnosticMessage) {
                throw linkageError
            }
        }

        assertEquals(diagnosticMessage, thrown.message)
        assertSame(linkageError, thrown.cause, "cause 链必须保留原始 LinkageError，供排错时看到真实根因")
    }

    @Test
    fun `ExceptionInInitializerError（LinkageError 子类）同样被收口`() {
        // Class.forName 默认会初始化目标类；跨版本场景下目标类的 static/companion 初始化失败时，
        // JVM 抛的正是这个 LinkageError 子类，而不是顶层的 NoClassDefFoundError。
        val linkageError = ExceptionInInitializerError(RuntimeException("static 初始化失败"))

        val thrown = assertFailsWith<IllegalStateException> {
            withAndroidStudioApiFailureHandling(diagnosticMessage) {
                throw linkageError
            }
        }

        assertEquals(diagnosticMessage, thrown.message)
        assertSame(linkageError, thrown.cause)
    }

    @Test
    fun `NoSuchMethodError（静态引用跨版本方法缺失，LinkageError 子类）同样被收口`() {
        // 对应 resolveOnlineLaunch() 那条路径：直接静态引用 ActivityLaunchOptionState 等类型时，
        // 跨版本方法签名缺失/变化在 JVM 里抛的正是这个 LinkageError 子类，不是 NoClassDefFoundError。
        val linkageError = NoSuchMethodError(
            "com.android.tools.idea.run.activity.launch.ActivityLaunchOptionState.getQualifiedActivityName",
        )

        val thrown = assertFailsWith<IllegalStateException> {
            withAndroidStudioApiFailureHandling(diagnosticMessage) {
                throw linkageError
            }
        }

        assertEquals(diagnosticMessage, thrown.message)
        assertSame(linkageError, thrown.cause)
    }

    @Test
    fun `普通反射 Exception 保持既有收口行为`() {
        val reflectionFailure = NoSuchMethodException("getSelectedTargets")

        val thrown = assertFailsWith<IllegalStateException> {
            withAndroidStudioApiFailureHandling(diagnosticMessage) {
                throw reflectionFailure
            }
        }

        assertEquals(diagnosticMessage, thrown.message)
        assertSame(reflectionFailure, thrown.cause)
    }

    /**
     * 反例（自查用）：如果实现偷懒写成 `catch (error: Throwable)`，这条测试会失败——
     * OutOfMemoryError 会被同样包装成 IllegalStateException(diagnosticMessage, error)，
     * 而不是原样穿透。只捕 [Exception] + [LinkageError] 两支，不能替换成一个 `Throwable` 分支。
     */
    @Test
    fun `OutOfMemoryError 不能被伪装成版本不兼容——必须原样穿透`() {
        val oom = OutOfMemoryError("模拟 OOM")

        val thrown = assertFailsWith<OutOfMemoryError> {
            withAndroidStudioApiFailureHandling(diagnosticMessage) {
                throw oom
            }
        }

        assertSame(oom, thrown, "OutOfMemoryError 必须是原始实例本身逃逸，不能被收口成 IllegalStateException")
    }

    @Test
    fun `无异常时正常返回 block 结果`() {
        val result = withAndroidStudioApiFailureHandling(diagnosticMessage) { 42 }
        assertEquals(42, result)
    }
}
