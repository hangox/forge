package com.hangox.intellij.forge.cli

import com.hangox.intellij.forge.ForgeCliProcessManager
import com.hangox.intellij.forge.model.ForgeEvent
import com.hangox.intellij.forge.recovery.attachCommand
import com.hangox.intellij.forge.recovery.inspectCommand
import com.hangox.intellij.forge.withPlatformFixture
import java.nio.file.Files
import java.nio.file.Path
import java.util.concurrent.CopyOnWriteArrayList
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertFailsWith
import kotlin.test.assertIs
import kotlin.test.assertNull
import kotlin.test.assertTrue

class ForgeCliSettingsModelTest {

    @Test
    fun `空显式路径表示未配置`() {
        val resolved = assertIs<ExplicitCliPathResolution.Valid>(normalizeExplicitCliPath("   "))
        assertNull(resolved.path)
    }

    @Test
    fun `显式路径必须是绝对路径并 normalize`() {
        val resolved = assertIs<ExplicitCliPathResolution.Valid>(
            normalizeExplicitCliPath(" /opt/forge/../forge/bin/forge "),
        )
        assertEquals(Path.of("/opt/forge/bin/forge"), resolved.path)
    }

    @Test
    fun `反证——相对路径明确阻断避免三个 cwd 解析成不同文件`() {
        val blocked = assertIs<ExplicitCliPathResolution.Invalid>(normalizeExplicitCliPath("target/debug/forge"))
        assertTrue(blocked.reason.contains("必须使用绝对路径"), blocked.reason)
        assertTrue(blocked.reason.contains("target/debug/forge"), blocked.reason)
    }

    @Test
    fun `非法路径给出可读原因`() {
        val invalidPath = "/tmp/forge" + 0.toChar() + "bad"
        val blocked = assertIs<ExplicitCliPathResolution.Invalid>(normalizeExplicitCliPath(invalidPath))
        assertTrue(blocked.reason.contains("路径无效"), blocked.reason)
    }

    @Test
    fun `Gateway 拒绝相对 executable 避免绕过统一解析`() {
        val error = assertFailsWith<IllegalArgumentException> {
            ForgeCliGateway("forge", Path.of("/workspace/project"))
        }
        assertTrue(error.message.orEmpty().contains("绝对 CLI 路径"), error.message)
    }

    @Test
    fun `插件不携带托管 CLI 二进制`() {
        assertFalse(
            ForgeCliDistributionManager.packagedResourcesAvailable(CliPlatform.MACOS_ARM64, javaClass.classLoader),
        )
        assertFalse(
            ForgeCliDistributionManager.packagedResourcesAvailable(CliPlatform.LINUX_X86_64, javaClass.classLoader),
        )
    }
}

class ForgeCliSettingsServicePlatformTest {

    @Test
    fun `project light service 可实例化并往返 workspace 状态`() = withPlatformFixture {
        val service = project.getService(ForgeCliSettingsService::class.java)
        service.update(" /opt/forge/bin/forge ", useSystemCli = true)
        assertEquals(
            ForgeCliSettingsSnapshot("/opt/forge/bin/forge", useSystemCli = true),
            service.snapshot(),
        )

        val reloaded = ForgeCliSettingsService(project)
        reloaded.loadState(service.state)
        assertEquals(service.snapshot(), reloaded.snapshot())
    }

    @Test
    fun `显式 Settings 驱动 capabilities recovery attach 与 inspect 使用同一绝对路径`() = withPlatformFixture {
        val tempDir = Files.createTempDirectory("forge-cli-settings-runtime")
        try {
            val commandLog = tempDir.resolve("argv.log")
            val executable = tempDir.resolve("forge-explicit")
            val logLiteral = commandLog.toString().replace("'", "'\"'\"'")
            val featuresJson = REQUIRED_RUN_FEATURES.sorted().joinToString("\",\"", prefix = "[\"", postfix = "\"]")
            Files.writeString(
                executable,
                """
                #!/bin/sh
                log='$logLiteral'
                printf '%s\n' "${'$'}0|${'$'}*" >> "${'$'}log"
                case "${'$'}{1:-}" in
                  capabilities)
                    printf '%s\n' '{"clientVersion":"test","ideProtocolVersion":2,"features":$featuresJson}'
                    ;;
                  attach)
                    printf '%s\n' '{"event":"session_started","protocolVersion":2,"clientVersion":"test","cwd":"/tmp","command":["forge","attach"]}'
                    printf '%s\n' '{"event":"completed","jobId":"job_capture","jobStatus":"succeeded","exitCode":0,"durationMs":1}'
                    ;;
                  inspect)
                    printf '%s\n' '{"status":"running"}'
                    ;;
                  *)
                    exit 64
                    ;;
                esac
                """.trimIndent() + "\n",
            )
            assertTrue(executable.toFile().setExecutable(true), "测试 CLI 必须可执行")

            val service = project.getService(ForgeCliSettingsService::class.java)
            service.update(executable.toString(), useSystemCli = false)
            val ready = assertIs<ForgeCliRuntimeResolution.Ready>(service.resolve(tempDir))
            assertEquals(executable, ready.executable)
            assertEquals(ForgeCliSource.EXPLICIT, ready.source)

            val events = CopyOnWriteArrayList<ForgeEvent>()
            val badLines = CopyOnWriteArrayList<String>()
            val attachResult = ForgeCliProcessManager().run(
                command = attachCommand(ready.executable, "job_capture"),
                cwd = tempDir,
                onEvent = events::add,
                onBadLine = { line, reason -> badLines += "$reason：$line" },
            )
            assertEquals(0, attachResult.exitCode)
            assertTrue(badLines.isEmpty(), "attach 不应产生协议坏行：$badLines")
            assertEquals(2, events.size)

            val inspect = ProcessBuilder(inspectCommand(ready.executable, "job_capture"))
                .directory(tempDir.toFile())
                .start()
            val inspectStdout = inspect.inputStream.bufferedReader().readText()
            assertEquals(0, inspect.waitFor())
            assertTrue(inspectStdout.contains("\"status\":\"running\""), inspectStdout)

            val records = Files.readAllLines(commandLog)
            listOf("capabilities --output json", "attach job_capture --output ndjson", "inspect job_capture --output json")
                .forEach { suffix ->
                    val record = records.firstOrNull { it.endsWith("|$suffix") }
                    assertTrue(record != null, "未捕获 $suffix：$records")
                    assertEquals(executable.toString(), record.substringBefore('|'))
                }
            println("SETTINGS CLI SOURCE: " + records.joinToString(" || "))
        } finally {
            tempDir.toFile().deleteRecursively()
        }
    }
}
