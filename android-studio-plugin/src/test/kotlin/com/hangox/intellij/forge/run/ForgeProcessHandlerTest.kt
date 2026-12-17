package com.hangox.intellij.forge.run

import com.hangox.intellij.forge.ForgeCliEventParser
import com.hangox.intellij.forge.ForgeFakeCliFixtureSupport
import com.hangox.intellij.forge.model.ForgeEvent
import com.hangox.intellij.forge.model.ForgeSnapshot
import com.hangox.intellij.forge.model.JobStatus
import com.hangox.intellij.forge.model.LocalExecutionFailedEvent
import com.hangox.intellij.forge.model.LogEvent
import com.hangox.intellij.forge.model.OverallResult
import com.hangox.intellij.forge.model.ScopedForgeEvent
import com.hangox.intellij.forge.model.SessionPlanEvent
import com.hangox.intellij.forge.model.SessionState
import com.hangox.intellij.forge.model.reduce
import com.hangox.intellij.forge.ui.overviewLines
import com.intellij.execution.process.ProcessAdapter
import com.intellij.execution.process.ProcessEvent
import com.intellij.openapi.util.Key
import java.nio.file.Files
import java.util.concurrent.CompletableFuture
import java.util.concurrent.CompletionStage
import java.util.concurrent.CopyOnWriteArrayList
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import kotlin.io.path.Path
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertFailsWith
import kotlin.test.assertNull
import kotlin.test.assertTrue

/**
 * ProcessHandler 生命周期与协议接线反证。CLI 可以毫秒级退出，且 semantic offending 行必须在
 * generation sink 之前被挡住；任何一边没接上，handler 都会“看似正常”地以 0 结束或多收一个事件。
 *
 * 这些是 JVM 级真实子进程测试；AS 的 Run Console / device selector 解锁仍由真实 IDE lane 验证。
 */
class ForgeProcessHandlerTest {

    /** 与生产同样先写计划，再把真实子进程的事件限定在本轮 generation。 */
    private fun failedRun(script: String, expectedExit: Int): ForgeSnapshot {
        val generation = 7L
        val plan = SessionPlanEvent(true, listOf("phone"), true, generation)
        var snapshot = reduce(ForgeSnapshot(), ScopedForgeEvent(generation, plan)).snapshot
        val handler = startShell(
            script,
            onEvent = { snapshot = reduce(snapshot, ScopedForgeEvent(generation, it)).snapshot },
            sessionProvider = { snapshot.session },
            onCliTerminated = { error("失败的 CLI 不得进入设备部署") },
        )
        assertTrue(handler.waitFor(5_000))
        assertEquals(expectedExit, handler.exitCode)
        return snapshot
    }

    @Test
    fun `提交前 CLI 报错并退出后显示本地失败，不能卡在进行中或伪造远端失败`() {
        val snapshot = failedRun(
            """printf '%s\n' '{"event":"error","jobId":null,"stage":"infra","code":"INFRA","message":"提交失败","retryable":true,"exitCode":3}'; exit 3""",
            expectedExit = 3,
        )
        assertEquals(OverallResult.LOCAL_EXECUTION_FAILED, snapshot.overall)
        assertEquals(1, snapshot.recentEvents.filterIsInstance<LocalExecutionFailedEvent>().size)
        val session = checkNotNull(snapshot.session)
        assertNull(session.jobId)
        assertNull(session.remote.status)
        assertNull(session.remote.terminal)
        val lines = overviewLines(snapshot)
        assertTrue(lines.any { "infra/INFRA" in it && "提交失败" in it && "退出码 3" in it })
        assertTrue(lines.none { "PENDING" in it || "IN_PROGRESS" in it || "远端：" in it })
    }

    @Test
    fun `已提交时 CLI 中断或协议错误只改变本地结果，保留远端最后状态`() {
        val submitted = """printf '%s\n' '{"event":"job_submitted","jobId":"job_pending","status":"waiting","workspaceQueuePosition":0,"runnerQueuePosition":null,"etaSeconds":null}'"""
        for ((tail, exit) in listOf("exit 19" to 19, "echo bad" to 2, "exit 0" to 2)) {
            val snapshot = failedRun("$submitted; $tail", exit)
            assertEquals(OverallResult.LOCAL_EXECUTION_FAILED, snapshot.overall)
            val session = checkNotNull(snapshot.session)
            assertEquals("job_pending", session.jobId)
            assertEquals(JobStatus.WAITING, session.remote.status)
            assertNull(session.remote.terminal)
            assertTrue(overviewLines(snapshot).any { "远端最后状态：WAITING" in it })
        }
    }

    @Test
    fun `握手后程序被移走可在进程创建失败时结束本地会话`() {
        val cwd = Path(System.getProperty("java.io.tmpdir"))
        val missing = cwd.resolve("forge-missing-${java.util.UUID.randomUUID()}")
        val events = mutableListOf<ForgeEvent>()
        assertFailsWith<com.intellij.execution.ExecutionException> {
            ForgeProcessHandler.start(
                forgeExecutable = missing,
                command = listOf(missing.toString(), "run"),
                cwd = cwd,
                parser = ForgeCliEventParser.default,
                onEvent = events::add,
                sessionProvider = { SessionState() },
            )
        }
        val failure = events.single() as LocalExecutionFailedEvent
        assertTrue("无法启动 Forge CLI" in failure.reason)
    }

    @Test
    fun `合法事件流被截断后零退出必须拒绝本地延续`() {
        val continuationCalls = java.util.concurrent.atomic.AtomicInteger(0)
        val events = CopyOnWriteArrayList<ForgeEvent>()
        val handler = startShell(
            "printf '%s\\n' '{\"event\":\"status\",\"jobId\":\"job_truncated\",\"jobStatus\":\"running\",\"runnerPhase\":\"running\",\"timestamp\":1,\"errorCode\":null}'",
            onEvent = events::add,
            onCliTerminated = {
                continuationCalls.incrementAndGet()
                CompletableFuture.completedFuture(0)
            },
        )

        assertTrue(handler.waitFor(5_000))
        assertEquals(1, events.size, "输入必须确实通过逐行协议校验")
        assertEquals(2, handler.exitCode, "缺少 completed 的零退出不是构建成功")
        assertEquals(0, continuationCalls.get(), "不完整流不得进入安装或清除恢复记录的延续")
    }

    @Test
    fun `完整完成事件零退出必须恰好调用一次本地延续`() {
        val continuationCalls = java.util.concurrent.atomic.AtomicInteger(0)
        val events = CopyOnWriteArrayList<ForgeEvent>()
        val handler = startShell(
            completedScript(),
            onEvent = events::add,
            onCliTerminated = {
                continuationCalls.incrementAndGet()
                CompletableFuture.completedFuture(0)
            },
        )

        assertTrue(handler.waitFor(5_000))
        assertEquals(1, events.size)
        assertEquals(0, handler.exitCode)
        assertEquals(1, continuationCalls.get())
    }

    @Test
    fun `完成事件声明失败不能被进程零退出覆盖`() {
        for ((status, eventExit) in listOf("succeeded" to 3, "failed" to 0, "expired" to 1, "canceled" to 1)) {
            val continuationCalls = java.util.concurrent.atomic.AtomicInteger(0)
            val events = CopyOnWriteArrayList<ForgeEvent>()
            val handler = startShell(
                completedScript(status = status, exitCode = eventExit),
                onEvent = events::add,
                onCliTerminated = {
                    continuationCalls.incrementAndGet()
                    CompletableFuture.completedFuture(0)
                },
            )
            assertTrue(handler.waitFor(5_000))
            assertEquals(2, handler.exitCode, "OS=0 与 completed($status,$eventExit) 不一致")
            assertEquals(0, continuationCalls.get())
            val completed = events.single() as com.hangox.intellij.forge.model.CompletedEvent
            assertEquals(status.uppercase(), completed.jobStatus.name, "仍保留远端真实状态供 reducer 展示")
            assertEquals(eventExit.toLong(), completed.exitCode)
        }
    }

    @Test
    fun `非零进程退出保留原失败码且不执行本地延续`() {
        val continuationCalls = java.util.concurrent.atomic.AtomicInteger(0)
        val handler = startShell(
            completedScript(exitCode = 3) + "; exit 3",
            onCliTerminated = {
                continuationCalls.incrementAndGet()
                CompletableFuture.completedFuture(0)
            },
        )
        assertTrue(handler.waitFor(5_000))
        assertEquals(3, handler.exitCode)
        assertEquals(0, continuationCalls.get())
    }

    @Test
    fun `重复 completed 不得用首个成功掩盖后续失败`() {
        val events = CopyOnWriteArrayList<ForgeEvent>()
        val continuationCalls = java.util.concurrent.atomic.AtomicInteger(0)
        val handler = startShell(
            completedScript() + "; " + completedScript(exitCode = 3),
            onEvent = events::add,
            onCliTerminated = {
                continuationCalls.incrementAndGet()
                CompletableFuture.completedFuture(0)
            },
        )
        assertTrue(handler.waitFor(5_000))
        assertEquals(2, handler.exitCode)
        assertEquals(1, events.size)
        assertEquals(0, continuationCalls.get())
    }

    @Test
    fun `秒退的非零 CLI 最终必须进入 terminated`() {
        val handler = startShell("printf 'invalid option\\n' >&2; exit 19")

        assertTrue(handler.waitFor(5_000), "CLI 秒退后 handler 必须在有限时间内结束")
        assertTrue(handler.isProcessTerminated)
        assertEquals(19, handler.exitCode)
    }

    @Test
    fun `退出码零但没有 NDJSON 事件必须结束为协议失败`() {
        val handler = startShell("exit 0")

        assertTrue(handler.waitFor(5_000))
        assertTrue(handler.isProcessTerminated)
        assertEquals(2, handler.exitCode)
    }

    @Test
    fun `协议破坏行必须结束 handler 而不是只停止 reader`() {
        val handler = startShell("printf 'not-json\\n'; exit 0")

        assertTrue(handler.waitFor(5_000))
        assertTrue(handler.isProcessTerminated)
        assertEquals(2, handler.exitCode)
    }

    @Test
    fun `含 completed 的合法 NDJSON 零退出仍正常结束`() {
        val handler = startShell(
            completedScript(),
        )

        assertTrue(handler.waitFor(5_000))
        assertTrue(handler.isProcessTerminated)
        assertEquals(0, handler.exitCode)
    }

    @Test
    fun `真实 fake happy path 必须通知 IntelliJ handler 终止`() {
        val events = CopyOnWriteArrayList<ForgeEvent>()
        val command = ForgeFakeCliFixtureSupport.scenarioCommand("happy-path")
        val handler = ForgeProcessHandler.start(
            forgeExecutable = Path(command.first()),
            command = command,
            cwd = ForgeFakeCliFixtureSupport.pluginRoot,
            parser = ForgeCliEventParser.default,
            onEvent = events::add,
            sessionProvider = { null },
        )

        assertTrue(handler.waitFor(6_000), "fake CLI 已完成但 IntelliJ handler 仍 active")
        assertTrue(handler.isProcessTerminated, "正常完成必须显式通知 ProcessHandler terminated")
        assertEquals(0, handler.exitCode)
        assertEquals(6, events.size, "happy-path 应完整接收 session/context + 4 条业务事件")
        println("HANDLER HAPPY: terminated=${handler.isProcessTerminated}, exit=${handler.exitCode}, events=${events.size}")
    }

    @Test
    fun `fake delay 只在行间生效不能拖住最后事件后的终止`() {
        val events = CopyOnWriteArrayList<ForgeEvent>()
        val command = ForgeFakeCliFixtureSupport.scenarioCommand("artifact-failed", delayMs = 3_000)
        val handler = ForgeProcessHandler.start(
            forgeExecutable = Path(command.first()),
            command = command,
            cwd = ForgeFakeCliFixtureSupport.pluginRoot,
            parser = ForgeCliEventParser.default,
            onEvent = events::add,
            sessionProvider = { null },
        )

        assertTrue(handler.waitFor(1_000), "单行场景没有“行间”，末行后不得额外 sleep 3 秒")
        assertTrue(handler.isProcessTerminated)
        assertEquals(2, handler.exitCode, "fake 的 OS=0 与 completed.exitCode=3 不一致，不能伪装成功")
        assertEquals(1, events.size)
    }

    @Test
    fun `本地阶段回调异常也必须结束 handler`() {
        val handler = startShell(
            completedScript(),
        ) { CompletableFuture.failedFuture(error("模拟本地部署异常")) }

        assertTrue(handler.waitFor(5_000))
        assertTrue(handler.isProcessTerminated)
        assertEquals(3, handler.exitCode)
    }

    @Test
    fun `CompletionStage 未完成时 handler 必须保持 active，完成后统一 terminated`() {
        val stage = CompletableFuture<Int>()
        val entered = CountDownLatch(1)
        val handler = startShell(
            completedScript(),
            onCliTerminated = {
                entered.countDown()
                stage
            },
        )

        assertTrue(entered.await(5, TimeUnit.SECONDS))
        assertFalse(handler.waitFor(100), "本地 stage 未结束时 handler 不能提前 complete")
        stage.complete(0)
        assertTrue(handler.waitFor(5_000))
        assertEquals(0, handler.exitCode)
    }

    @Test
    fun `Stop 取消本地 stage 后 handler 必须 complete`() {
        val stage = CompletableFuture<Int>()
        val entered = CountDownLatch(1)
        val cancelCalls = java.util.concurrent.atomic.AtomicInteger(0)
        val handler = startShell(
            completedScript(),
            cancelLocalStage = {
                cancelCalls.incrementAndGet()
                stage.complete(0)
            },
            onCliTerminated = {
                entered.countDown()
                stage
            },
        )

        assertTrue(entered.await(5, TimeUnit.SECONDS))
        handler.destroyProcess()
        assertTrue(handler.waitFor(5_000), "取消路径也必须通知 ProcessHandler terminated")
        assertEquals(1, cancelCalls.get())
        assertEquals(0, handler.exitCode)
    }

    @Test
    fun `Detach 必须取消本地 worker 且不得继续设备操作`() {
        val stage = CompletableFuture<Int>()
        val workerStarted = CountDownLatch(1)
        val workerExited = CountDownLatch(1)
        val continuedDeviceOperations = java.util.concurrent.atomic.AtomicInteger(0)
        val cancelCalls = java.util.concurrent.atomic.AtomicInteger(0)
        val workerRef = java.util.concurrent.atomic.AtomicReference<Thread>()
        val handler = startShell(
            completedScript(),
            cancelLocalStage = {
                cancelCalls.incrementAndGet()
                workerRef.get()?.interrupt()
            },
            onCliTerminated = {
                val worker = Thread {
                    workerStarted.countDown()
                    try {
                        Thread.sleep(60_000)
                        continuedDeviceOperations.incrementAndGet()
                    } catch (_: InterruptedException) {
                        // detach 只保留远端 job；本地 worker 应在这里退出。
                    } finally {
                        workerExited.countDown()
                        stage.complete(0)
                    }
                }.apply { isDaemon = true }
                workerRef.set(worker)
                worker.start()
                stage
            },
        )

        assertTrue(workerStarted.await(5, TimeUnit.SECONDS))
        handler.detachProcess()
        assertTrue(workerExited.await(5, TimeUnit.SECONDS), "detach 必须让本地 worker 真正退出")
        assertEquals(1, cancelCalls.get())
        assertEquals(0, continuedDeviceOperations.get(), "detach 后不得继续 install/launch 类设备副作用")
    }

    @Test
    fun `反证——sequence offending 行不进 sink且 console 显示具体 invariant`() {
        val run = startFixture("attach-active-job-uses-manager-proxy", delayMs = 250)

        assertTrue(run.handler.waitFor(5_000), "语义违规后必须 destroy CLI 并结束 handler")
        assertTrue(run.handler.isProcessTerminated, "协议违规也必须显式通知 ProcessHandler terminated")
        assertEquals(2, run.handler.exitCode, "destroy 的信号退出码不能覆盖协议失败 2")
        assertEquals(2, run.events.size, "offending runner log 不得进入 generation sink")
        assertFalse(run.events.any { it is LogEvent }, "违规 log 不得被渲染或喂 reducer")

        val console = run.console.joinToString(separator = "")
        listOf("规则③", "job_example", "queued", "job-transport", "manager-proxy").forEach { part ->
            assertTrue(part in console, "console 诊断缺少 `$part`：$console")
        }
        println("HANDLER INVALID: exit=${run.handler.exitCode}, accepted=${run.events.size}, console=${console.trim()}")
    }

    @Test
    fun `语义违规后 handler 必须 destroy 仍在运行的 CLI`() {
        val events = CopyOnWriteArrayList<ForgeEvent>()
        val command = ForgeFakeCliFixtureSupport.sleepingViolationCommand()
        val handler = ForgeProcessHandler.start(
            forgeExecutable = Path(command.first()),
            command = command,
            cwd = ForgeFakeCliFixtureSupport.pluginRoot,
            parser = ForgeCliEventParser.default,
            onEvent = events::add,
            sessionProvider = { null },
        )

        val finished = handler.waitFor(2_000)
        if (!finished) handler.destroyProcess()
        assertTrue(finished, "未 destroy 时 handler 会等待 sleep 3 秒")
        assertTrue(handler.isProcessTerminated)
        assertEquals(2, handler.exitCode)
        assertEquals(1, events.size, "running 保留，queued offending 与 sleep 后 tail 都不得进 sink")
    }

    @Test
    fun `terminal history proxy 经真实 handler 全量通过`() {
        val run = startFixture("attach-history-uses-manager-proxy")

        assertTrue(run.handler.waitFor(5_000))
        assertTrue(run.handler.isProcessTerminated)
        assertEquals(0, run.handler.exitCode)
        assertEquals(4, run.events.size)
        assertTrue(run.events.any { it is LogEvent }, "合法历史 proxy log 必须进入 sink")
    }

    @Test
    fun `两个 handler 对同一 job 必须各自新建 sequence validator`() {
        val firstEvents = mutableListOf<ForgeEvent>()
        val first = startShell(
            "printf '{\"event\":\"status\",\"jobId\":\"job_shared\",\"jobStatus\":\"running\",\"runnerPhase\":\"running\",\"timestamp\":1,\"errorCode\":null}\\n'" + "; " + completedScript("job_shared"),
            onEvent = firstEvents::add,
        )
        assertTrue(first.waitFor(5_000))
        assertEquals(0, first.exitCode)
        assertEquals(2, firstEvents.size)

        val secondEvents = mutableListOf<ForgeEvent>()
        val second = startShell(
            "printf '{\"event\":\"status\",\"jobId\":\"job_shared\",\"jobStatus\":\"queued\",\"runnerPhase\":null,\"timestamp\":2,\"errorCode\":null}\\n'" + "; " + completedScript("job_shared"),
            onEvent = secondEvents::add,
        )
        assertTrue(second.waitFor(5_000))
        assertEquals(0, second.exitCode, "若 validator 被静态共享，本次 queued 会被前一 handler 的 running 误杀")
        assertEquals(2, secondEvents.size)
    }

    @Test
    fun `反证——build cancel 与 cancel 后 inspect 必须复用同一 executable`() {
        val tempDir = Files.createTempDirectory("forge-handler-cli-source")
        try {
            val captureLog = tempDir.resolve("argv.log")
            val executable = tempDir.resolve("forge-capture")
            val logLiteral = captureLog.toString().replace("'", "'\"'\"'")
            Files.writeString(
                executable,
                """
                #!/bin/sh
                log='$logLiteral'
                printf '%s\n' "${'$'}0|${'$'}*" >> "${'$'}log"
                case "${'$'}{1:-}" in
                  build)
                    printf '%s\n' '{"event":"session_started","protocolVersion":2,"clientVersion":"test","cwd":"/tmp","command":["forge"]}'
                    trap 'exit 0' TERM INT
                    while IFS= read -r ignored; do :; done
                    ;;
                  cancel)
                    dd if=/dev/zero bs=65536 count=4 1>&2 2>/dev/null
                    printf '%s\n' '{"jobId":"job_capture","status":"cancel_requested"}'
                    ;;
                  inspect)
                    dd if=/dev/zero bs=65536 count=4 1>&2 2>/dev/null
                    printf '%s\n' '{"status":"canceled"}'
                    ;;
                  *)
                    exit 64
                    ;;
                esac
                """.trimIndent() + "\n",
            )
            assertTrue(executable.toFile().setExecutable(true), "测试 CLI 必须可执行")

            val handler = ForgeProcessHandler.start(
                forgeExecutable = executable,
                command = listOf(executable.toString(), "build"),
                cwd = tempDir,
                parser = ForgeCliEventParser.default,
                onEvent = {},
                sessionProvider = { SessionState(jobId = "job_capture") },
            )

            val buildDeadline = System.nanoTime() + 5_000_000_000L
            while ((!Files.exists(captureLog) || Files.readAllLines(captureLog).none { it.endsWith("|build") }) &&
                System.nanoTime() < buildDeadline
            ) {
                Thread.sleep(20)
            }
            handler.destroyProcess()

            val stopDeadline = System.nanoTime() + 5_000_000_000L
            var records: List<String>
            do {
                records = if (Files.exists(captureLog)) Files.readAllLines(captureLog) else emptyList()
                if (records.any { "|inspect job_capture --output json" in it }) break
                Thread.sleep(20)
            } while (System.nanoTime() < stopDeadline)

            val build = records.firstOrNull { it.endsWith("|build") }
            val cancel = records.firstOrNull { "|cancel job_capture --output json" in it }
            val inspect = records.firstOrNull { "|inspect job_capture --output json" in it }
            assertTrue(build != null, "build 调用未被捕获：$records")
            assertTrue(cancel != null, "cancel 调用未被捕获：$records")
            assertTrue(inspect != null, "cancel_requested 后 inspect 调用未被捕获：$records")
            listOf(build, cancel, inspect).forEach { record ->
                assertEquals(executable.toString(), record.substringBefore('|'), "三个命令面必须复用同一 argv[0]")
            }
            println("HANDLER CLI SOURCE: " + records.joinToString(" || "))
            assertTrue(handler.waitFor(5_000), "build 进程 Stop 后必须结束")
        } finally {
            tempDir.toFile().deleteRecursively()
        }
    }

    private fun startFixture(id: String, delayMs: Int = 0): HandlerRun {
        val events = CopyOnWriteArrayList<ForgeEvent>()
        val console = CopyOnWriteArrayList<String>()
        val fixture = ForgeFakeCliFixtureSupport.fixture(id)
        val command = ForgeFakeCliFixtureSupport.command(fixture, delayMs)
        val handler = ForgeProcessHandler.start(
            forgeExecutable = Path(command.first()),
            command = command,
            cwd = ForgeFakeCliFixtureSupport.pluginRoot,
            parser = ForgeCliEventParser.default,
            onEvent = events::add,
            sessionProvider = { null },
        )
        handler.addProcessListener(
            object : ProcessAdapter() {
                override fun onTextAvailable(event: ProcessEvent, outputType: Key<*>) {
                    console += event.text
                }
            },
        )
        return HandlerRun(handler, events, console)
    }

    private fun completedScript(jobId: String = "job_complete", status: String = "succeeded", exitCode: Int = 0): String =
        "printf '%s\\n' '{\"event\":\"completed\",\"jobId\":\"$jobId\",\"jobStatus\":\"$status\",\"exitCode\":$exitCode,\"durationMs\":1}'"

    private fun startShell(
        script: String,
        onEvent: (ForgeEvent) -> Unit = {},
        cancelLocalStage: () -> Unit = {},
        sessionProvider: () -> SessionState? = { null },
        onCliTerminated: (ForgeCliTermination) -> CompletionStage<Int> = { termination ->
            CompletableFuture.completedFuture(termination.exitCode)
        },
    ): ForgeProcessHandler = ForgeProcessHandler.start(
        forgeExecutable = Path("/bin/sh"),
        command = listOf("/bin/sh", "-c", script),
        cwd = Path(System.getProperty("java.io.tmpdir")),
        parser = ForgeCliEventParser.default,
        onEvent = onEvent,
        sessionProvider = sessionProvider,
        cancelLocalStage = cancelLocalStage,
        onCliTerminated = onCliTerminated,
    )

    private data class HandlerRun(
        val handler: ForgeProcessHandler,
        val events: List<ForgeEvent>,
        val console: List<String>,
    )
}
