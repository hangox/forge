package com.hangox.intellij.forge.run

import com.android.tools.idea.run.AndroidRunConfiguration
import com.hangox.intellij.forge.context.DuplicatePolicy
import com.hangox.intellij.forge.context.ForgeConfigurationOrigin
import com.hangox.intellij.forge.context.ForgeRunOptions
import com.hangox.intellij.forge.context.SourceConfigKind
import com.intellij.execution.ExecutionException
import com.intellij.execution.configurations.RunProfile
import com.intellij.execution.executors.DefaultDebugExecutor
import com.intellij.execution.executors.DefaultRunExecutor
import com.intellij.execution.runners.DefaultProgramRunner
import com.intellij.execution.runners.ExecutionEnvironment
import com.intellij.execution.runners.ExecutionEnvironmentBuilder
import com.intellij.ide.util.PropertiesComponent
import com.intellij.openapi.project.Project
import com.intellij.openapi.vfs.LocalFileSystem

/** 只在已接入 Forge 的项目接管 Android App 的 Run 和 Debug。用户可按工程切回本地。 */
internal object ForgeAndroidRouting {
    private const val ENABLED = "forge.android.useForRunAndDebug"

    fun enabled(project: Project): Boolean = PropertiesComponent.getInstance(project).getBoolean(ENABLED, true)

    fun setEnabled(project: Project, enabled: Boolean) {
        PropertiesComponent.getInstance(project).setValue(ENABLED, enabled, true)
    }

    fun applies(project: Project): Boolean {
        if (project.isDefault || project.isDisposed) return false
        val root = project.basePath ?: return false
        // canRun 会高频执行，只查 VFS，不启动 CLI、不读取工程凭据。
        val config = LocalFileSystem.getInstance().findFileByPath("$root/.forge/config.toml")
        return config != null && !config.isDirectory && enabled(project)
    }
}

/**
 * 仍由原生 Android App 配置负责设备选择、变体和启动模式。仅为这次执行生成内存配置，
 * 不持久化、不切换选中项。原 Before Run 任务由 Forge 解析一次，不能先在本机编一遍。
 */
class ForgeAndroidProgramRunner : DefaultProgramRunner() {
    override fun getRunnerId(): String = "ForgeAndroidRunner"

    override fun canRun(executorId: String, profile: RunProfile): Boolean =
        (executorId == DefaultRunExecutor.EXECUTOR_ID || executorId == DefaultDebugExecutor.EXECUTOR_ID) &&
            profile is AndroidRunConfiguration &&
            profile.type.id == SourceConfigKind.ANDROID_APP.typeId &&
            ForgeAndroidRouting.applies(profile.project)

    override fun execute(environment: ExecutionEnvironment) {
        val original = environment.runProfile
        // 从运行窗口重新执行时，平台也可能交回上次的临时配置。
        if (original is ForgeRunConfiguration) {
            if (!ForgeAndroidRouting.applies(environment.project)) {
                throw ExecutionException("当前工程已停用 Forge，请从 Android App 配置重新运行。")
            }
            return super.execute(environment)
        }
        if (original !is AndroidRunConfiguration || !canRun(environment.executor.id, original)) {
            throw ExecutionException("Forge 工程或运行配置已变化，请重新点击运行。")
        }
        val profile = temporaryProfile(original.project, original.name)
        val builder = ExecutionEnvironmentBuilder(environment)
            .runProfile(profile)
            .executionId(environment.executionId)
        environment.dataContext?.let(builder::dataContext)
        super.execute(builder.build(environment.callback))
    }

    internal fun temporaryProfile(project: Project, sourceName: String): ForgeRunConfiguration {
        val factory = ForgeRunConfigurationType().configurationFactories.single()
        return ForgeRunConfiguration(project, factory, forgeAutoConfigName(sourceName)).apply {
            beforeRunTasks = emptyList()
            state = ForgeRunState(
                options = ForgeRunOptions.androidAppDefaults(ForgeConfigurationOrigin.AUTOMATIC, sourceName)
                    .copy(duplicatePolicy = DuplicatePolicy.QUEUE),
                invalid = false,
            )
        }
    }
}
