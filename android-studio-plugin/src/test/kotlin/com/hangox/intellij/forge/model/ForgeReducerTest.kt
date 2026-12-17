package com.hangox.intellij.forge.model

import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertNull
import kotlin.test.assertTrue

/**
 * ADR-03 总体结果 reducer 的正反对照测试（G4 + 12-实现ADR §3.3 全表）。
 *
 * 每个「必须得到」都配「禁止得到」的反证——尤其 ARTIFACT_FAILED 与 SUCCEEDED/BUILD_FAILED
 * 的判据两两不相交：远程 succeeded 且 exitCode!=0 只能解释成 pull 失败，远程 failed 不触碰
 * 产物层、产物失败不改写远程维度。
 */
class ForgeReducerTest {

    // ── 辅助：把一串事件喂进 reducer，返回终态快照 ──

    private fun run(vararg events: ForgeEvent): ForgeSnapshot {
        var snapshot = EMPTY_SNAPSHOT
        for (event in events) {
            snapshot = reduce(snapshot, event).snapshot
        }
        return snapshot
    }

    private fun plan(pullRequired: Boolean = true, deployTargets: List<String> = emptyList(), debugRequired: Boolean = false) =
        SessionPlanEvent(pullRequired, deployTargets, debugRequired)

    private fun completed(status: TerminalJobStatus, exitCode: Long = 0L) =
        CompletedEvent(jobId = "job_1", jobStatus = status, exitCode = exitCode, durationMs = 1000L)

    @Test
    fun `本地执行失败不覆盖远端终态、产物失败和取消结果`() {
        val local = LocalExecutionFailedEvent("连接中断")
        assertEquals(OverallResult.BUILD_FAILED, run(plan(), completed(TerminalJobStatus.FAILED), local).overall)
        assertEquals(OverallResult.ARTIFACT_FAILED, run(plan(), completed(TerminalJobStatus.SUCCEEDED, 3), local).overall)
        assertEquals(OverallResult.CANCEL_UNCONFIRMED, run(plan(), RemoteCancelUnconfirmedEvent("job_1"), local).overall)
        assertEquals(OverallResult.CANCELED, run(plan(), completed(TerminalJobStatus.CANCELED), local).overall)
        val afterSuccess = run(plan(deployTargets = listOf("phone")), completed(TerminalJobStatus.SUCCEEDED), local)
        assertEquals(OverallResult.LOCAL_EXECUTION_FAILED, afterSuccess.overall)
        assertEquals(TerminalJobStatus.SUCCEEDED, afterSuccess.session?.remote?.terminal)
        assertTrue(afterSuccess.session!!.artifacts.completed)
    }

    @Test
    fun `本轮本地失败只通知一次，下一次重试不继承失败原因`() {
        val start = reduce(EMPTY_SNAPSHOT, ScopedForgeEvent(7, plan().copy(executionGeneration = 7))).snapshot
        val failed = ScopedForgeEvent(7, LocalExecutionFailedEvent("连接中断"))
        val first = reduce(start, failed)
        assertTrue(first.terminalNotified)
        assertEquals(OverallResult.LOCAL_EXECUTION_FAILED, first.snapshot.overall)
        assertFalse(reduce(first.snapshot, failed).terminalNotified)
        val retry = reduce(first.snapshot, ScopedForgeEvent(8, plan().copy(executionGeneration = 8))).snapshot
        assertEquals(OverallResult.IN_PROGRESS, retry.overall)
        assertNull(retry.session?.localFailure)
        assertEquals(retry, reduce(retry, failed).snapshot)
    }

    // ── BUILD_FAILED ──

    @Test
    fun `远程 failed 零设备动作 → BUILD_FAILED，不得是 PARTIAL_FAILURE`() {
        val s = run(plan(pullRequired = true), completed(TerminalJobStatus.FAILED, exitCode = 1L))
        assertEquals(OverallResult.BUILD_FAILED, s.overall)
    }

    @Test
    fun `远程 expired → BUILD_FAILED`() {
        val s = run(plan(), completed(TerminalJobStatus.EXPIRED, exitCode = 1L))
        assertEquals(OverallResult.BUILD_FAILED, s.overall)
    }

    @Test
    fun `远程 failed 即使有设备失败事实也不显示 PARTIAL_FAILURE`() {
        val s = run(
            plan(pullRequired = true, deployTargets = listOf("serial_1")),
            completed(TerminalJobStatus.FAILED, exitCode = 1L),
            DeviceStepResultEvent("serial_1", DeviceStep.INSTALL, StepStatus.FAILED, "E_INSTALL"),
        )
        assertEquals(OverallResult.BUILD_FAILED, s.overall)
    }

    // ── CANCELED ──

    @Test
    fun `远端 canceled → CANCELED 且来源为远端`() {
        val s = run(plan(), completed(TerminalJobStatus.CANCELED, exitCode = 1L))
        assertEquals(OverallResult.CANCELED, s.overall)
        assertEquals(CancelSource.REMOTE, s.session?.cancelSource)
    }

    @Test
    fun `本地请求取消且远端确认 canceled → CANCELED 且来源为本地`() {
        val s = run(
            plan(),
            LocalCancelRequestedEvent("job_1"),
            completed(TerminalJobStatus.CANCELED, exitCode = 1L),
        )
        assertEquals(OverallResult.CANCELED, s.overall)
        assertEquals(CancelSource.LOCAL, s.session?.cancelSource)
    }

    // ── ARTIFACT_FAILED（判据唯一性，重点反证）──

    @Test
    fun `远程 succeeded + pull 失败（exitCode!=0）→ ARTIFACT_FAILED，远程维度保持 succeeded`() {
        val s = run(plan(pullRequired = true), completed(TerminalJobStatus.SUCCEEDED, exitCode = 2L))
        assertEquals(OverallResult.ARTIFACT_FAILED, s.overall)
        // 四层事实不被改写：远程维度仍是 succeeded，产物层记 failed。
        val session = s.session ?: error("应有活动会话")
        assertEquals(TerminalJobStatus.SUCCEEDED, session.remote.terminal)
        assertTrue(session.artifacts.failed)
        assertFalse(session.artifacts.completed)
    }

    @Test
    fun `远程 succeeded + pull 成功 + 不要求部署 → SUCCEEDED，不得是 ARTIFACT_FAILED`() {
        val s = run(plan(pullRequired = true), completed(TerminalJobStatus.SUCCEEDED, exitCode = 0L))
        assertEquals(OverallResult.SUCCEEDED, s.overall)
        assertFalse(s.session?.artifacts?.failed ?: error("应有活动会话"))
    }

    @Test
    fun `远程 failed + 产物失败信号 → 仍是 BUILD_FAILED，不是 ARTIFACT_FAILED`() {
        // exitCode!=0 但 jobStatus=failed：产物层不被触碰，总体走 BUILD_FAILED。
        val s = run(plan(pullRequired = true), completed(TerminalJobStatus.FAILED, exitCode = 2L))
        assertEquals(OverallResult.BUILD_FAILED, s.overall)
        assertFalse(s.session?.artifacts?.failed ?: error("应有活动会话"), "远程 failed 不得触碰产物层")
    }

    @Test
    fun `ARTIFACT_FAILED 优先于设备分支：即使已声明部署也不进入 PARTIAL_FAILURE`() {
        val s = run(
            plan(pullRequired = true, deployTargets = listOf("serial_1")),
            completed(TerminalJobStatus.SUCCEEDED, exitCode = 3L),
        )
        assertEquals(OverallResult.ARTIFACT_FAILED, s.overall)
    }

    // ── SUCCEEDED（不要求部署的 Gradle 默认路径）──

    @Test
    fun `远程 succeeded + 不要求 pull 也不要求部署 → SUCCEEDED`() {
        val s = run(plan(pullRequired = false), completed(TerminalJobStatus.SUCCEEDED))
        assertEquals(OverallResult.SUCCEEDED, s.overall)
    }

    // ── SUCCEEDED / PARTIAL_FAILURE（设备部署）──

    private fun device(serial: String, install: StepStatus) = listOf(
        DeviceStepResultEvent(serial, DeviceStep.BOOT, StepStatus.SUCCEEDED),
        DeviceStepResultEvent(serial, DeviceStep.INSTALL, install),
        DeviceStepResultEvent(serial, DeviceStep.LAUNCH, if (install == StepStatus.SUCCEEDED) StepStatus.SUCCEEDED else StepStatus.PENDING),
    )

    @Test
    fun `远程 succeeded + 全部设备成功 → SUCCEEDED`() {
        val events = mutableListOf<ForgeEvent>(plan(pullRequired = false, deployTargets = listOf("s1", "s2")), completed(TerminalJobStatus.SUCCEEDED))
        events += device("s1", StepStatus.SUCCEEDED)
        events += device("s2", StepStatus.SUCCEEDED)
        val s = run(*events.toTypedArray())
        assertEquals(OverallResult.SUCCEEDED, s.overall)
    }

    @Test
    fun `远程 succeeded + 2-3 安装成功 → PARTIAL_FAILURE，不得是 BUILD_FAILED`() {
        val events = mutableListOf<ForgeEvent>(plan(pullRequired = false, deployTargets = listOf("s1", "s2", "s3")), completed(TerminalJobStatus.SUCCEEDED))
        events += device("s1", StepStatus.SUCCEEDED)
        events += device("s2", StepStatus.SUCCEEDED)
        events += device("s3", StepStatus.FAILED)
        val s = run(*events.toTypedArray())
        assertEquals(OverallResult.PARTIAL_FAILURE, s.overall)
        assertEquals(TerminalJobStatus.SUCCEEDED, s.session?.remote?.terminal, "远程成功事实不得被改写")
    }

    @Test
    fun `远程 succeeded + 设备结果未到齐 → 仍 IN_PROGRESS（不提前判成功）`() {
        val events = mutableListOf<ForgeEvent>(plan(pullRequired = false, deployTargets = listOf("s1", "s2")), completed(TerminalJobStatus.SUCCEEDED))
        events += device("s1", StepStatus.SUCCEEDED) // s2 还没结果
        val s = run(*events.toTypedArray())
        assertEquals(OverallResult.IN_PROGRESS, s.overall)
    }

    // ── Debug 失败 → PARTIAL_FAILURE ──

    @Test
    fun `远程 succeeded + Debug attach 失败 → PARTIAL_FAILURE，不得是 BUILD_FAILED`() {
        val s = run(
            plan(pullRequired = false, debugRequired = true),
            completed(TerminalJobStatus.SUCCEEDED),
            DebugResultEvent(StepStatus.FAILED, "E_ATTACH"),
        )
        assertEquals(OverallResult.PARTIAL_FAILURE, s.overall)
        assertEquals(TerminalJobStatus.SUCCEEDED, s.session?.remote?.terminal)
    }

    @Test
    fun `远程 succeeded + Debug suspended → SUCCEEDED`() {
        val s = run(
            plan(pullRequired = false, debugRequired = true),
            completed(TerminalJobStatus.SUCCEEDED),
            DebugResultEvent(StepStatus.SUCCEEDED),
        )
        assertEquals(OverallResult.SUCCEEDED, s.overall)
    }

    // ── 断点命中 enrich（T17 ⑪）：只更新展示信息，不改变 Debug 终态 ──

    @Test
    fun `断点命中 enrich 不改 Debug 终态——SUCCEEDED 仍是 SUCCEEDED`() {
        val s = run(
            plan(pullRequired = false, debugRequired = true),
            completed(TerminalJobStatus.SUCCEEDED),
            DebugResultEvent(StepStatus.SUCCEEDED),
            DebugSuspendEnrichEvent("MainActivity.kt:18"),
        )
        assertEquals(OverallResult.SUCCEEDED, s.overall)
        assertEquals(StepStatus.SUCCEEDED, s.session?.debug?.status, "enrich 不得改 status")
        assertEquals("MainActivity.kt:18", s.session?.debug?.suspendTopFrame)
    }

    @Test
    fun `enrich 为 null 时不清空已有断点信息之外的任何东西、也不改 status`() {
        val s = run(
            plan(pullRequired = false, debugRequired = true),
            completed(TerminalJobStatus.SUCCEEDED),
            DebugResultEvent(StepStatus.SUCCEEDED),
            DebugSuspendEnrichEvent("MainActivity.kt:18"),
            DebugSuspendEnrichEvent(null),
        )
        assertEquals(StepStatus.SUCCEEDED, s.session?.debug?.status)
        assertEquals(null, s.session?.debug?.suspendTopFrame)
    }

    // ── CANCEL_UNCONFIRMED ──

    @Test
    fun `本地取消但远端取消失败 → CANCEL_UNCONFIRMED 保留 jobId`() {
        val s = run(
            plan(),
            LocalCancelRequestedEvent("job_1"),
            RemoteCancelUnconfirmedEvent("job_1"),
        )
        assertEquals(OverallResult.CANCEL_UNCONFIRMED, s.overall)
        assertEquals("job_1", s.session?.jobId)
    }

    @Test
    fun `本地取消后远端确认 canceled → CANCELED 而非 CANCEL_UNCONFIRMED`() {
        val s = run(
            plan(),
            LocalCancelRequestedEvent("job_1"),
            RemoteCancelUnconfirmedEvent("job_1"),
            completed(TerminalJobStatus.CANCELED, exitCode = 1L),
        )
        assertEquals(OverallResult.CANCELED, s.overall)
    }

    // ── 中间态 / uncertain ──

    @Test
    fun `尚无终态 → IN_PROGRESS`() {
        val s = run(plan(), JobSubmittedEvent("job_1", JobStatus.WAITING, null, null, null))
        assertEquals(OverallResult.IN_PROGRESS, s.overall)
    }

    @Test
    fun `uncertain 覆盖态不自动判失败 → IN_PROGRESS`() {
        val s = run(
            plan(),
            JobSubmittedEvent("job_1", JobStatus.RUNNING, null, null, null),
            UncertainEvent("job_1", 123L, JobStatus.RUNNING, "run_1"),
        )
        assertEquals(OverallResult.IN_PROGRESS, s.overall)
        assertEquals(123L, s.session?.remote?.uncertainSince)
    }

    // ── 新 job 重置 remote 层（QA 实锤的跨会话泄漏）──

    @Test
    fun `反证——新 job 到达后，上一个 job 的 runnerPhase 不得残留`() {
        // 第一个 job：跑到 image-build，再终态 succeeded——remote 层带了 runnerPhase=IMAGE_BUILD
        // 和 terminal=SUCCEEDED。
        val first = run(
            plan(pullRequired = false),
            JobSubmittedEvent("job_1", JobStatus.WAITING, null, null, null),
            StatusEvent("job_1", JobStatus.RUNNING, RunnerPhase.IMAGE_BUILD, 1000L, null),
            CompletedEvent("job_1", TerminalJobStatus.SUCCEEDED, exitCode = 0L, durationMs = 1000L),
        )
        assertEquals(RunnerPhase.IMAGE_BUILD, first.session?.remote?.runnerPhase)
        assertEquals(TerminalJobStatus.SUCCEEDED, first.session?.remote?.terminal)

        // 第二个 job：queued 事件里根本不含 runnerPhase 字段。笨实现（remote.copy(status=...)）会把
        // 上一个 job 的 runnerPhase/terminal 原样继承——这条反证拦住它。
        val second = run(
            plan(pullRequired = false),
            JobSubmittedEvent("job_1", JobStatus.WAITING, null, null, null),
            StatusEvent("job_1", JobStatus.RUNNING, RunnerPhase.IMAGE_BUILD, 1000L, null),
            CompletedEvent("job_1", TerminalJobStatus.SUCCEEDED, exitCode = 0L, durationMs = 1000L),
            JobSubmittedEvent("job_2", JobStatus.QUEUED, null, 1L, null),
        )

        assertEquals("job_2", second.session?.jobId)
        assertEquals(JobStatus.QUEUED, second.session?.remote?.status)
        assertNull(second.session?.remote?.runnerPhase, "新 job 不得残留上一个 job 的 runnerPhase")
        assertNull(second.session?.remote?.terminal, "新 job 不得残留上一个 job 的 terminal")
    }

    @Test
    fun `反证——run1 以 CANCEL_UNCONFIRMED 结束后 run2 提交，不得被残留标志误判 CANCEL_UNCONFIRMED`() {
        // run 1：Stop 后远端取消失败 → 顶层标志 remoteCancelUnconfirmed=true，overall=CANCEL_UNCONFIRMED。
        val run1 = run(
            plan(pullRequired = false),
            JobSubmittedEvent("job_1", JobStatus.WAITING, null, null, null),
            LocalCancelRequestedEvent("job_1"),
            RemoteCancelUnconfirmedEvent("job_1"),
        )
        assertEquals(OverallResult.CANCEL_UNCONFIRMED, run1.overall)
        assertTrue(run1.session?.remoteCancelUnconfirmed ?: false)

        // run 2：新 job 提交。笨实现（只清 remote 层、不清顶层取消标志）会让 summarize 第41行
        // 立即把全新 run 2 判成 CANCEL_UNCONFIRMED——这条反证拦住它。
        val run2 = run(
            plan(pullRequired = false),
            JobSubmittedEvent("job_1", JobStatus.WAITING, null, null, null),
            LocalCancelRequestedEvent("job_1"),
            RemoteCancelUnconfirmedEvent("job_1"),
            JobSubmittedEvent("job_2", JobStatus.WAITING, null, null, null),
        )

        assertEquals("job_2", run2.session?.jobId)
        assertFalse(run2.session?.remoteCancelUnconfirmed ?: true, "新 job 不得残留 remoteCancelUnconfirmed")
        assertFalse(run2.session?.localCancelRequested ?: true, "新 job 不得残留 localCancelRequested")
        assertEquals(OverallResult.IN_PROGRESS, run2.overall, "run 2 排队中，不得被残留标志误判 CANCEL_UNCONFIRMED")
    }

    @Test
    fun `反证——新 job 重建会话时产物、设备、Debug 层不得残留（幽灵设备或叠加产物）`() {
        val run1 = run(
            plan(pullRequired = false, deployTargets = listOf("s1"), debugRequired = true),
            JobSubmittedEvent("job_1", JobStatus.WAITING, null, null, null),
            ArtifactCompletedEvent("job_1", 0L, "app.apk", "app.apk", "/tmp/app.apk", "sha", ArtifactMode.DELTA, 100L, 0L),
            DeviceStepResultEvent("s1", DeviceStep.INSTALL, StepStatus.SUCCEEDED),
            DebugResultEvent(StepStatus.SUCCEEDED),
        )
        assertEquals(1, run1.session?.artifacts?.verified?.size)
        assertEquals(StepStatus.SUCCEEDED, run1.session?.devices?.devices?.get("s1")?.install)
        assertEquals(StepStatus.SUCCEEDED, run1.session?.debug?.status)

        val run2 = run(
            plan(pullRequired = false, deployTargets = listOf("s1"), debugRequired = true),
            JobSubmittedEvent("job_1", JobStatus.WAITING, null, null, null),
            ArtifactCompletedEvent("job_1", 0L, "app.apk", "app.apk", "/tmp/app.apk", "sha", ArtifactMode.DELTA, 100L, 0L),
            DeviceStepResultEvent("s1", DeviceStep.INSTALL, StepStatus.SUCCEEDED),
            DebugResultEvent(StepStatus.SUCCEEDED),
            JobSubmittedEvent("job_2", JobStatus.WAITING, null, null, null),
        )

        assertTrue(run2.session?.artifacts?.verified?.isEmpty() ?: false, "新 job 不得叠加 run1 的已校验产物")
        assertTrue(run2.session?.devices?.devices?.isEmpty() ?: false, "新 job 不得残留 run1 的幽灵设备")
        assertEquals(StepStatus.PENDING, run2.session?.debug?.status, "新 job 的 Debug 层应回到 PENDING")
    }

    // ── 终态去重 ──

    @Test
    fun `重复同一终态事件不重复触发通知`() {
        var snapshot = EMPTY_SNAPSHOT
        snapshot = reduce(snapshot, plan()).snapshot
        val first = reduce(snapshot, completed(TerminalJobStatus.SUCCEEDED))
        assertTrue(first.terminalNotified, "首次到达终态应通知")

        val second = reduce(first.snapshot, completed(TerminalJobStatus.SUCCEEDED))
        assertFalse(second.terminalNotified, "重复同一终态事件不得再次通知")
        assertEquals(first.snapshot.overall, second.snapshot.overall)
    }

    @Test
    fun `不同的终态各自都要通知——CANCEL_UNCONFIRMED 转换到 CANCELED`() {
        var snapshot = EMPTY_SNAPSHOT
        snapshot = reduce(snapshot, plan()).snapshot
        snapshot = reduce(snapshot, LocalCancelRequestedEvent("job_1")).snapshot
        val unconfirmed = reduce(snapshot, RemoteCancelUnconfirmedEvent("job_1"))
        assertEquals(OverallResult.CANCEL_UNCONFIRMED, unconfirmed.snapshot.overall)
        assertTrue(unconfirmed.terminalNotified, "到达 CANCEL_UNCONFIRMED 应通知")

        // 后续远端确认 canceled：换了一个终态，必须再次通知。
        val canceled = reduce(unconfirmed.snapshot, completed(TerminalJobStatus.CANCELED, exitCode = 1L))
        assertEquals(OverallResult.CANCELED, canceled.snapshot.overall)
        assertTrue(canceled.terminalNotified, "转换到不同的终态 CANCELED 应再次通知")
    }

    // ── execution generation / 本地终态（接线前先钉住迟到事件与用户语义）──

    @Test
    fun `反证——新 generation 已开始但尚未提交新 job 时，旧 CLI设备Debug 事件不得污染新会话`() {
        var snapshot = reduce(
            EMPTY_SNAPSHOT,
            ScopedForgeEvent(
                1L,
                SessionPlanEvent(pullRequired = false, deployTargets = listOf("old-device"), debugRequired = true, executionGeneration = 1L),
            ),
        ).snapshot
        snapshot = reduce(snapshot, ScopedForgeEvent(1L, JobSubmittedEvent("job_old", JobStatus.RUNNING, null, null, null))).snapshot

        snapshot = reduce(
            snapshot,
            ScopedForgeEvent(
                2L,
                SessionPlanEvent(pullRequired = false, deployTargets = listOf("new-device"), debugRequired = true, executionGeneration = 2L),
            ),
        ).snapshot
        val fresh = snapshot

        val staleEvents = listOf<ForgeEvent>(
            StatusEvent("job_old", JobStatus.RUNNING, RunnerPhase.IMAGE_BUILD, 1L, null),
            CompletedEvent("job_old", TerminalJobStatus.SUCCEEDED, 0L, 1L),
            DeviceStepResultEvent("old-device", DeviceStep.INSTALL, StepStatus.SUCCEEDED),
            DebugResultEvent(StepStatus.SUCCEEDED),
        )
        for (event in staleEvents) {
            val step = reduce(snapshot, ScopedForgeEvent(1L, event))
            assertEquals(fresh, step.snapshot, "旧 generation 的迟到事件必须是完整 no-op")
            assertEquals(fresh.version, step.snapshot.version, "迟到事件不得增加 snapshot version，因此 ProjectService 不会写审计/通知 UI")
            assertEquals(fresh.recentEvents, step.snapshot.recentEvents, "迟到事件不得混入新会话日志")
            assertFalse(step.terminalNotified)
        }
    }

    @Test
    fun `反证——同 generation 已锚定新 job 后，旧 job 的 CLI 事件不得污染`() {
        var snapshot = reduce(
            EMPTY_SNAPSHOT,
            ScopedForgeEvent(2L, SessionPlanEvent(false, debugRequired = false, executionGeneration = 2L)),
        ).snapshot
        snapshot = reduce(snapshot, ScopedForgeEvent(2L, JobSubmittedEvent("job_new", JobStatus.WAITING, null, null, null))).snapshot
        val before = snapshot

        val stale = reduce(
            snapshot,
            ScopedForgeEvent(2L, StatusEvent("job_old", JobStatus.RUNNING, RunnerPhase.IMAGE_BUILD, 1L, null)),
        )
        assertEquals(before, stale.snapshot)
        assertFalse(stale.terminalNotified)

        val current = reduce(
            snapshot,
            ScopedForgeEvent(2L, StatusEvent("job_new", JobStatus.RUNNING, RunnerPhase.IMAGE_BUILD, 2L, null)),
        )
        assertEquals(RunnerPhase.IMAGE_BUILD, current.snapshot.session?.remote?.runnerPhase)
    }

    @Test
    fun `远端 succeeded 后用户停止本地阶段 → LOCAL_DEPLOYMENT_ABORTED，不得是 SUCCEEDED`() {
        val s = run(
            plan(pullRequired = false, deployTargets = listOf("s1")),
            completed(TerminalJobStatus.SUCCEEDED),
            LocalExecutionCanceledEvent,
        )
        assertEquals(OverallResult.LOCAL_DEPLOYMENT_ABORTED, s.overall)
    }

    @Test
    fun `用户取消多个 APK 的部署选择 → LOCAL_DEPLOYMENT_ABORTED，不得是 SUCCEEDED`() {
        val s = run(
            plan(pullRequired = false, deployTargets = listOf("s1")),
            completed(TerminalJobStatus.SUCCEEDED),
            DeploymentSkippedByUserEvent,
        )
        assertEquals(OverallResult.LOCAL_DEPLOYMENT_ABORTED, s.overall)
    }

    @Test
    fun `正向——新 generation 的合法 job产物完成和设备全链路必须正常推进`() {
        var snapshot = reduce(
            EMPTY_SNAPSHOT,
            ScopedForgeEvent(
                2L,
                SessionPlanEvent(false, deployTargets = listOf("new-device"), debugRequired = false, executionGeneration = 2L),
            ),
        ).snapshot
        snapshot = reduce(snapshot, ScopedForgeEvent(2L, JobSubmittedEvent("job_new", JobStatus.RUNNING, null, null, null))).snapshot
        snapshot = reduce(
            snapshot,
            ScopedForgeEvent(
                2L,
                ArtifactCompletedEvent("job_new", 0L, "app.apk", "app.apk", "/tmp/app.apk", "sha", ArtifactMode.FULL, 1L, 0L),
            ),
        ).snapshot
        snapshot = reduce(snapshot, ScopedForgeEvent(2L, CompletedEvent("job_new", TerminalJobStatus.SUCCEEDED, 0L, 1L))).snapshot
        for (event in listOf(
            DeviceStepResultEvent("new-device", DeviceStep.BOOT, StepStatus.SKIPPED),
            DeviceStepResultEvent("new-device", DeviceStep.INSTALL, StepStatus.SUCCEEDED),
            DeviceStepResultEvent("new-device", DeviceStep.LAUNCH, StepStatus.SUCCEEDED),
        )) {
            snapshot = reduce(snapshot, ScopedForgeEvent(2L, event)).snapshot
        }

        assertEquals(OverallResult.SUCCEEDED, snapshot.overall)
        assertEquals("job_new", snapshot.session?.jobId)
        assertEquals(1, snapshot.session?.artifacts?.verified?.size)
    }

    @Test
    fun `反证——旧 generation 的 SessionPlan 不得重新打开或清空当前会话`() {
        var snapshot = reduce(
            EMPTY_SNAPSHOT,
            ScopedForgeEvent(2L, SessionPlanEvent(false, debugRequired = false, executionGeneration = 2L)),
        ).snapshot
        snapshot = reduce(snapshot, ScopedForgeEvent(2L, JobSubmittedEvent("job_new", JobStatus.RUNNING, null, null, null))).snapshot
        val current = snapshot

        val stale = reduce(
            snapshot,
            ScopedForgeEvent(1L, SessionPlanEvent(false, debugRequired = false, executionGeneration = 1L)),
        )
        assertEquals(current, stale.snapshot)
        assertEquals(current.version, stale.snapshot.version)
        assertEquals(current.recentEvents, stale.snapshot.recentEvents)
    }

    @Test
    fun `反证——同 generation 的第二份 plan 不得撤销尚未完成的设备部署`() {
        var snapshot = reduce(
            EMPTY_SNAPSHOT,
            ScopedForgeEvent(
                1L,
                SessionPlanEvent(false, deployTargets = listOf("device_1"), debugRequired = false, executionGeneration = 1L),
            ),
        ).snapshot
        snapshot = reduce(snapshot, ScopedForgeEvent(1L, JobSubmittedEvent("job_1", JobStatus.RUNNING, null, null, null))).snapshot
        snapshot = reduce(snapshot, ScopedForgeEvent(1L, CompletedEvent("job_1", TerminalJobStatus.SUCCEEDED, 0L, 1L))).snapshot
        assertEquals(OverallResult.IN_PROGRESS, snapshot.overall, "原 plan 仍要求设备部署")
        val beforeSecondPlan = snapshot

        val secondPlan = reduce(
            snapshot,
            ScopedForgeEvent(1L, SessionPlanEvent(false, deployTargets = emptyList(), debugRequired = false, executionGeneration = 1L)),
        )
        assertEquals(beforeSecondPlan, secondPlan.snapshot)
        assertEquals(OverallResult.IN_PROGRESS, secondPlan.snapshot.overall, "二次 plan 不得把未部署会话伪造为成功")
    }

    @Test
    fun `连续两个 generation 都成功时，第二次仍必须触发终态通知`() {
        var snapshot = reduce(
            EMPTY_SNAPSHOT,
            ScopedForgeEvent(1L, SessionPlanEvent(false, debugRequired = false, executionGeneration = 1L)),
        ).snapshot
        snapshot = reduce(snapshot, ScopedForgeEvent(1L, JobSubmittedEvent("job_1", JobStatus.RUNNING, null, null, null))).snapshot
        val first = reduce(snapshot, ScopedForgeEvent(1L, CompletedEvent("job_1", TerminalJobStatus.SUCCEEDED, 0L, 1L)))
        assertTrue(first.terminalNotified)

        snapshot = reduce(
            first.snapshot,
            ScopedForgeEvent(2L, SessionPlanEvent(false, debugRequired = false, executionGeneration = 2L)),
        ).snapshot
        assertEquals(
            listOf(SessionPlanEvent(false, debugRequired = false, executionGeneration = 2L)),
            snapshot.recentEvents,
            "新 generation 必须丢弃旧日志，只保留自己的 plan 事件",
        )
        snapshot = reduce(snapshot, ScopedForgeEvent(2L, JobSubmittedEvent("job_2", JobStatus.RUNNING, null, null, null))).snapshot
        val second = reduce(snapshot, ScopedForgeEvent(2L, CompletedEvent("job_2", TerminalJobStatus.SUCCEEDED, 0L, 1L)))
        assertTrue(second.terminalNotified, "lastTerminalResult 必须在新 generation plan 时清空")
    }

    @Test
    fun `恢复 attach 预锚定 job 后只接受同 generation 的持久化 job`() {
        var snapshot = reduce(
            EMPTY_SNAPSHOT,
            ScopedForgeEvent(3L, SessionPlanEvent(false, debugRequired = false, executionGeneration = 3L)),
        ).snapshot
        snapshot = reduce(snapshot, ScopedForgeEvent(3L, RecoveryJobAnchoredEvent("job_recovered"))).snapshot
        snapshot = reduce(
            snapshot,
            ScopedForgeEvent(3L, StatusEvent("job_recovered", JobStatus.RUNNING, RunnerPhase.RUNNING, 1L, null)),
        ).snapshot
        assertEquals(JobStatus.RUNNING, snapshot.session?.remote?.status)

        val beforeForeign = snapshot
        val foreign = reduce(
            snapshot,
            ScopedForgeEvent(3L, StatusEvent("job_other", JobStatus.FAILED, null, 2L, null)),
        )
        assertEquals(beforeForeign, foreign.snapshot)
        assertEquals(beforeForeign.version, foreign.snapshot.version)
        assertEquals(beforeForeign.recentEvents, foreign.snapshot.recentEvents)

        val completed = reduce(
            snapshot,
            ScopedForgeEvent(3L, CompletedEvent("job_recovered", TerminalJobStatus.SUCCEEDED, 0L, 3L)),
        )
        assertEquals(OverallResult.SUCCEEDED, completed.snapshot.overall)
    }

    @Test
    fun `无事件时快照为空闲`() {
        assertEquals(OverallResult.IDLE, EMPTY_SNAPSHOT.overall)
        assertNull(EMPTY_SNAPSHOT.session)
    }

    @Test
    fun `纯信息事件不会凭空创建会话——一条日志不得把 IDLE 翻成 IN_PROGRESS`() {
        val s = run(
            LogEvent(null, LogSource.CLIENT, null, LogStream.STDOUT, 0L, "同步工作区"),
        )
        assertEquals(OverallResult.IDLE, s.overall)
        assertNull(s.session)
    }

    @Test
    fun `error 事件不创建会话——提交被拒时仍是 IDLE 而非 IN_PROGRESS`() {
        val s = run(
            ErrorEvent("job_1", "submit", "BAD_TOKEN", "提交构建被拒绝", false, 2L),
        )
        assertEquals(OverallResult.IDLE, s.overall)
        assertNull(s.session)
    }

    @Test
    fun `warning 事件不创建会话——同步回退提示仍是 IDLE 而非 IN_PROGRESS`() {
        val s = run(
            WarningEvent("job_1", "SYNC_FALLBACK", "增量同步回退为全量", true, "稍后重试"),
        )
        assertEquals(OverallResult.IDLE, s.overall)
        assertNull(s.session)
    }
}
