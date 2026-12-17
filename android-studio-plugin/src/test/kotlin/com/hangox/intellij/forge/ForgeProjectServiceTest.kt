package com.hangox.intellij.forge

import com.hangox.intellij.forge.model.ArtifactCompletedEvent
import com.hangox.intellij.forge.model.ArtifactMode
import com.hangox.intellij.forge.model.CompletedEvent
import com.hangox.intellij.forge.model.DeviceStep
import com.hangox.intellij.forge.model.ErrorEvent
import com.hangox.intellij.forge.model.DeviceStepResultEvent
import com.hangox.intellij.forge.model.JobStatus
import com.hangox.intellij.forge.model.LogEvent
import com.hangox.intellij.forge.model.LogSource
import com.hangox.intellij.forge.model.LogStream
import com.hangox.intellij.forge.model.SessionPlanEvent
import com.hangox.intellij.forge.model.StatusEvent
import com.hangox.intellij.forge.model.StepStatus
import com.hangox.intellij.forge.model.TerminalJobStatus
import com.hangox.intellij.forge.model.WarningEvent
import kotlin.io.path.Path
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertFailsWith
import kotlin.test.assertNull
import kotlin.test.assertTrue

class ForgeProjectServiceTest {
    @Test
    fun `plugin identity remains stable`() {
        assertEquals("com.hangox.intellij.forge", PLUGIN_ID)
    }
}

private const val PLUGIN_ID = "com.hangox.intellij.forge"

/**
 * Platform 守卫：纯 reducer 的 generation 测试不能证明 ProjectService 没把裸 ingest/startSession 接回去。
 * 这里用真实 Project service 验证 sink 的 generation 边界、listener 以及恢复 attach 的预锚定路径。
 */
class ForgeProjectServiceScopePlatformTest {

    @Test
    fun `旧 sink 不能污染新执行且新 sink 仍可推进`() = withPlatformFixture {
        val service = ForgeProjectService(project)
        var listenerCalls = 0
        service.addListener { listenerCalls++ }

        val sink1 = service.beginExecution(SessionPlanEvent(false, debugRequired = false))
        sink1.ingest(com.hangox.intellij.forge.model.JobSubmittedEvent("job_1", JobStatus.RUNNING, null, null, null))

        val sink2 = service.beginExecution(SessionPlanEvent(false, debugRequired = false))
        val beforeStale = service.snapshot()
        val listenerCallsBeforeStale = listenerCalls

        sink1.ingest(StatusEvent("job_1", JobStatus.FAILED, null, 1L, null))
        sink1.ingest(CompletedEvent("job_1", TerminalJobStatus.FAILED, 1L, 1L))
        sink1.ingest(DeviceStepResultEvent("old-device", DeviceStep.INSTALL, StepStatus.SUCCEEDED))

        assertEquals(beforeStale, service.snapshot(), "旧 sink 的 CLI/设备事件必须完整 no-op")
        assertEquals(listenerCallsBeforeStale, listenerCalls, "stale event 不得触发 ProjectService listener/audit")
        assertNull(sink1.currentSession(), "Run2 已开始后 Run1 handler 不得读取 Run2 session")

        sink2.ingest(com.hangox.intellij.forge.model.JobSubmittedEvent("job_2", JobStatus.RUNNING, null, null, null))
        sink2.ingest(StatusEvent("job_2", JobStatus.RUNNING, null, 2L, null))

        // Status 已建立会话事实；从此重置基线，逐个钉住 Artifact/Completed/每台 Device 都会推进 UI 版本。
        fun ingestCurrentAndAssert(event: com.hangox.intellij.forge.model.ForgeEvent) {
            val callsBefore = listenerCalls
            val versionBefore = service.snapshot().version
            sink2.ingest(event)
            assertEquals(callsBefore + 1, listenerCalls, "${event::class.simpleName} 必须单独通知 Tool Window")
            assertEquals(versionBefore + 1, service.snapshot().version, "${event::class.simpleName} 必须推进会话事实版本")
        }
        ingestCurrentAndAssert(ArtifactCompletedEvent("job_2", 0L, "app.apk", "app.apk", "/tmp/app.apk", "sha0", ArtifactMode.FULL, 1L, 0L))
        ingestCurrentAndAssert(ArtifactCompletedEvent("job_2", 1L, "other.apk", "other.apk", "/tmp/other.apk", "sha1", ArtifactMode.FULL, 1L, 0L))
        ingestCurrentAndAssert(CompletedEvent("job_2", TerminalJobStatus.SUCCEEDED, 0L, 3L))
        // 当前 reducer 以 Map<serial, DeviceDeployment> 分条；此断言现在是绿的，但锁定未来不能换成
        // 丢失 serial 的 List/错误 key，防多设备步骤在上游接线后静默归并。
        ingestCurrentAndAssert(DeviceStepResultEvent("emulator-5554", DeviceStep.INSTALL, StepStatus.SUCCEEDED))
        ingestCurrentAndAssert(DeviceStepResultEvent("emulator-5556", DeviceStep.INSTALL, StepStatus.FAILED, "INSTALL_UNKNOWN"))

        assertEquals("job_2", service.snapshot().session?.jobId)
        assertEquals(TerminalJobStatus.SUCCEEDED, service.snapshot().session?.remote?.terminal)
        assertEquals(listOf(0L, 1L), service.snapshot().session?.artifacts?.verified?.map { it.index })
        assertEquals(setOf("emulator-5554", "emulator-5556"), service.snapshot().session?.devices?.devices?.keys)
        assertEquals(StepStatus.SUCCEEDED, service.snapshot().session?.devices?.devices?.get("emulator-5554")?.install)
        assertEquals(StepStatus.FAILED, service.snapshot().session?.devices?.devices?.get("emulator-5556")?.install)
        assertTrue(listenerCalls > listenerCallsBeforeStale, "当前 sink 的合法事件必须仍通知 listener")
    }

    @Test
    fun `旧 worker 忽略 interrupt 时新 generation 必须拒绝，真实退出后重试才放行`() = withPlatformFixture {
        val service = ForgeProjectService(project)
        val workerStarted = java.util.concurrent.CountDownLatch(1)
        val releaseWorker = java.util.concurrent.CountDownLatch(1)
        val workerExited = java.util.concurrent.CountDownLatch(1)
        val termination = java.util.concurrent.CompletableFuture<Unit>()
        val continuedDeviceOperations = java.util.concurrent.atomic.AtomicInteger(0)
        val cancelCalls = java.util.concurrent.atomic.AtomicInteger(0)
        val worker = Thread {
            workerStarted.countDown()
            try {
                while (true) {
                    try {
                        releaseWorker.await()
                        break
                    } catch (_: InterruptedException) {
                        // 模拟 ddmlib socket IO：收到 interrupt 仍继续运行。
                    }
                }
                continuedDeviceOperations.incrementAndGet()
            } finally {
                workerExited.countDown()
                termination.complete(Unit)
            }
        }.apply { isDaemon = true; start() }
        assertTrue(workerStarted.await(5, java.util.concurrent.TimeUnit.SECONDS))

        service.beginExecution(
            SessionPlanEvent(false, debugRequired = false),
            ForgeLocalExecutionController {
                cancelCalls.incrementAndGet()
                worker.interrupt()
                termination
            },
        )
        val beforeRejectedRun = service.snapshot()
        try {
            val error = assertFailsWith<ForgePreviousLocalExecutionActiveException> {
                service.beginExecution(SessionPlanEvent(false, debugRequired = false))
            }
            assertTrue(error.message.orEmpty().contains("仍在停止"))
            assertEquals(beforeRejectedRun, service.snapshot(), "拒绝时不能创建新 generation")
            assertFalse(workerExited.await(100, java.util.concurrent.TimeUnit.MILLISECONDS))
            assertEquals(1, cancelCalls.get())
        } finally {
            // 变异让新 Run 错误放行时，断言会在这里之前失败；仍必须释放忽略 interrupt 的 daemon worker。
            releaseWorker.countDown()
        }
        assertTrue(workerExited.await(5, java.util.concurrent.TimeUnit.SECONDS))
        assertEquals(1, continuedDeviceOperations.get(), "测试只在显式 release 后允许旧 worker 结束")
        service.beginExecution(SessionPlanEvent(false, debugRequired = false))
        assertTrue(service.snapshot().session!!.plan.executionGeneration > beforeRejectedRun.session!!.plan.executionGeneration)
    }

    @Test
    fun `project dispose 必须取消当前 local worker`() = withPlatformFixture {
        val service = ForgeProjectService(project)
        val workerStarted = java.util.concurrent.CountDownLatch(1)
        val workerExited = java.util.concurrent.CountDownLatch(1)
        val termination = java.util.concurrent.CompletableFuture<Unit>()
        val continuedDeviceOperations = java.util.concurrent.atomic.AtomicInteger(0)
        val worker = Thread {
            workerStarted.countDown()
            try {
                Thread.sleep(60_000)
                continuedDeviceOperations.incrementAndGet()
            } catch (_: InterruptedException) {
                // 正确路径：project dispose 取消本地设备操作。
            } finally {
                workerExited.countDown()
                termination.complete(Unit)
            }
        }.apply { isDaemon = true; start() }
        assertTrue(workerStarted.await(5, java.util.concurrent.TimeUnit.SECONDS))

        service.beginExecution(
            SessionPlanEvent(false, debugRequired = false),
            ForgeLocalExecutionController {
                worker.interrupt()
                termination
            },
        )
        service.dispose()

        assertTrue(workerExited.await(5, java.util.concurrent.TimeUnit.SECONDS), "project dispose 必须让 worker 真正退出")
        assertEquals(0, continuedDeviceOperations.get(), "项目关闭后不得继续设备操作")
    }

    @Test
    fun `活跃会话收到 Log Warning Error 时 listener 必须逐条刷新而不改变 version`() = withPlatformFixture {
        val service = ForgeProjectService(project)
        val sink = service.beginExecution(SessionPlanEvent(false, debugRequired = false))
        var listenerCalls = 0
        service.addListener { listenerCalls++ }
        val versionBeforeDiagnostics = service.snapshot().version

        sink.ingest(LogEvent(null, LogSource.CLIENT, null, LogStream.STDOUT, 1L, "同步工作区"))
        sink.ingest(WarningEvent(null, "SYNC_FALLBACK", "已回退为全量同步", retryable = true, actionHint = null))
        sink.ingest(ErrorEvent(null, "submit", "BAD_TOKEN", "令牌无效", retryable = false, exitCode = 2L))

        assertEquals(3, listenerCalls, "每条诊断都必须通知 Tool Window 刷新")
        assertEquals(versionBeforeDiagnostics, service.snapshot().version, "高频诊断不得膨胀 snapshot_changed 审计版本")
        assertEquals(4, service.snapshot().recentEvents.size, "plan 事件 + 三条诊断都应保留在快照")
        assertTrue(service.snapshot().recentEvents.takeLast(3).all { it is LogEvent || it is WarningEvent || it is ErrorEvent })
    }

    @Test
    fun `恢复 attach 预锚定持久化 job 后接受同 job status`() = withPlatformFixture {
        val service = ForgeProjectService(project)
        service.startRecoverySession(
            recoveryJobId = "job_recovered",
            command = listOf(
                "/bin/sh",
                "-c",
                "printf '{\"event\":\"status\",\"jobId\":\"job_recovered\",\"jobStatus\":\"running\",\"runnerPhase\":null,\"timestamp\":1,\"errorCode\":null}\n{\"event\":\"completed\",\"jobId\":\"job_recovered\",\"jobStatus\":\"succeeded\",\"exitCode\":0,\"durationMs\":2}\n'",
            ),
            cwd = Path(System.getProperty("java.io.tmpdir")),
        )

        assertEquals("job_recovered", service.snapshot().session?.jobId)
        assertEquals(TerminalJobStatus.SUCCEEDED, service.snapshot().session?.remote?.terminal)
        assertEquals(JobStatus.SUCCEEDED, service.snapshot().session?.remote?.status)
    }
}
