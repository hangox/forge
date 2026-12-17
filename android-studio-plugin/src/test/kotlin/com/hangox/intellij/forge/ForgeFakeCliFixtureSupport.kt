package com.hangox.intellij.forge

import com.google.gson.JsonParser
import com.hangox.intellij.forge.context.ForgeCommandPlanner
import com.hangox.intellij.forge.context.ForgeConfigurationOrigin
import com.hangox.intellij.forge.context.ForgeRunOptions
import com.hangox.intellij.forge.context.RemoteTask
import java.io.File
import java.nio.file.Path
import kotlin.test.fail

/** 真实 fake CLI 子进程测试共用的 fixture 定位与命令构造。 */
internal object ForgeFakeCliFixtureSupport {

    data class SequenceFixture(
        val id: String,
        val file: String,
        val valid: Boolean,
    )

    val pluginRoot: Path by lazy { locatePluginRoot().toPath() }
    private val fixturesRoot: File by lazy { File(pluginRoot.toFile().parentFile, "ide-protocol/fixtures") }

    fun sequenceFixtures(): List<SequenceFixture> {
        val manifest = File(fixturesRoot, "manifest.json")
        if (!manifest.isFile) fail("manifest.json 不存在：${manifest.absolutePath}")
        return JsonParser.parseString(manifest.readText()).asJsonObject
            .getAsJsonArray("fixtures")
            .map { it.asJsonObject }
            .filter { it.get("schema").asString == "ideEventSequence" }
            .map {
                SequenceFixture(
                    id = it.get("id").asString,
                    file = it.get("file").asString,
                    valid = it.get("valid").asBoolean,
                )
            }
            .also { fixtures ->
                if (fixtures.size != 9) fail("ideEventSequence fixture 应为 9 条，实际 ${fixtures.size}")
            }
    }

    fun fixture(id: String): SequenceFixture = sequenceFixtures().singleOrNull { it.id == id }
        ?: fail("找不到 sequence fixture：$id")

    fun eventLines(fixture: SequenceFixture): List<String> {
        val file = fixtureFile(fixture)
        val root = JsonParser.parseString(file.readText())
        if (!root.isJsonArray) fail("sequence fixture 根节点不是数组：${file.absolutePath}")
        return root.asJsonArray.map { it.toString() }
    }

    fun command(fixture: SequenceFixture, delayMs: Int = 0): List<String> = listOf(
        "/usr/bin/env",
        "FORGE_FAKE_FIXTURE=${fixtureFile(fixture).absolutePath}",
        "FORGE_FAKE_DELAY_MS=$delayMs",
        File(pluginRoot.toFile(), "fake-cli/forge").absolutePath,
        "--output",
        "ndjson",
    )

    fun scenarioCommand(scenario: String, delayMs: Int = 0): List<String> = listOf(
        "/usr/bin/env",
        "FORGE_FAKE_SCENARIO=$scenario",
        "FORGE_FAKE_DELAY_MS=$delayMs",
    ) + ForgeCommandPlanner(pluginRoot.resolve("fake-cli/forge")).plan(
        pluginRoot,
        ForgeRunOptions.androidAppDefaults(ForgeConfigurationOrigin.AUTOMATIC, "app"),
        listOf(RemoteTask(tasks = listOf(":app:assembleDebug"), args = emptyList())),
    ).argv

    /** 先输出 running→queued 违规，再休眠；没有 destroy 的实现会真实卡满 3 秒。 */
    fun sleepingViolationCommand(): List<String> {
        val regression = eventLines(fixture("attach-running-before-queued"))
        val tail = """{"event":"completed","jobId":"job_example","jobStatus":"failed","exitCode":1,"durationMs":1}"""
        val script = "printf '%s\\n' '${regression[1]}' '${regression[2]}'; sleep 3; printf '%s\\n' '$tail'"
        return listOf("/bin/sh", "-c", script)
    }

    private fun fixtureFile(fixture: SequenceFixture): File = File(fixturesRoot, fixture.file).also {
        if (!it.isFile) fail("fixture 不存在：${it.absolutePath}")
    }

    private fun locatePluginRoot(): File {
        var dir: File? = File(".").absoluteFile
        while (dir != null) {
            val candidates = listOf(dir, File(dir, "android-studio-plugin"))
            val found = candidates.firstOrNull { candidate ->
                File(candidate, "fake-cli/forge").isFile &&
                    File(candidate.parentFile, "ide-protocol/fixtures").isDirectory
            }
            if (found != null) return found
            dir = dir.parentFile
        }
        fail("找不到 android-studio-plugin/fake-cli/forge 与同级 ide-protocol/fixtures")
    }
}
