package com.hangox.intellij.forge

import com.hangox.intellij.forge.model.CompletedEvent
import com.hangox.intellij.forge.model.ForgeEvent
import com.hangox.intellij.forge.model.TerminalJobStatus
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertNull
import kotlin.test.assertTrue

/**
 * ForgeCliProcessManager 的接线测试：内存序列锁住“坏行后立即停止”，真实 fake CLI 子进程锁住
 * parser → sequence validator → sink 的生产顺序。若 validator 没接上，三条 invalid 的 offending 行
 * 会进入 events，下面的事件数量、协议退出码和 invariant 原因断言会同时变红。
 */
class ForgeCliProcessManagerTest {

    private val manager = ForgeCliProcessManager()

    @Test
    fun `恢复流合法但截断且零退出必须失败`() {
        val events = mutableListOf<ForgeEvent>()
        val reasons = mutableListOf<String>()
        val result = runShell(
            "printf '%s\\n' '{\"event\":\"status\",\"jobId\":\"job_recovery\",\"jobStatus\":\"running\",\"runnerPhase\":\"running\",\"timestamp\":1,\"errorCode\":null}'",
            events,
            reasons,
        )
        assertEquals(1, events.size, "合法事件已经进入恢复会话")
        assertEquals(2, result.exitCode, "恢复 UI 不得把截断流作为成功清除横幅")
        assertTrue(reasons.any { "completed" in it })
    }

    @Test
    fun `恢复流重复终态必须在第二条进入状态机前拒绝`() {
        val events = mutableListOf<ForgeEvent>()
        val reasons = mutableListOf<String>()
        val result = runShell(completedScript(0) + "; " + completedScript(3), events, reasons)
        assertEquals(2, result.exitCode)
        assertEquals(1, events.size, "冲突的第二条 completed 不得覆盖首个终态")
        assertTrue(reasons.any { "completed" in it })
    }

    @Test
    fun `恢复完整成功流保留成功和终态`() {
        val events = mutableListOf<ForgeEvent>()
        val reasons = mutableListOf<String>()
        val result = runShell(completedScript(0), events, reasons)
        assertEquals(0, result.exitCode)
        assertNull(result.protocolViolation)
        assertEquals(1, events.size)
        assertTrue(reasons.isEmpty())
    }

    private fun completedScript(exitCode: Int): String =
        "printf '%s\\n' '{\"event\":\"completed\",\"jobId\":\"job_recovery\",\"jobStatus\":\"succeeded\",\"exitCode\":$exitCode,\"durationMs\":1}'"

    private fun runShell(script: String, events: MutableList<ForgeEvent>, reasons: MutableList<String>): ForgeCliProcessManager.RunResult =
        manager.run(
            command = listOf("/bin/sh", "-c", script),
            cwd = java.nio.file.Path.of(System.getProperty("java.io.tmpdir")),
            onEvent = events::add,
            onBadLine = { _, reason -> reasons.add(reason) },
        )

    @Test
    fun `合法行序列全部消费，无协议破坏`() {
        val lines = sequenceOf(
            """{"event":"status","jobId":"job_1","jobStatus":"running","runnerPhase":"running","timestamp":1,"errorCode":null}""",
            """{"event":"completed","jobId":"job_1","jobStatus":"succeeded","exitCode":0,"durationMs":1}""",
        )
        val events = mutableListOf<ForgeEvent>()
        val violation = manager.consumeLines(
            lines = lines,
            onEvent = { events.add(it) },
            onBadLine = { _, _ -> },
        )
        assertNull(violation)
        assertEquals(2, events.size)
        assertEquals(TerminalJobStatus.SUCCEEDED, (events[1] as CompletedEvent).jobStatus)
    }

    @Test
    fun `协议破坏行终止消费，坏行之后的合法行不再回调`() {
        val lines = sequenceOf(
            """{"event":"completed","jobId":"job_1","jobStatus":"succeeded","exitCode":0,"durationMs":1}""",
            "这不是 JSON",
            """{"event":"completed","jobId":"job_3","jobStatus":"succeeded","exitCode":0,"durationMs":3}""",
        )
        val events = mutableListOf<ForgeEvent>()
        var badReason: String? = null
        val violation = manager.consumeLines(
            lines = lines,
            onEvent = { events.add(it) },
            onBadLine = { _, reason -> badReason = reason },
        )
        assertEquals("这不是 JSON", violation)
        assertTrue(badReason != null && badReason.startsWith("非合法 JSON"), "坏行诊断应以「非合法 JSON」开头，实际：$badReason")
        assertEquals(1, events.size, "坏行之后的合法行不得再消费")
    }

    @Test
    fun `反证——真实子进程的三条 sequence invalid 必须在 offending 行前截断 sink`() {
        val expected = mapOf(
            "attach-running-before-queued" to ExpectedViolation(2, listOf("规则①", "job_example", "running(6)", "queued(4)")),
            "attach-runner-log-duplicate-seq" to ExpectedViolation(3, listOf("规则②", "runner:job_example", "20 → 20")),
            "attach-active-job-uses-manager-proxy" to ExpectedViolation(
                2,
                listOf("规则③", "job_example", "queued", "job-transport", "manager-proxy"),
            ),
        )
        val fixtures = ForgeFakeCliFixtureSupport.sequenceFixtures().filterNot { it.valid }
        assertEquals(expected.keys, fixtures.mapTo(linkedSetOf()) { it.id })

        for (fixture in fixtures) {
            val events = mutableListOf<ForgeEvent>()
            var badLine: String? = null
            var badReason: String? = null
            val result = manager.run(
                command = ForgeFakeCliFixtureSupport.command(fixture),
                cwd = ForgeFakeCliFixtureSupport.pluginRoot,
                onEvent = events::add,
                onBadLine = { line, reason ->
                    badLine = line
                    badReason = reason
                },
            )
            val expectedViolation = expected.getValue(fixture.id)
            val lines = ForgeFakeCliFixtureSupport.eventLines(fixture)

            assertEquals(2, result.exitCode, "${fixture.id} 必须以协议失败退出")
            assertEquals(lines[expectedViolation.lineIndex], result.protocolViolation, "${fixture.id} 返回的 offending 行错误")
            assertEquals(result.protocolViolation, badLine, "${fixture.id} 诊断行与结果必须一致")
            assertEquals(
                expectedViolation.lineIndex,
                events.size,
                "${fixture.id} 的 offending 行不得进入 sink；没接 validator 时这里会多 1",
            )
            expectedViolation.reasonParts.forEach { part ->
                assertTrue(part in requireNotNull(badReason), "${fixture.id} 诊断缺少 `$part`：$badReason")
            }
            println(
                "INVALID ${fixture.id}: exit=${result.exitCode}, accepted=${events.size}/${lines.size}, " +
                    "reason=$badReason",
            )
        }
    }

    @Test
    fun `真实子进程的六条 sequence valid 全部进入 sink且 terminal history proxy 不误杀`() {
        val fixtures = ForgeFakeCliFixtureSupport.sequenceFixtures().filter { it.valid }
        assertEquals(6, fixtures.size)
        assertTrue(fixtures.any { it.id == "attach-history-uses-manager-proxy" })
        // sequence valid 表示逐行/跨行约束合法；其余四份是合法前缀或 error，并不是成功完整流。
        val completeSuccess = setOf(
            "attach-queued-and-running-restores-live-logs-and-terminal",
            "attach-history-uses-manager-proxy",
        )

        for (fixture in fixtures) {
            val events = mutableListOf<ForgeEvent>()
            var badReason: String? = null
            val result = manager.run(
                command = ForgeFakeCliFixtureSupport.command(fixture),
                cwd = ForgeFakeCliFixtureSupport.pluginRoot,
                onEvent = events::add,
                onBadLine = { _, reason -> badReason = reason },
            )
            val lines = ForgeFakeCliFixtureSupport.eventLines(fixture)

            if (fixture.id in completeSuccess) {
                assertEquals(0, result.exitCode, "${fixture.id} 完整成功流应正常退出")
                assertNull(result.protocolViolation, "${fixture.id} 不应被判协议破坏：$badReason")
            } else {
                assertEquals(2, result.exitCode, "${fixture.id} 缺少 completed，fake 的 exit0 不代表成功")
                assertEquals("<EOF>", result.protocolViolation, "事件本身合法，只在 EOF 拒绝假成功")
                assertTrue("completed" in requireNotNull(badReason))
            }
            assertEquals(lines.size, events.size, "${fixture.id} 每一行都应进入 sink")
            println("合法序列 ${fixture.id}: exit=${result.exitCode}, accepted=${events.size}/${lines.size}")
        }
    }

    @Test
    fun `语义违规后 manager 必须 destroy 仍在运行的 CLI`() {
        val events = mutableListOf<ForgeEvent>()
        val startedAt = System.nanoTime()
        val result = manager.run(
            command = ForgeFakeCliFixtureSupport.sleepingViolationCommand(),
            cwd = ForgeFakeCliFixtureSupport.pluginRoot,
            onEvent = events::add,
            onBadLine = { _, _ -> },
        )
        val elapsedMs = (System.nanoTime() - startedAt) / 1_000_000

        assertEquals(2, result.exitCode)
        assertEquals(1, events.size, "running 保留，queued offending 与 sleep 后 tail 都不得进 sink")
        assertTrue(elapsedMs < 2_000, "未 destroy 时会等待 sleep 3 秒；实际 ${elapsedMs}ms")
    }

    @Test
    fun `同一个 manager 的两次真实 run 必须使用独立 sequence 状态`() {
        val running = ForgeFakeCliFixtureSupport.fixture("attach-job-secret-refetch-failure-is-structured")
        val activeProxy = ForgeFakeCliFixtureSupport.fixture("attach-active-job-uses-manager-proxy")

        val first = manager.run(
            command = ForgeFakeCliFixtureSupport.command(running),
            cwd = ForgeFakeCliFixtureSupport.pluginRoot,
            onEvent = {},
            onBadLine = { line, reason ->
                assertEquals("<EOF>", line, "第一条序列只应因缺少 completed 失败：$reason")
            },
        )
        assertEquals(2, first.exitCode)

        val events = mutableListOf<ForgeEvent>()
        var reason: String? = null
        val second = manager.run(
            command = ForgeFakeCliFixtureSupport.command(activeProxy),
            cwd = ForgeFakeCliFixtureSupport.pluginRoot,
            onEvent = events::add,
            onBadLine = { _, value -> reason = value },
        )
        assertEquals(2, second.exitCode)
        assertEquals(2, events.size, "前一 run 的 running rank 泄漏时，本次 queued 会提前被规则①拒绝")
        assertTrue("规则③" in requireNotNull(reason), "独立状态下应在 proxy 行命中规则③，实际：$reason")
    }

    private data class ExpectedViolation(
        val lineIndex: Int,
        val reasonParts: List<String>,
    )
}
