package com.hangox.intellij.forge.context

/**
 * Before-Run 解析的纯模型（04-Run配置与上下文解析.md §二）。
 *
 * 这些类型是 AS 内部 `BeforeRunTask` 到纯解析器之间的隔离层（ADR-01：内部 API 全部收口到
 * `AndroidStudio261Adapter`）。解析器只认这里的纯类型，因此可以在普通 JVM 单测里用
 * 「真实样本」表（main / main-fix-databinding / acme-fix-databinding / DemoSdkRelease打包）
 * 逐字验证，不必起 AS。
 */

/**
 * 一个前置步骤（由适配层从真实 `BeforeRunTask` 按具体类型/ProviderId 归约而来）。
 *
 * 四种归属恰好对应 04 §二表的四行行为；`UnsupportedStep` 兜住 Shell/Make/未知 Provider。
 */
sealed interface BeforeRunStep {
    /** 原始 ProviderId，仅用于诊断信息，不参与解析逻辑。 */
    val providerId: String

    /** Android.Gradle.BeforeRunTask —— 由远程 assemble 替代，不在本地重复执行。 */
    data class AndroidGradleBuild(override val providerId: String) : BeforeRunStep

    /** ExternalSystemBeforeRunTask —— 提取 task 和参数，按原顺序并入远程命令。 */
    data class ExternalSystem(
        override val providerId: String,
        val taskNames: List<String>,
        /** 原始参数串（如 `--rerun-tasks`），解析时按空白切分。 */
        val scriptParameters: String,
    ) : BeforeRunStep

    /** RunConfigurationBeforeRunProvider —— 运行另一个配置，递归解析。 */
    data class RunAnotherConfig(
        override val providerId: String,
        val configName: String,
    ) : BeforeRunStep

    /** Shell / Make / 未知 Provider —— 阻断，不静默忽略。 */
    data class Unsupported(
        override val providerId: String,
        val description: String,
    ) : BeforeRunStep
}

/**
 * 源 Run Configuration 归约后的纯事实（由适配层产出）。`gradleTasks`/`gradleArgs` 是源配置
 * 自身的远程任务：Android App = 它的 assemble 任务；Gradle 配置 = 它配置的 task 列表。
 */
data class SourceConfigFacts(
    val name: String,
    val typeId: String,
    val gradleTasks: List<String>,
    val gradleArgs: List<String>,
    val beforeRunSteps: List<BeforeRunStep>,
)

/** 解析出的一段远程 gradle 任务（tasks 与 args 是分列保存的，不拼字符串）。 */
data class RemoteTask(
    val tasks: List<String>,
    val args: List<String>,
)

sealed interface BeforeRunResolution {
    /** 有序的远程任务（顺序即远程命令中的执行顺序）。 */
    data class Tasks(val orderedTasks: List<RemoteTask>) : BeforeRunResolution

    data class Blocked(val reason: BlockReason) : BeforeRunResolution
}

sealed interface BlockReason {
    /** Before-Run 配置循环（如 main → prepare-main → main）。 */
    data class Cycle(val path: List<String>) : BlockReason

    /** Shell / Make / 未知 Provider，必须阻断。 */
    data class UnsupportedStep(val providerId: String, val description: String) : BlockReason

    /** 引用的配置不是 Gradle 配置，必须阻断。 */
    data class NonGradleReference(val configName: String, val configTypeId: String) : BlockReason

    /** 引用的配置不存在（已删除或无法唯一定位）。 */
    data class UnknownConfig(val configName: String) : BlockReason
}
