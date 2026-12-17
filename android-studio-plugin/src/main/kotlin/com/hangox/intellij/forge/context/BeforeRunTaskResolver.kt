package com.hangox.intellij.forge.context

/**
 * Before-Run 纯解析器（04-Run配置与上下文解析.md §二 + UC-23）。
 *
 * 设计意图：把「源配置的 Before-Run 步骤」递归归约成一条有序的远程 gradle 任务列表，或给出
 * 阻断原因。只依赖 [BeforeRunModel] 里的纯类型，`lookup` 是「按配置名取事实」的注入点——
 * 生产实现由 `AndroidStudio261Adapter` 从 RunManager 提供，单测里用一张 map 就能喂真实样本。
 *
 * 四条行为（04 §二表）：
 * - `Android.Gradle.BeforeRunTask` → 本地构建由远程 assemble 替代，不产生独立任务；
 *   源配置自身的远程任务（[SourceConfigFacts.gradleTasks]）最后并入。
 * - `ExternalSystemBeforeRunTask` → 提取 task 与参数，按原顺序并入。
 * - `RunAnotherConfig` 指向 Gradle 配置 → 递归解析并合并；指向非 Gradle → 阻断。
 * - `Unsupported`（Shell/Make/未知）→ 阻断。
 *
 * 去重规则（UC-23「由上一步产物替代，不重复执行」）：源配置自身的任务名若已由前置步骤
 * （如引用的 Gradle 配置）产出，则不再重复。
 */
class BeforeRunTaskResolver(
    private val lookup: (String) -> SourceConfigFacts?,
) {
    fun resolve(source: SourceConfigFacts): BeforeRunResolution =
        resolveInternal(source, path = listOf(source.name))

    private fun resolveInternal(
        source: SourceConfigFacts,
        path: List<String>,
    ): BeforeRunResolution {
        val tasks = mutableListOf<RemoteTask>()

        for (step in source.beforeRunSteps) {
            when (step) {
                // 源配置自身的本地构建，由远程 assemble 替代——本身不产生远程任务。
                is BeforeRunStep.AndroidGradleBuild -> Unit

                is BeforeRunStep.ExternalSystem -> tasks += RemoteTask(
                    tasks = step.taskNames,
                    args = splitScriptParameters(step.scriptParameters),
                )

                is BeforeRunStep.RunAnotherConfig -> {
                    val ref = lookup(step.configName)
                        ?: return BeforeRunResolution.Blocked(BlockReason.UnknownConfig(step.configName))
                    // 循环检测先于类型判断：UC-23 的循环样本「main → prepare-main → main」里，
                    // main 是 Android App 配置（非 Gradle）——若先判类型会把循环误报成
                    // 「引用非 Gradle 配置」。循环是更强的结构事实，必须先于类型阻断。
                    if (step.configName in path) {
                        return BeforeRunResolution.Blocked(BlockReason.Cycle(path + step.configName))
                    }
                    if (SourceConfigKind.fromTypeId(ref.typeId) != SourceConfigKind.GRADLE) {
                        return BeforeRunResolution.Blocked(
                            BlockReason.NonGradleReference(ref.name, ref.typeId),
                        )
                    }
                    when (val sub = resolveInternal(ref, path + step.configName)) {
                        is BeforeRunResolution.Blocked -> return sub
                        is BeforeRunResolution.Tasks -> tasks += sub.orderedTasks
                    }
                }

                is BeforeRunStep.Unsupported -> return BeforeRunResolution.Blocked(
                    BlockReason.UnsupportedStep(step.providerId, step.description),
                )
            }
        }

        // 源配置自身的远程任务最后并入；已由前置步骤产出的同名任务不重复。
        val alreadyProduced = tasks.flatMap { it.tasks }.toSet()
        val ownTasks = source.gradleTasks.filterNot { it in alreadyProduced }
        if (ownTasks.isNotEmpty()) {
            tasks += RemoteTask(tasks = ownTasks, args = source.gradleArgs)
        }
        return BeforeRunResolution.Tasks(tasks)
    }
}

/**
 * 把 ExternalSystem 的脚本参数串按空白切成 arg 列表（`--rerun-tasks` → `["--rerun-tasks"]`）。
 *
 * ⚠️ 已知限制：不做 shell 引号解析——`-Dfoo="bar baz"` 会被切成 `["-Dfoo=\"bar", "baz\""]`。
 * 四份真实样本的参数都是无空格布尔 flag，没暴露这个问题；等真机出现带值/带引号的参数再换
 * shell-words 风格切分（评审记录 2026-08-31）。
 */
fun splitScriptParameters(scriptParameters: String): List<String> =
    scriptParameters.split(Regex("\\s+")).filter { it.isNotEmpty() }
