package com.hangox.intellij.forge.deploy

import com.android.ddmlib.IDevice
import com.hangox.intellij.forge.ForgeProjectService
import com.hangox.intellij.forge.debug.DEBUG_ATTACH_FAILED
import com.hangox.intellij.forge.debug.DEBUG_CLIENT_TIMEOUT
import com.hangox.intellij.forge.debug.DebugPhase
import com.hangox.intellij.forge.debug.DebugState
import com.hangox.intellij.forge.model.ArtifactRef
import com.hangox.intellij.forge.model.CompletedEvent
import com.hangox.intellij.forge.model.DeviceStep
import com.hangox.intellij.forge.model.DeviceStepResultEvent
import com.hangox.intellij.forge.model.EMPTY_SNAPSHOT
import com.hangox.intellij.forge.model.ForgeEvent
import com.hangox.intellij.forge.model.ForgeSnapshot
import com.hangox.intellij.forge.model.OverallResult
import com.hangox.intellij.forge.model.SessionPlanEvent
import com.hangox.intellij.forge.model.StepStatus
import com.hangox.intellij.forge.model.TerminalJobStatus
import com.hangox.intellij.forge.model.reduce
import java.lang.reflect.Proxy
import java.nio.file.Files
import java.util.concurrent.CompletableFuture
import java.util.concurrent.ConcurrentLinkedQueue
import java.util.concurrent.CountDownLatch
import java.util.concurrent.Future
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicInteger
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertIs
import kotlin.test.assertTrue
import kotlin.test.assertFailsWith

/**
 * §6.15 的 JVM 反证：不只断言 orchestrator 返回值，还把本地事件真实喂进 reducer，检查最终
 * [OverallResult]。否则“返回成功但漏发 reducer 事实”的错误实现也会全绿。
 */
class ForgeOnlineDeploymentOrchestratorTest {

    private fun debugRequest(
        primary: String = "second",
        launch: (IDevice, String) -> OnlineOperationOutcome = { _, _ -> OnlineOperationOutcome(true) },
        attach: (IDevice, String) -> DebugState = { _, _ -> DebugState(DebugPhase.ATTACHED) },
    ) = request(
        targets = listOf(device("first"), device("second")),
        artifacts = listOf(apk()),
        launch = OnlineLaunch.ResolveComponent { _, _ -> "com.example.debug/com.example.Main" },
    ).copy(debug = OnlineDebugTarget(primary, launch, attach))

    @Test
    fun `Debug 安装全部已选设备，仅指定的第二台等待并附加，附加前不得先判成功`() {
        val calls = ConcurrentLinkedQueue<String>()
        val attaching = CountDownLatch(1)
        val release = CountDownLatch(1)
        val request = debugRequest(
            launch = { device, component ->
                calls += "等待 ${device.serialNumber} $component"
                OnlineOperationOutcome(true)
            },
            attach = { device, packageName ->
                calls += "附加 ${device.serialNumber} $packageName"
                attaching.countDown()
                check(release.await(5, TimeUnit.SECONDS))
                DebugState(DebugPhase.ATTACHED)
            },
        )
        val sink = ReducingSink(request.planDeployTargets, debug = true)
        val stage = orchestrator(runner(
            install = { device, _ ->
                calls += "安装 ${device.serialNumber}"
                OnlineOperationOutcome(true)
            },
            launch = { device, _ ->
                calls += "启动 ${device.serialNumber}"
                OnlineOperationOutcome(true)
            },
        )).start(request, sink, LocalStageCancellation()).toCompletableFuture()
        try {
            assertTrue(attaching.await(5, TimeUnit.SECONDS))
            assertFalse(stage.isDone)
            assertEquals(StepStatus.RUNNING, sink.currentSession()!!.debug.status)
            assertEquals(OverallResult.IN_PROGRESS, sink.snapshot.overall)
        } finally {
            release.countDown()
        }
        val outcome = stage.get(5, TimeUnit.SECONDS)
        assertEquals(0, outcome.exitCode)
        assertEquals(OverallResult.SUCCEEDED, sink.snapshot.overall)
        assertEquals(StepStatus.SUCCEEDED, sink.currentSession()!!.debug.status)
        assertEquals(listOf("安装 first", "启动 first"), calls.filter { "first" in it })
        assertEquals(
            listOf("安装 second", "等待 second com.example.debug/com.example.Main", "附加 second com.example.debug"),
            calls.filter { "second" in it },
        )
    }

    @Test
    fun `Debug 未选中的设备以及跳过启动都必须在安装前阻断`() {
        val installs = AtomicInteger()
        val orchestrator = orchestrator(runner(install = { _, _ ->
            installs.incrementAndGet()
            OnlineOperationOutcome(true)
        }))
        listOf(debugRequest("other"), debugRequest().copy(launch = OnlineLaunch.Skip)).forEach { request ->
            val result = orchestrator.start(
                request, ReducingSink(request.planDeployTargets, debug = true), LocalStageCancellation(),
            ).toCompletableFuture().get(5, TimeUnit.SECONDS)
            assertIs<OnlineDeploymentOutcome.Blocked>(result)
        }
        assertEquals(0, installs.get())
    }

    @Test
    fun `Debug 超时、异常和非终态回调不得把启动成功认成调试成功或清除恢复记录`() {
        val cases = listOf<Pair<String, () -> DebugState>>(
            DEBUG_CLIENT_TIMEOUT to { DebugState(DebugPhase.TIMEOUT, DEBUG_CLIENT_TIMEOUT) },
            DEBUG_ATTACH_FAILED to { error("JDWP 连接失败") },
            DEBUG_ATTACH_FAILED to { DebugState(DebugPhase.ATTACHING) },
        )
        for ((code, result) in cases) {
            val request = debugRequest(attach = { _, _ -> result() })
            val sink = ReducingSink(request.planDeployTargets, debug = true)
            val diagnostics = ConcurrentLinkedQueue<String>()
            val outcome = orchestrator().start(request, sink, LocalStageCancellation(), diagnostics::add)
                .toCompletableFuture().get(5, TimeUnit.SECONDS)
            assertTrue(diagnostics.any { "second" in it && code in it && "失败" in it })
            assertEquals(1, outcome.exitCode)
            assertEquals(OverallResult.PARTIAL_FAILURE, sink.snapshot.overall)
            assertEquals(StepStatus.SUCCEEDED, sink.deviceStep("second", DeviceStep.LAUNCH))
            assertEquals(TerminalJobStatus.SUCCEEDED, sink.currentSession()!!.remote.terminal)
            assertEquals(StepStatus.FAILED, sink.currentSession()!!.debug.status)
            assertEquals(code, sink.currentSession()!!.debug.code)
            com.hangox.intellij.forge.run.finalizeOnlineDeployment(outcome) { error("附加失败时不能清除恢复记录") }
        }
    }

    @Test
    fun `Debug 启动失败不再尝试附加，另一台设备正常启动`() {
        val attaches = AtomicInteger()
        val request = debugRequest(
            launch = { _, _ -> OnlineOperationOutcome(false, "无法启动 Activity") },
            attach = { _, _ -> attaches.incrementAndGet(); DebugState(DebugPhase.ATTACHED) },
        )
        val sink = ReducingSink(request.planDeployTargets, debug = true)
        val outcome = orchestrator().start(request, sink, LocalStageCancellation())
            .toCompletableFuture().get(5, TimeUnit.SECONDS)
        assertEquals(0, attaches.get())
        assertEquals(1, outcome.exitCode)
        assertEquals(OverallResult.PARTIAL_FAILURE, sink.snapshot.overall)
        assertEquals(StepStatus.SUCCEEDED, sink.deviceStep("first", DeviceStep.LAUNCH))
        assertEquals(StepStatus.FAILED, sink.deviceStep("second", DeviceStep.LAUNCH))
        assertEquals(StepStatus.SKIPPED, sink.currentSession()!!.debug.status)
    }

    @Test
    fun `等待调试器期间 Stop 中断附加并走本地取消终态`() {
        val attaching = CountDownLatch(1)
        val request = debugRequest(attach = { _, _ ->
            attaching.countDown()
            Thread.sleep(10_000)
            DebugState(DebugPhase.ATTACHED)
        })
        val sink = ReducingSink(request.planDeployTargets, debug = true)
        val cancellation = LocalStageCancellation()
        val stage = orchestrator().start(request, sink, cancellation).toCompletableFuture()
        assertTrue(attaching.await(5, TimeUnit.SECONDS))
        assertTrue(cancellation.cancel())
        assertIs<OnlineDeploymentOutcome.Cancelled>(stage.get(5, TimeUnit.SECONDS))
        assertEquals(OverallResult.LOCAL_DEPLOYMENT_ABORTED, sink.snapshot.overall)
        assertEquals(StepStatus.SKIPPED, sink.currentSession()!!.debug.status)
        assertEquals(TerminalJobStatus.SUCCEEDED, sink.currentSession()!!.remote.terminal)
    }

    @Test
    fun `applicationIdProvider 缺失时使用唯一 APK 合成匹配 ID，不再静默跳过部署`() {
        val fallback = com.hangox.intellij.forge.context.apkLocatorApplicationId(null)
        assertEquals(com.hangox.intellij.forge.context.FORGE_SINGLE_APK_APPLICATION_ID, fallback)
        assertEquals(
            "com.example.real",
            com.hangox.intellij.forge.context.apkLocatorApplicationId("com.example.real"),
        )
    }

    @Test
    fun `在线设备的 launch gate 不支持必须是可见错误，不能压成 null 真空成功`() {
        val unsupported = com.hangox.intellij.forge.run.OnlineDeploymentEligibility.Unsupported(
            "Deep Link 暂不支持",
        )
        val error = assertFailsWith<com.intellij.execution.ExecutionException> {
            com.hangox.intellij.forge.run.activateOnlineDeployment(unsupported)
        }
        assertTrue(error.message.orEmpty().contains("部署未执行"))
        assertTrue(error.message.orEmpty().contains("Deep Link"))
        assertEquals(
            null,
            com.hangox.intellij.forge.run.activateOnlineDeployment(
                com.hangox.intellij.forge.run.OnlineDeploymentEligibility.NotRequested,
            ),
            "只有用户确实未请求部署时，空 plan 才能表示成功侧 not-applicable",
        )
    }

    @Test
    fun `完整成功 contract 拒绝 empty PENDING 与 install SKIPPED，不能据此清 recovery`() {
        val clearCalls = AtomicInteger(0)
        val invalidOutcomes = listOf(
            OnlineDeploymentOutcome.Installed(emptyList()),
            OnlineDeploymentOutcome.Installed(
                listOf(DeviceDeployResult("pending", StepStatus.PENDING, null, StepStatus.PENDING, null)),
            ),
            OnlineDeploymentOutcome.Installed(
                listOf(DeviceDeployResult("skipped", StepStatus.SKIPPED, null, StepStatus.SKIPPED, null)),
            ),
        )
        invalidOutcomes.forEach { outcome ->
            assertEquals(1, outcome.exitCode)
            assertFalse(outcome.fullySucceeded)
            assertEquals(
                1,
                com.hangox.intellij.forge.run.finalizeOnlineDeployment(outcome) { clearCalls.incrementAndGet() },
            )
        }
        assertEquals(0, clearCalls.get())
    }

    @Test
    fun `NotRequested 的 build-only 成功清 recovery，失败仍保留`() {
        val clearCalls = AtomicInteger(0)
        assertEquals(0, com.hangox.intellij.forge.run.finalizeNotRequestedExecution(0) {
            clearCalls.incrementAndGet()
        })
        assertEquals(1, clearCalls.get())
        assertEquals(19, com.hangox.intellij.forge.run.finalizeNotRequestedExecution(19) {
            clearCalls.incrementAndGet()
        })
        assertEquals(1, clearCalls.get())
    }

    @Test
    fun `请求安装时 source selector 三类缺口都必须 Unsupported 并显示 reason`() {
        val reasons = listOf(
            com.hangox.intellij.forge.run.requestedDeploymentSourceUnsupportedReason(
                source = null,
                sourceKind = null,
            ),
            com.hangox.intellij.forge.run.requestedDeploymentSourceUnsupportedReason(
                source = com.hangox.intellij.forge.run.SourceConfigRef("GradleRunConfigurationType", "tasks"),
                sourceKind = com.hangox.intellij.forge.context.SourceConfigKind.GRADLE,
            ),
            com.hangox.intellij.forge.run.selectedTargetsUnsupportedReason(0, 0),
            com.hangox.intellij.forge.run.selectedTargetsUnsupportedReason(2, 1),
        )
        reasons.forEach { reason ->
            assertTrue(!reason.isNullOrBlank())
            val error = assertFailsWith<com.intellij.execution.ExecutionException> {
                com.hangox.intellij.forge.run.activateOnlineDeployment(
                    com.hangox.intellij.forge.run.OnlineDeploymentEligibility.Unsupported(reason!!),
                )
            }
            assertTrue(error.message.orEmpty().contains(reason))
            assertTrue(error.message.orEmpty().contains("部署未执行"))
        }
    }

    @Test
    fun `project replacement 封闭 Future 注册并等待真实 termination`() {
        val cancellation = LocalStageCancellation()
        val terminated = java.util.concurrent.atomic.AtomicBoolean(false)
        val cancelCalls = AtomicInteger(0)
        val future = object : Future<Unit> {
            override fun cancel(mayInterruptIfRunning: Boolean): Boolean {
                cancelCalls.incrementAndGet()
                return true
            }
            override fun isCancelled(): Boolean = cancelCalls.get() > 0
            override fun isDone(): Boolean = isCancelled
            override fun get(): Unit = Unit
            override fun get(timeout: Long, unit: TimeUnit): Unit = Unit
        }
        cancellation.register(future) { terminated.get() }

        val termination = cancellation.cancelAndPreventRegistration().toCompletableFuture()
        assertEquals(1, cancelCalls.get())
        assertFalse(termination.isDone, "Future canceled 不等于 worker 真正终止")
        assertFailsWith<IllegalStateException> {
            cancellation.register(CompletableFuture<Unit>()) { true }
        }

        terminated.set(true)
        assertTrue(cancellation.finish())
        assertTrue(termination.isDone)
    }

    @Test
    fun `A层——空 targets 必阻断，不能让 0 等于 0 冒充全部成功`() {
        val result = orchestrator().start(
            request = request(emptyList(), artifacts = listOf(apk())),
            sink = ReducingSink(emptyList()),
            cancellation = LocalStageCancellation(),
        ).toCompletableFuture().get(5, TimeUnit.SECONDS)

        val blocked = assertIs<OnlineDeploymentOutcome.Blocked>(result)
        assertTrue(blocked.reason.contains("未选择"))
    }

    @Test
    fun `A层——installApk=false 必阻断且原因指向错误调用方`() {
        val device = device("s1")
        val result = orchestrator().start(
            request = request(listOf(device), artifacts = listOf(apk()), installApk = false),
            sink = ReducingSink(listOf("s1")),
            cancellation = LocalStageCancellation(),
        ).toCompletableFuture().get(5, TimeUnit.SECONDS)

        val blocked = assertIs<OnlineDeploymentOutcome.Blocked>(result)
        assertTrue(blocked.reason.contains("未启用 APK 安装"))
    }

    @Test
    fun `A层——installParallelism 小于 1 必阻断`() {
        val device = device("s1")
        val result = orchestrator().start(
            request = request(listOf(device), artifacts = listOf(apk()), parallelism = 0),
            sink = ReducingSink(listOf("s1")),
            cancellation = LocalStageCancellation(),
        ).toCompletableFuture().get(5, TimeUnit.SECONDS)

        val blocked = assertIs<OnlineDeploymentOutcome.Blocked>(result)
        assertTrue(blocked.reason.contains("必须 ≥ 1"))
    }

    @Test
    fun `A层——重复 serial 必须先去重，不能同一设备安装两次`() {
        val duplicated = listOf(device("s1"), device("s1"))
        val result = orchestrator().start(
            request = request(duplicated, planned = listOf("s1", "s1"), artifacts = listOf(apk())),
            sink = ReducingSink(listOf("s1", "s1")),
            cancellation = LocalStageCancellation(),
        ).toCompletableFuture().get(5, TimeUnit.SECONDS)

        val blocked = assertIs<OnlineDeploymentOutcome.Blocked>(result)
        assertTrue(blocked.reason.contains("去重"))
    }

    @Test
    fun `key断言——plan 与 runtime serial 不同源时立即失败，不进入永久 IN_PROGRESS`() {
        val error = assertFailsWith<IllegalStateException> {
            orchestrator().start(
                request = request(listOf(device("runtime")), planned = listOf("selector-id"), artifacts = listOf(apk())),
                sink = ReducingSink(listOf("selector-id")),
                cancellation = LocalStageCancellation(),
            )
        }
        assertTrue(error.message.orEmpty().contains("plan.deployTargets"))
    }

    @Test
    fun `B层——没有 APK 为每台设备写 INSTALL FAILED，最终 OverallResult 是 PARTIAL_FAILURE`() {
        val sink = ReducingSink(listOf("s1"))
        val result = orchestrator().start(
            request = request(listOf(device("s1")), artifacts = emptyList()),
            sink = sink,
            cancellation = LocalStageCancellation(),
        ).toCompletableFuture().get(5, TimeUnit.SECONDS)

        assertIs<OnlineDeploymentOutcome.Failed>(result)
        assertTrue("产物路径" in result.reason && "一个 APK" in result.reason)
        assertEquals(OverallResult.PARTIAL_FAILURE, sink.snapshot.overall)
        assertEquals(StepStatus.SKIPPED, sink.deviceStep("s1", DeviceStep.BOOT))
        assertEquals(StepStatus.FAILED, sink.deviceStep("s1", DeviceStep.INSTALL))
        assertEquals(StepStatus.SKIPPED, sink.deviceStep("s1", DeviceStep.LAUNCH))
        assertTrue(sink.events.filterIsInstance<DeviceStepResultEvent>().any { it.code == NO_APK })
    }

    @Test
    fun `B层——artifact 失败必须覆盖 plan 中每个 target 的完整三步骤`() {
        val sink = ReducingSink(listOf("s1", "s2"))
        val result = orchestrator().start(
            request = request(listOf(device("s1"), device("s2")), artifacts = emptyList()),
            sink = sink,
            cancellation = LocalStageCancellation(),
        ).toCompletableFuture().get(5, TimeUnit.SECONDS)

        assertIs<OnlineDeploymentOutcome.Failed>(result)
        assertEquals(setOf("s1", "s2"), sink.snapshot.session!!.devices.devices.keys)
        for (serial in listOf("s1", "s2")) {
            val deployment = sink.snapshot.session!!.devices.devices.getValue(serial)
            assertTrue(deployment.allSettled(), "$serial 的 boot/install/launch 必须全部终态")
            assertEquals(StepStatus.SKIPPED, deployment.boot)
            assertEquals(StepStatus.FAILED, deployment.install)
            assertEquals(StepStatus.SKIPPED, deployment.launch)
        }
        assertEquals(OverallResult.PARTIAL_FAILURE, sink.snapshot.overall)
    }

    @Test
    fun `B层——多个 APK 产生 chooser 错误码，不得任选第一个安装`() {
        val installs = AtomicInteger(0)
        val sink = ReducingSink(listOf("s1"))
        val result = orchestrator(runner(install = { _, _ ->
            installs.incrementAndGet()
            OnlineOperationOutcome(true)
        })).start(
            request = request(listOf(device("s1")), artifacts = listOf(apk(), apk())),
            sink = sink,
            cancellation = LocalStageCancellation(),
        ).toCompletableFuture().get(5, TimeUnit.SECONDS)

        assertIs<OnlineDeploymentOutcome.Failed>(result)
        assertTrue("产物路径" in result.reason && "一个 APK" in result.reason)
        assertEquals(0, installs.get())
        assertEquals(OverallResult.PARTIAL_FAILURE, sink.snapshot.overall)
        assertTrue(sink.events.filterIsInstance<DeviceStepResultEvent>().any {
            it.code == MULTIPLE_APKS_NEED_CHOOSER
        })
    }

    @Test
    fun `B层——APK 本地路径缺失产生 ARTIFACT_LOCAL_MISSING`() {
        val missing = ArtifactRef(0, "missing.apk", "missing.apk", "/tmp/forge-04a-does-not-exist.apk", "sha")
        val sink = ReducingSink(listOf("s1"))
        val result = orchestrator().start(
            request = request(listOf(device("s1")), artifacts = listOf(missing)),
            sink = sink,
            cancellation = LocalStageCancellation(),
        ).toCompletableFuture().get(5, TimeUnit.SECONDS)

        assertIs<OnlineDeploymentOutcome.Failed>(result)
        assertEquals(OverallResult.PARTIAL_FAILURE, sink.snapshot.overall)
        assertTrue(sink.events.filterIsInstance<DeviceStepResultEvent>().any {
            it.code == ARTIFACT_LOCAL_MISSING
        })
    }

    @Test
    fun `SKIPPED完整性——漏发 launch 时 overall 永远不成立，补 SKIPPED 后才成功`() {
        val sink = ReducingSink(listOf("s1"))
        sink.ingest(DeviceStepResultEvent("s1", DeviceStep.BOOT, StepStatus.SKIPPED))
        sink.ingest(DeviceStepResultEvent("s1", DeviceStep.INSTALL, StepStatus.SUCCEEDED))

        assertEquals(OverallResult.IN_PROGRESS, sink.snapshot.overall)
        sink.ingest(DeviceStepResultEvent("s1", DeviceStep.LAUNCH, StepStatus.SKIPPED))
        assertEquals(OverallResult.SUCCEEDED, sink.snapshot.overall)
    }

    @Test
    fun `两设备结果独立——一台失败不覆盖另一台成功，overall 为 PARTIAL_FAILURE`() {
        val sink = ReducingSink(listOf("s1", "s2"))
        val result = orchestrator(runner(install = { target, _ ->
            if (target.serialNumber == "s1") OnlineOperationOutcome(false, "INSTALL_FAILED_TEST")
            else OnlineOperationOutcome(true)
        })).start(
            request = request(listOf(device("s1"), device("s2")), artifacts = listOf(apk())),
            sink = sink,
            cancellation = LocalStageCancellation(),
        ).toCompletableFuture().get(5, TimeUnit.SECONDS)

        val installed = assertIs<OnlineDeploymentOutcome.Installed>(result)
        assertEquals(2, installed.devices.size)
        assertEquals(OverallResult.PARTIAL_FAILURE, sink.snapshot.overall)
        assertEquals(setOf("s1", "s2"), sink.snapshot.session!!.devices.devices.keys)
        assertEquals(StepStatus.SKIPPED, sink.deviceStep("s1", DeviceStep.BOOT))
        assertEquals(StepStatus.SKIPPED, sink.deviceStep("s2", DeviceStep.BOOT))
        assertEquals(StepStatus.FAILED, sink.deviceStep("s1", DeviceStep.INSTALL))
        assertEquals(StepStatus.SUCCEEDED, sink.deviceStep("s2", DeviceStep.INSTALL))
        assertEquals(StepStatus.SKIPPED, sink.deviceStep("s1", DeviceStep.LAUNCH))
        assertEquals(StepStatus.SKIPPED, sink.deviceStep("s2", DeviceStep.LAUNCH))
        assertTrue(sink.snapshot.session!!.devices.devices.values.all { it.allSettled() })
    }

    @Test
    fun `Default或Specific resolver 产出的 component 会真实交给 launch，最终 overall 成功`() {
        val launchedComponents = mutableListOf<String>()
        val sink = ReducingSink(listOf("s1"))
        val launch = OnlineLaunch.ResolveComponent { target, _ -> "pkg/${target.serialNumber}Activity" }
        val result = orchestrator(runner(launch = { _, component ->
            launchedComponents += component
            OnlineOperationOutcome(true)
        })).start(
            request = request(listOf(device("s1")), artifacts = listOf(apk()), launch = launch),
            sink = sink,
            cancellation = LocalStageCancellation(),
        ).toCompletableFuture().get(5, TimeUnit.SECONDS)

        assertIs<OnlineDeploymentOutcome.Installed>(result)
        assertEquals(listOf("pkg/s1Activity"), launchedComponents)
        assertEquals(OverallResult.SUCCEEDED, sink.snapshot.overall)
    }

    @Test
    fun `C层——runner 异常也补齐失败事实并完成 stage，不让 handler 永远 active`() {
        val sink = ReducingSink(listOf("s1"))
        val future = orchestrator(runner(install = { _, _ -> error("boom") })).start(
            request = request(listOf(device("s1")), artifacts = listOf(apk())),
            sink = sink,
            cancellation = LocalStageCancellation(),
        ).toCompletableFuture()

        val result = future.get(5, TimeUnit.SECONDS)
        assertTrue(future.isDone, "异常路径必须完成 CompletionStage")
        assertIs<OnlineDeploymentOutcome.Installed>(result)
        assertEquals(1, result.exitCode)
        assertEquals(OverallResult.PARTIAL_FAILURE, sink.snapshot.overall)
        assertEquals(StepStatus.FAILED, sink.deviceStep("s1", DeviceStep.INSTALL))
        assertEquals(StepStatus.SKIPPED, sink.deviceStep("s1", DeviceStep.LAUNCH))
    }

    @Test
    fun `C层——executor 拒绝任务也补齐失败事实并完成 stage`() {
        val sink = ReducingSink(listOf("s1"))
        val rejectedExecutor = java.util.concurrent.Executors.newSingleThreadExecutor().apply { shutdown() }
        val future = ForgeOnlineDeploymentOrchestrator(
            runner = runner(),
            executorFactory = { rejectedExecutor },
        ).start(
            request = request(listOf(device("s1")), artifacts = listOf(apk())),
            sink = sink,
            cancellation = LocalStageCancellation(),
        ).toCompletableFuture()

        val result = future.get(5, TimeUnit.SECONDS)
        assertTrue(future.isDone)
        assertIs<OnlineDeploymentOutcome.Failed>(result)
        assertEquals(OverallResult.PARTIAL_FAILURE, sink.snapshot.overall)
        assertEquals(StepStatus.FAILED, sink.deviceStep("s1", DeviceStep.INSTALL))
        assertEquals(StepStatus.SKIPPED, sink.deviceStep("s1", DeviceStep.LAUNCH))
    }

    @Test
    fun `四类 B-C 异常矩阵都必须补齐两台设备完整事实`() {
        data class FailureCase(
            val name: String,
            val createOrchestrator: () -> ForgeOnlineDeploymentOrchestrator,
            val artifacts: () -> List<ArtifactRef>,
        )
        val cases = listOf(
            FailureCase("multiple-apks", { orchestrator() }, { listOf(apk(), apk()) }),
            FailureCase("local-path-missing", { orchestrator() }, {
                listOf(ArtifactRef(0, "missing.apk", "missing.apk", "/tmp/forge-04a-matrix-missing.apk", "sha"))
            }),
            FailureCase("executor-reject", {
                val rejected = java.util.concurrent.Executors.newSingleThreadExecutor().apply { shutdown() }
                ForgeOnlineDeploymentOrchestrator(runner(), executorFactory = { rejected })
            }, { listOf(apk()) }),
            FailureCase("runner-exception", {
                orchestrator(runner(install = { _, _ -> error("matrix boom") }))
            }, { listOf(apk()) }),
        )

        for (case in cases) {
            val sink = ReducingSink(listOf("s1", "s2"))
            val outcome = case.createOrchestrator().start(
                request = request(listOf(device("s1"), device("s2")), artifacts = case.artifacts()),
                sink = sink,
                cancellation = LocalStageCancellation(),
            ).toCompletableFuture().get(5, TimeUnit.SECONDS)

            assertEquals(1, outcome.exitCode, case.name)
            assertEquals(OverallResult.PARTIAL_FAILURE, sink.snapshot.overall, case.name)
            assertEquals(setOf("s1", "s2"), sink.snapshot.session!!.devices.devices.keys, case.name)
            for (serial in listOf("s1", "s2")) {
                val deployment = sink.snapshot.session!!.devices.devices.getValue(serial)
                assertTrue(deployment.allSettled(), "${case.name}: $serial 必须三步骤终态")
                assertEquals(StepStatus.SKIPPED, deployment.boot, case.name)
                assertEquals(StepStatus.FAILED, deployment.install, case.name)
                assertEquals(StepStatus.SKIPPED, deployment.launch, case.name)
            }
        }
    }

    @Test
    fun `取消早于 Future 注册——register 后复查并 cancel，runner 不得执行`() {
        val installs = AtomicInteger(0)
        val cancellation = LocalStageCancellation()
        assertTrue(cancellation.cancel())
        val sink = ReducingSink(listOf("s1"))

        val result = orchestrator(runner(install = { _, _ ->
            installs.incrementAndGet()
            OnlineOperationOutcome(true)
        })).start(
            request = request(listOf(device("s1")), artifacts = listOf(apk())),
            sink = sink,
            cancellation = cancellation,
        ).toCompletableFuture().get(5, TimeUnit.SECONDS)

        assertEquals(0, installs.get())
        assertIs<OnlineDeploymentOutcome.Cancelled>(result)
        assertEquals(OverallResult.LOCAL_DEPLOYMENT_ABORTED, sink.snapshot.overall)
    }

    @Test
    fun `取消中的 install 忽略 interrupt 时 stage 保持未完成，直到 worker 真正退出`() {
        val started = CountDownLatch(1)
        val release = CountDownLatch(1)
        val cancellation = LocalStageCancellation()
        val sink = ReducingSink(listOf("s1"))
        val future = orchestrator(runner(install = { _, _ ->
            started.countDown()
            while (true) {
                try {
                    release.await()
                    break
                } catch (_: InterruptedException) {
                    // 模拟 ddmlib 阻塞 socket IO 忽略 interrupt。
                }
            }
            OnlineOperationOutcome(true)
        })).start(
            request = request(listOf(device("s1")), artifacts = listOf(apk())),
            sink = sink,
            cancellation = cancellation,
        ).toCompletableFuture()

        assertTrue(started.await(5, TimeUnit.SECONDS))
        assertTrue(cancellation.cancel())
        Thread.sleep(100)
        assertFalse(future.isDone, "Future.cancel(true) 标成 done 不等于 worker 已退出，handler 必须继续 active")

        release.countDown()
        assertIs<OnlineDeploymentOutcome.Cancelled>(future.get(5, TimeUnit.SECONDS))
        assertEquals(OverallResult.LOCAL_DEPLOYMENT_ABORTED, sink.snapshot.overall)
    }

    @Test
    fun `全部 install 已完成后的晚到 Stop 不改写成功`() {
        val cancellation = LocalStageCancellation()
        val sink = ReducingSink(listOf("s1"))
        val future = orchestrator().start(
            request = request(listOf(device("s1")), artifacts = listOf(apk())),
            sink = sink,
            cancellation = cancellation,
        ).toCompletableFuture()

        assertIs<OnlineDeploymentOutcome.Installed>(future.get(5, TimeUnit.SECONDS))
        assertFalse(cancellation.cancel(), "全部 worker 已结束后 Stop 应是 no-op")
        assertEquals(OverallResult.SUCCEEDED, sink.snapshot.overall)
    }

    @Test
    fun `Future cancel 抛异常也不能跳过其它取消动作或向调用方抛出`() {
        val cancellation = LocalStageCancellation()
        val secondCanceled = AtomicInteger(0)
        cancellation.register(throwingCancelFuture()) { false }
        cancellation.register(object : CompletableFuture<Unit>() {
            override fun cancel(mayInterruptIfRunning: Boolean): Boolean {
                secondCanceled.incrementAndGet()
                return super.cancel(mayInterruptIfRunning)
            }
        }) { false }
        cancellation.sealRegistrations()

        assertTrue(cancellation.cancel())
        assertEquals(1, secondCanceled.get(), "一个 Future.cancel 抛错不能阻断后续 Future")
    }

    private fun orchestrator(runner: OnlineDeviceRunner = runner()) =
        ForgeOnlineDeploymentOrchestrator(runner)

    private fun runner(
        install: (IDevice, String) -> OnlineOperationOutcome = { _, _ -> OnlineOperationOutcome(true) },
        launch: (IDevice, String) -> OnlineOperationOutcome = { _, _ -> OnlineOperationOutcome(true) },
    ) = object : OnlineDeviceRunner {
        override fun install(device: IDevice, apkPath: String): OnlineOperationOutcome = install(device, apkPath)
        override fun launch(device: IDevice, component: String): OnlineOperationOutcome = launch(device, component)
    }

    private fun request(
        targets: List<IDevice>,
        planned: List<String> = targets.map { it.serialNumber },
        artifacts: List<ArtifactRef>,
        installApk: Boolean = true,
        parallelism: Int = 3,
        launch: OnlineLaunch = OnlineLaunch.Skip,
    ) = OnlineDeploymentRequest(
        targets = targets,
        planDeployTargets = planned,
        artifacts = artifacts,
        installApk = installApk,
        installParallelism = parallelism,
        launch = launch,
    )

    private fun apk(): ArtifactRef {
        val path = Files.createTempFile("forge-04a-", ".apk")
        path.toFile().deleteOnExit()
        return ArtifactRef(0, path.fileName.toString(), path.fileName.toString(), path.toString(), "sha")
    }

    private fun device(serial: String): IDevice = Proxy.newProxyInstance(
        IDevice::class.java.classLoader,
        arrayOf(IDevice::class.java),
    ) { proxy, method, args ->
        when (method.name) {
            "getSerialNumber" -> serial
            "isOnline" -> true
            "toString" -> "FakeDevice($serial)"
            "hashCode" -> System.identityHashCode(proxy)
            "equals" -> proxy === args?.firstOrNull()
            else -> primitiveDefault(method.returnType)
        }
    } as IDevice

    private fun primitiveDefault(type: Class<*>): Any? = when (type) {
        java.lang.Boolean.TYPE -> false
        java.lang.Byte.TYPE -> 0.toByte()
        java.lang.Short.TYPE -> 0.toShort()
        java.lang.Integer.TYPE -> 0
        java.lang.Long.TYPE -> 0L
        java.lang.Float.TYPE -> 0f
        java.lang.Double.TYPE -> 0.0
        java.lang.Character.TYPE -> '\u0000'
        else -> null
    }

    private fun throwingCancelFuture() = object : Future<Unit> {
        override fun cancel(mayInterruptIfRunning: Boolean): Boolean = error("cancel boom")
        override fun isCancelled(): Boolean = false
        override fun isDone(): Boolean = false
        override fun get(): Unit = Unit
        override fun get(timeout: Long, unit: TimeUnit): Unit = Unit
    }

    private class ReducingSink(planSerials: List<String>, debug: Boolean = false) : ForgeProjectService.ExecutionEventSink {
        val events = mutableListOf<ForgeEvent>()
        var snapshot: ForgeSnapshot = reduce(
            EMPTY_SNAPSHOT,
            SessionPlanEvent(pullRequired = true, deployTargets = planSerials, debugRequired = debug),
        ).snapshot
            private set

        init {
            snapshot = reduce(
                snapshot,
                CompletedEvent(
                    jobId = null,
                    jobStatus = TerminalJobStatus.SUCCEEDED,
                    exitCode = 0,
                    durationMs = 1,
                ),
            ).snapshot
        }

        // 生产 ForgeProjectService.ingestScoped 是 @Synchronized；fake 必须保持同一串行语义，
        // 否则两台设备并发 reduce 会丢更新，把测试探针自己的竞态误报成产品缺陷。
        @Synchronized
        override fun ingest(event: ForgeEvent) {
            events += event
            snapshot = reduce(snapshot, event).snapshot
        }

        @Synchronized
        override fun currentSession() = snapshot.session

        fun deviceStep(serial: String, step: DeviceStep): StepStatus = when (step) {
            DeviceStep.BOOT -> snapshot.session!!.devices.devices.getValue(serial).boot
            DeviceStep.INSTALL -> snapshot.session!!.devices.devices.getValue(serial).install
            DeviceStep.LAUNCH -> snapshot.session!!.devices.devices.getValue(serial).launch
        }
    }
}
