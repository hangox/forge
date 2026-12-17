package com.hangox.intellij.forge.context

import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertTrue

/**
 * 04 §二「真实样本」表 + UC-23 组合配置的解析正反对照（G3：上下文与命令规划反证）。
 *
 * 每个真实样本都同时验证「必须得到」的任务序列；循环 / 未知 Provider / 非 Gradle 引用 /
 * 不存在的配置四类阻断各配反证（阻断原因精确到字段，不是笼统失败）。
 */
class BeforeRunTaskResolverTest {

    // ── 真实样本表（04 §二）的纯事实 fixture ──

    private fun mainConfig() = SourceConfigFacts(
        name = "main",
        typeId = SourceConfigKind.ANDROID_APP.typeId,
        gradleTasks = listOf(":main:assembleCommonDebug"),
        gradleArgs = emptyList(),
        beforeRunSteps = listOf(
            BeforeRunStep.AndroidGradleBuild(providerId = "Android.Gradle.BeforeRunTask"),
        ),
    )

    private fun acmeFixDatabinding() = SourceConfigFacts(
        name = "acme-fix-databinding",
        typeId = SourceConfigKind.GRADLE.typeId,
        gradleTasks = listOf(":main:assembleCommonDebug"),
        gradleArgs = listOf("--rerun-tasks"),
        beforeRunSteps = emptyList(),
    )

    private fun ccsdkRelease() = SourceConfigFacts(
        name = "DemoSdkRelease打包",
        typeId = SourceConfigKind.GRADLE.typeId,
        gradleTasks = listOf(":plugin-ccsdk:packageReleasePlugin"),
        gradleArgs = emptyList(),
        beforeRunSteps = listOf(
            BeforeRunStep.ExternalSystem(
                providerId = "ExternalSystemBeforeRunTask",
                taskNames = listOf(":plugin-ccsdk:clean"),
                scriptParameters = "",
            ),
        ),
    )

    private fun lookup(vararg configs: SourceConfigFacts): (String) -> SourceConfigFacts? {
        val map = configs.associateBy { it.name }
        return { name -> map[name] }
    }

    private fun resolve(source: SourceConfigFacts, vararg others: SourceConfigFacts): BeforeRunResolution =
        BeforeRunTaskResolver(lookup(source, *others)).resolve(source)

    private fun tasks(source: SourceConfigFacts, vararg others: SourceConfigFacts): List<RemoteTask> {
        val resolution = resolve(source, *others)
        return (resolution as BeforeRunResolution.Tasks).orderedTasks
    }

    private fun blockReason(source: SourceConfigFacts, vararg others: SourceConfigFacts): BlockReason {
        val resolution = resolve(source, *others)
        return (resolution as BeforeRunResolution.Blocked).reason
    }

    // ── 真实样本：main（Android App + assemble） ──

    @Test
    fun `main → 自身 assemble，AndroidGradleBuild 不产生独立任务`() {
        val ordered = tasks(mainConfig())
        assertEquals(
            listOf(RemoteTask(tasks = listOf(":main:assembleCommonDebug"), args = emptyList())),
            ordered,
        )
    }

    // ── 真实样本：acme-fix-databinding（Gradle 配置 + --rerun-tasks） ──

    @Test
    fun `acme-fix-databinding → 任务与参数原样并入`() {
        val ordered = tasks(acmeFixDatabinding())
        assertEquals(
            listOf(RemoteTask(tasks = listOf(":main:assembleCommonDebug"), args = listOf("--rerun-tasks"))),
            ordered,
        )
    }

    // ── 真实样本：DemoSdkRelease打包（clean → packageReleasePlugin） ──

    @Test
    fun `DemoSdkRelease打包 → 前置 clean 先于自身 packageReleasePlugin`() {
        val ordered = tasks(ccsdkRelease())
        assertEquals(
            listOf(
                RemoteTask(tasks = listOf(":plugin-ccsdk:clean"), args = emptyList()),
                RemoteTask(tasks = listOf(":plugin-ccsdk:packageReleasePlugin"), args = emptyList()),
            ),
            ordered,
        )
    }

    // ── 真实样本：main-fix-databinding（解析“运行另一个配置”前置项） ──

    @Test
    fun `main-fix-databinding → 递归并入引用的 Gradle 配置，自身 assemble 不重复`() {
        val source = SourceConfigFacts(
            name = "main-fix-databinding",
            typeId = SourceConfigKind.ANDROID_APP.typeId,
            gradleTasks = listOf(":main:assembleCommonDebug"),
            gradleArgs = emptyList(),
            beforeRunSteps = listOf(
                BeforeRunStep.RunAnotherConfig(
                    providerId = "RunConfigurationTask",
                    configName = "acme-fix-databinding",
                ),
                BeforeRunStep.AndroidGradleBuild(providerId = "Android.Gradle.BeforeRunTask"),
            ),
        )
        val ordered = tasks(source, acmeFixDatabinding())
        assertEquals(
            listOf(RemoteTask(tasks = listOf(":main:assembleCommonDebug"), args = listOf("--rerun-tasks"))),
            ordered,
        )
    }

    // ── 循环检测（UC-23 循环样本） ──

    @Test
    fun `main → prepare-main → main 循环被阻断，路径完整`() {
        val main = SourceConfigFacts(
            name = "main",
            typeId = SourceConfigKind.ANDROID_APP.typeId,
            gradleTasks = listOf(":main:assembleCommonDebug"),
            gradleArgs = emptyList(),
            beforeRunSteps = listOf(
                BeforeRunStep.RunAnotherConfig(providerId = "RunConfigurationTask", configName = "prepare-main"),
            ),
        )
        val prepareMain = SourceConfigFacts(
            name = "prepare-main",
            typeId = SourceConfigKind.GRADLE.typeId,
            gradleTasks = listOf(":main:prepareCommonDebug"),
            gradleArgs = emptyList(),
            beforeRunSteps = listOf(
                BeforeRunStep.RunAnotherConfig(providerId = "RunConfigurationTask", configName = "main"),
            ),
        )
        val reason = blockReason(main, prepareMain)
        val cycle = reason as BlockReason.Cycle
        assertEquals(listOf("main", "prepare-main", "main"), cycle.path)
    }

    @Test
    fun `自引用循环被阻断`() {
        val self = SourceConfigFacts(
            name = "loop",
            typeId = SourceConfigKind.GRADLE.typeId,
            gradleTasks = listOf(":main:tasks"),
            gradleArgs = emptyList(),
            beforeRunSteps = listOf(
                BeforeRunStep.RunAnotherConfig(providerId = "RunConfigurationTask", configName = "loop"),
            ),
        )
        assertTrue(blockReason(self) is BlockReason.Cycle)
    }

    // ── 阻断：Shell / Make / 未知 Provider ──

    @Test
    fun `Shell 前置步骤被阻断，不静默忽略`() {
        val source = SourceConfigFacts(
            name = "with-shell",
            typeId = SourceConfigKind.ANDROID_APP.typeId,
            gradleTasks = listOf(":main:assembleCommonDebug"),
            gradleArgs = emptyList(),
            beforeRunSteps = listOf(
                BeforeRunStep.Unsupported(providerId = "ShellScriptBeforeRunTask", description = "Shell Script"),
            ),
        )
        val reason = blockReason(source) as BlockReason.UnsupportedStep
        assertEquals("ShellScriptBeforeRunTask", reason.providerId)
    }

    @Test
    fun `未知 Provider 被阻断`() {
        val source = SourceConfigFacts(
            name = "unknown-step",
            typeId = SourceConfigKind.ANDROID_APP.typeId,
            gradleTasks = listOf(":main:assembleCommonDebug"),
            gradleArgs = emptyList(),
            beforeRunSteps = listOf(
                BeforeRunStep.Unsupported(providerId = "SomeFutureProvider", description = "未来的插件"),
            ),
        )
        assertTrue(blockReason(source) is BlockReason.UnsupportedStep)
    }

    // ── 阻断：RunAnotherConfig 指向非 Gradle 配置 / 不存在的配置 ──

    @Test
    fun `引用非 Gradle 配置被阻断并报告被引用配置名和类型`() {
        val source = SourceConfigFacts(
            name = "refs-app",
            typeId = SourceConfigKind.ANDROID_APP.typeId,
            gradleTasks = listOf(":main:assembleCommonDebug"),
            gradleArgs = emptyList(),
            beforeRunSteps = listOf(
                BeforeRunStep.RunAnotherConfig(providerId = "RunConfigurationTask", configName = "other-app"),
            ),
        )
        val other = SourceConfigFacts(
            name = "other-app",
            typeId = SourceConfigKind.ANDROID_APP.typeId,
            gradleTasks = listOf(":main:assembleCommonDebug"),
            gradleArgs = emptyList(),
            beforeRunSteps = emptyList(),
        )
        val reason = blockReason(source, other) as BlockReason.NonGradleReference
        assertEquals("other-app", reason.configName)
        assertEquals(SourceConfigKind.ANDROID_APP.typeId, reason.configTypeId)
    }

    @Test
    fun `引用不存在的配置被阻断`() {
        val source = SourceConfigFacts(
            name = "refs-missing",
            typeId = SourceConfigKind.ANDROID_APP.typeId,
            gradleTasks = listOf(":main:assembleCommonDebug"),
            gradleArgs = emptyList(),
            beforeRunSteps = listOf(
                BeforeRunStep.RunAnotherConfig(providerId = "RunConfigurationTask", configName = "deleted-config"),
            ),
        )
        val reason = blockReason(source) as BlockReason.UnknownConfig
        assertEquals("deleted-config", reason.configName)
    }

    // ── ExternalSystem 参数按空白切分 ──

    @Test
    fun `ExternalSystem 的 scriptParameters 按空白切分为多个 arg`() {
        val source = SourceConfigFacts(
            name = "multi-arg",
            typeId = SourceConfigKind.GRADLE.typeId,
            gradleTasks = listOf(":main:assembleCommonDebug"),
            gradleArgs = emptyList(),
            beforeRunSteps = listOf(
                BeforeRunStep.ExternalSystem(
                    providerId = "ExternalSystemBeforeRunTask",
                    taskNames = listOf(":main:lint"),
                    scriptParameters = "--rerun-tasks  --offline",
                ),
            ),
        )
        val ordered = tasks(source)
        assertEquals(
            listOf(
                RemoteTask(tasks = listOf(":main:lint"), args = listOf("--rerun-tasks", "--offline")),
                RemoteTask(tasks = listOf(":main:assembleCommonDebug"), args = emptyList()),
            ),
            ordered,
        )
    }
}
