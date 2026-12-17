package com.hangox.intellij.forge.context

import java.nio.file.Path
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertTrue

/**
 * 04 §三命令规划的 flag 顺序与 cwd 反证（G3）：
 * - argv 是数组不是字符串；
 * - forge 自身 flag 全在 `./gradlew` 之前（构造后置 flag 的笨实现会被这里拦住）；
 * - cwd = 工程根，不是编辑器文件目录或 IDE 启动目录。
 */
class ForgeCommandPlannerTest {

    private val projectRoot: Path = Path.of("/workspace/acme-app")
    private val forgeExecutable: Path = Path.of("/opt/forge/bin/forge")

    private val planner = ForgeCommandPlanner(forgeExecutable)

    private fun plan(
        options: ForgeRunOptions = ForgeRunOptions.androidAppDefaults(ForgeConfigurationOrigin.AUTOMATIC, "main"),
        tasks: List<RemoteTask> = listOf(RemoteTask(tasks = listOf(":main:assembleCommonDebug"), args = emptyList())),
    ): CommandPlan = planner.plan(projectRoot, options, tasks)

    @Test
    fun `argv0 必须是注入的绝对 CLI 路径`() {
        assertEquals(forgeExecutable.toString(), plan().argv.first())
    }

    @Test
    fun `远程构建必须显式指定 run 且参数顺序与 CLI 一致`() {
        assertEquals(
            listOf(
                forgeExecutable.toString(), "--output", "ndjson", "--replace", "--wait-timeout", "1200",
                "run", "./gradlew", ":main:assembleCommonDebug", "--no-daemon",
            ),
            plan().argv,
        )
    }

    @Test
    fun `forge 自身 flag 全在第一个远端命令 token 之前`() {
        val plan = plan()
        val gradleIdx = plan.argv.indexOf("./gradlew")
        assertTrue(gradleIdx > 0, "argv 必须包含远端命令 ./gradlew")

        // forge flag 集合：--output/--replace/--no-pull/--artifact/--wait-timeout（以及它们的值）。
        val flagTokens = setOf("--output", "--replace", "--no-pull", "--artifact", "--wait-timeout")
        val before = plan.argv.subList(0, gradleIdx)
        val after = plan.argv.subList(gradleIdx + 1, plan.argv.size)

        // 每个 forge flag 都必须在 ./gradlew 之前。
        for (flag in flagTokens) {
            val idx = plan.argv.indexOf(flag)
            if (idx >= 0) {
                assertTrue(idx < gradleIdx, "forge flag $flag 必须位于 ./gradlew 之前，实际在之后")
            }
        }
        // ./gradlew 之后不得再出现 forge flag。
        for (token in after) {
            assertTrue(token !in flagTokens, "远端命令段不得再混入 forge flag，实际出现：$token")
        }
        // 反向锚：--output ndjson 这个必然存在的 flag 确实在之前。
        assertTrue(before.containsAll(listOf("--output", "ndjson")))
    }

    @Test
    fun `cwd 等于工程根，不是编辑器文件目录或 IDE 启动目录`() {
        assertEquals(projectRoot, plan().cwd)
    }

    @Test
    fun `argv 是数组，任务是独立 token，不拼 shell 字符串`() {
        val plan = plan()
        // 任务 token 必须作为独立数组元素存在（若拼了字符串，indexOf 会找不到这个精确元素）。
        assertTrue(plan.argv.contains(":main:assembleCommonDebug"))
        // 整段 argv 里不存在任何含空格的“合成字符串”。
        assertTrue(plan.argv.none { it.contains(" ") }, "argv 不应含拼好的 shell 字符串")
    }

    @Test
    fun `REPLACE 策略传 --replace，QUEUE 不传`() {
        val replace = plan(ForgeRunOptions.androidAppDefaults(ForgeConfigurationOrigin.AUTOMATIC, "main"))
        assertTrue(replace.argv.contains("--replace"))

        val queue = plan(ForgeRunOptions.gradleDefaults(ForgeConfigurationOrigin.AUTOMATIC, "acme-fix-databinding"))
        assertTrue("--replace" !in queue.argv)
    }

    @Test
    fun `pull=false 传 --no-pull`() {
        val options = ForgeRunOptions.androidAppDefaults(ForgeConfigurationOrigin.AUTOMATIC, "main")
            .copy(pullArtifacts = false, installApk = false, launchApp = false)
        assertTrue(plan(options).argv.contains("--no-pull"))
    }

    @Test
    fun `artifactSelector 非空传 --artifact，空则省略`() {
        val withSelector = plan(
            ForgeRunOptions.androidAppDefaults(ForgeConfigurationOrigin.AUTOMATIC, "main")
                .copy(artifactSelector = "outputs/apk/**/*.apk"),
        )
        val idx = withSelector.argv.indexOf("--artifact")
        assertTrue(idx >= 0)
        assertEquals("outputs/apk/**/*.apk", withSelector.argv[idx + 1])

        val without = plan(ForgeRunOptions.androidAppDefaults(ForgeConfigurationOrigin.AUTOMATIC, "main"))
        assertTrue("--artifact" !in without.argv)
    }

    @Test
    fun `默认 waitTimeoutSeconds=1200 传 --wait-timeout，0 则不传`() {
        val default = plan()
        val idx = default.argv.indexOf("--wait-timeout")
        assertTrue(idx >= 0)
        assertEquals("1200", default.argv[idx + 1])

        val infinite = plan(
            ForgeRunOptions.androidAppDefaults(ForgeConfigurationOrigin.AUTOMATIC, "main")
                .copy(waitTimeoutSeconds = 0),
        )
        assertTrue("--wait-timeout" !in infinite.argv)
    }

    @Test
    fun `多个任务按序排布且 --no-daemon 恒加且不重复`() {
        val plan = plan(
            tasks = listOf(
                RemoteTask(tasks = listOf(":plugin-ccsdk:clean"), args = emptyList()),
                RemoteTask(tasks = listOf(":plugin-ccsdk:packageReleasePlugin"), args = listOf("--rerun-tasks")),
            ),
        )
        val gradleIdx = plan.argv.indexOf("./gradlew")
        val after = plan.argv.subList(gradleIdx + 1, plan.argv.size)
        assertEquals(
            listOf(
                ":plugin-ccsdk:clean",
                ":plugin-ccsdk:packageReleasePlugin",
                "--rerun-tasks",
                "--no-daemon",
            ),
            after,
        )
        // 恒加一次，源配置若已带则不重复。
        val dup = plan(
            tasks = listOf(RemoteTask(tasks = listOf(":main:assembleCommonDebug"), args = listOf("--no-daemon"))),
        )
        assertEquals(1, dup.argv.count { it == "--no-daemon" })
    }

    @Test
    fun `多个 task 都带 args 时 tasks 全在前、args 全在后（防下一个 task 名被吞成 flag 值）`() {
        val plan = plan(
            tasks = listOf(
                RemoteTask(tasks = listOf(":a:clean"), args = listOf("--offline")),
                RemoteTask(tasks = listOf(":a:test"), args = listOf("--tests", "com.example.*")),
            ),
        )
        val gradleIdx = plan.argv.indexOf("./gradlew")
        val after = plan.argv.subList(gradleIdx + 1, plan.argv.size)
        assertEquals(
            listOf(
                ":a:clean",
                ":a:test",
                "--offline",
                "--tests",
                "com.example.*",
                "--no-daemon",
            ),
            after,
        )
    }
}
