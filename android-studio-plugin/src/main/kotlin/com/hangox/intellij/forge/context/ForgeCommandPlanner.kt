package com.hangox.intellij.forge.context

import java.nio.file.Path

/**
 * forge CLI 命令规划器（04-Run配置与上下文解析.md §三）。
 *
 * 两条硬约束（都有单测钉住）：
 * 1. **argv 数组，不拼 shell 字符串**——进程启动用参数数组，防注入、防引号歧义。
 * 2. **forge 自身 flag 全在第一个远端命令 token（`./gradlew`）之前**——forge 的 run 走
 *    clap trailing_var_arg，`./gradlew` 之后的任何 `--flag` 都会被静默当作 Gradle 参数，
 *    这是 04 §三明确禁止的构造。
 *
 * cwd = 工程根（由调用方解析后传入），不是当前编辑器文件目录或 IDE 启动目录——workspaceTag、
 * `.forge/config.toml`、state、outputs 都依赖这个前提。
 */
data class CommandPlan(
    val argv: List<String>,
    val cwd: Path,
)

class ForgeCommandPlanner(
    /** 已完成来源解析与 capability 握手的绝对路径；无默认值，漏接线必须在编译期失败。 */
    private val forgeExecutable: Path,
) {
    fun plan(
        projectRoot: Path,
        options: ForgeRunOptions,
        orderedTasks: List<RemoteTask>,
    ): CommandPlan {
        val argv = mutableListOf<String>()
        argv += forgeExecutable.toString()

        // ① 机器可读输出（run 主路径固定 NDJSON，见 05 §二命令面）。
        argv += "--output"
        argv += "ndjson"

        // ② 重复策略：REPLACE 传 --replace；QUEUE 走 CLI 默认（等待前序构建）。
        if (options.duplicatePolicy == DuplicatePolicy.REPLACE) {
            argv += "--replace"
        }

        // ③ pull=false 时显式 --no-pull（CLI 默认会 pull）。
        if (!options.pullArtifacts) {
            argv += "--no-pull"
        }

        // ④ 产物 glob（可空：空则用工程 [run].artifacts）。
        options.artifactSelector?.let { selector ->
            argv += "--artifact"
            argv += selector
        }

        // ⑤ 排队等待上限（0 = 无限等待，不传）。
        if (options.waitTimeoutSeconds > 0) {
            argv += "--wait-timeout"
            argv += options.waitTimeoutSeconds.toString()
        }

        // ⑥ 只有显式 run 才提交构建。./gradlew 后的所有参数都由远端 Gradle 解释。
        argv += "run"
        argv += "./gradlew"

        // ⑦ 远端任务：tasks 全部在前、args 全部在后（Gradle 全局 flag 惯例，04 §三 `<tasks> <gradleArgs>`）。
        //    注意顺序必须真正「先任务后参数」：args 可能是带值的 flag（如 `--tests <pattern>`），
        //    若按 RemoteTask 逐个交错 append，下一个 task 名会被吞成上一个 flag 的值。
        for (task in orderedTasks) argv += task.tasks
        for (task in orderedTasks) argv += task.args

        // ⑧ 一次性容器里跑 gradle，daemon 无意义且会残留 JVM——恒加 --no-daemon（01-职责边界：
        //    `./gradlew <task> --no-daemon` 由 client 运行时传入）。若源配置已带则不重复。
        if ("--no-daemon" !in argv) {
            argv += "--no-daemon"
        }

        return CommandPlan(argv = argv, cwd = projectRoot)
    }
}
