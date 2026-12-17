package com.hangox.intellij.forge.run

import com.hangox.intellij.forge.ForgeProjectService
import com.hangox.intellij.forge.context.DuplicatePolicy
import com.hangox.intellij.forge.context.ForgeConfigurationOrigin
import com.hangox.intellij.forge.context.ForgeRunOptions
import com.hangox.intellij.forge.context.SourceConfigKind
import com.intellij.execution.ExecutionException
import com.intellij.execution.configurations.RuntimeConfigurationException
import com.intellij.execution.executors.DefaultRunExecutor
import com.intellij.execution.runners.ExecutionEnvironmentBuilder
import com.hangox.intellij.forge.withPlatformFixture
import java.io.File
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFailsWith
import kotlin.test.assertNull
import kotlin.test.assertTrue

class ForgeRunPreSubmitGuardPlatformTest {

    @Test
    fun `invalid HardBlock 发生在 beginExecution 之前`() = withPlatformFixture {
        val type = ForgeRunConfigurationType()
        val configuration = ForgeRunConfiguration(project, type.configurationFactories.single(), "Forge • app")
        configuration.state = ForgeRunState(
            options = ForgeRunOptions(
                origin = ForgeConfigurationOrigin.AUTOMATIC,
                sourceTypeId = SourceConfigKind.ANDROID_APP.typeId,
                sourceName = "old-app",
                duplicatePolicy = DuplicatePolicy.REPLACE,
                waitTimeoutSeconds = ForgeRunOptions.DEFAULT_WAIT_TIMEOUT_SECONDS,
                pullArtifacts = true,
                installApk = true,
                launchApp = true,
                autoBootSelectedAvds = true,
                artifactSelector = null,
                installParallelism = ForgeRunOptions.DEFAULT_INSTALL_PARALLELISM,
            ),
            invalid = true,
            invalidReason = InvalidateReason.SOURCE_AMBIGUOUS,
        )

        val configError = assertFailsWith<RuntimeConfigurationException> {
            configuration.checkConfiguration()
        }
        assertTrue(configError.message.orEmpty().contains("自动配置已失效"), configError.message)

        val projectService = project.getService(ForgeProjectService::class.java)
        val before = projectService.snapshot()
        val executor = DefaultRunExecutor.getRunExecutorInstance()
        val environment = ExecutionEnvironmentBuilder.create(project, executor, configuration).build()
        val profileState = ForgeRunProfileState(configuration, executor, environment)

        val error = assertFailsWith<ExecutionException> {
            profileState.execute(executor, ForgeDebugProgramRunner())
        }
        assertTrue(error.message.orEmpty().contains("自动配置已失效"), error.message)
        assertTrue(error.message.orEmpty().contains("避免构建旧目标"), error.message)
        assertEquals(before, projectService.snapshot(), "invalid 必须在 beginExecution 前阻断，不能创建 reducer session")
        assertNull(projectService.snapshot().session)
    }

    @Test
    fun `空任务 guard 必须位于 CLI resolve 与 beginExecution 之前`() {
        val pluginDir = locatePluginDir()
        val source = File(pluginDir, "src/main/kotlin/com/hangox/intellij/forge/run/ForgeRunProfileState.kt").readText()
        val guard = source.indexOf("forgeMissingGradleTasksReason(orderedTasks)")
        val cliResolve = source.indexOf("ForgeCliSettingsService::class.java")
        val beginExecution = source.indexOf("projectService.beginExecution(")
        println("PRE_SUBMIT ORDER: emptyTaskGuard=$guard cliResolve=$cliResolve beginExecution=$beginExecution")
        assertTrue(guard >= 0, "RunProfile 缺 empty-task guard")
        assertTrue(guard < cliResolve, "empty-task guard 必须早于 CLI resolve")
        assertTrue(guard < beginExecution, "empty-task guard 必须早于 beginExecution")
    }

    private fun locatePluginDir(): File {
        var current: File? = File(".").absoluteFile
        while (current != null) {
            if (File(current, "src/main/kotlin/com/hangox/intellij/forge/run/ForgeRunProfileState.kt").isFile) {
                return current
            }
            current = current.parentFile
        }
        error("找不到 android-studio-plugin 根目录")
    }
}
