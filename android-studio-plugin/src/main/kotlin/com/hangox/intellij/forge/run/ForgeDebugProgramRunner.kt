package com.hangox.intellij.forge.run

import com.hangox.intellij.forge.context.SourceConfigKind
import com.intellij.execution.configurations.RunProfile
import com.intellij.execution.executors.DefaultDebugExecutor
import com.intellij.execution.runners.DefaultProgramRunner

/**
 * 让平台管理 Forge 构建控制台、Stop 与 Rerun。直接调用 state.execute 会丢掉 ExecutionResult，
 * IDE 无法追踪构建进程。安装后由 Android Studio 另建真正的 XDebug 会话。
 */
class ForgeDebugProgramRunner : DefaultProgramRunner() {
    override fun getRunnerId(): String = "ForgeDebugRunner"

    override fun canRun(executorId: String, profile: RunProfile): Boolean {
        if (executorId != DefaultDebugExecutor.EXECUTOR_ID) return false
        val config = profile as? ForgeRunConfiguration ?: return false
        return config.resolveSourceKindFor(config.sourceRef()) == SourceConfigKind.ANDROID_APP
    }
}
