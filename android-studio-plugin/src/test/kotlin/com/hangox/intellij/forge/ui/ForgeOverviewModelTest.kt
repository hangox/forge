package com.hangox.intellij.forge.ui

import com.hangox.intellij.forge.model.ArtifactLayer
import com.hangox.intellij.forge.model.ArtifactRef
import com.hangox.intellij.forge.model.DebugLayer
import com.hangox.intellij.forge.model.ErrorEvent
import com.hangox.intellij.forge.model.DeviceDeployment
import com.hangox.intellij.forge.model.DeviceDeploymentLayer
import com.hangox.intellij.forge.model.EMPTY_SNAPSHOT
import com.hangox.intellij.forge.model.ForgeSnapshot
import com.hangox.intellij.forge.model.JobStatus
import com.hangox.intellij.forge.model.LogEvent
import com.hangox.intellij.forge.model.LogSource
import com.hangox.intellij.forge.model.LogStream
import com.hangox.intellij.forge.model.OverallResult
import com.hangox.intellij.forge.model.RemoteBuildLayer
import com.hangox.intellij.forge.model.RunnerPhase
import com.hangox.intellij.forge.model.SessionPlan
import com.hangox.intellij.forge.model.SessionState
import com.hangox.intellij.forge.model.StepStatus
import com.hangox.intellij.forge.model.TerminalJobStatus
import com.hangox.intellij.forge.model.WarningEvent
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertNull
import kotlin.test.assertTrue

/**
 * T17 阶段 3：Overview / Logs 纯视图模型的 JVM 单测。
 *
 * 关键不变量（10 篇 §1.9「字段仅在事件存在时关联」的 UI 侧）：
 * - 空闲快照 → IDLE + 全部可空字段为 null / 空列表，**不虚构 jobId / serial**。
 * - 会话有 jobId 才显示 jobId；debugRequired=false 时不显示 Debug 状态。
 */
class ForgeOverviewModelTest {

    @Test
    fun `本地失败后只隐藏未开始的调试，不覆盖实际调试结果`() {
        val pending = SessionState(plan = SessionPlan(debugRequired = true), localFailure = "网络中断")
        assertNull(renderOverview(ForgeSnapshot(session = pending)).debugStatus)
        val failed = pending.copy(debug = DebugLayer(status = StepStatus.FAILED))
        assertEquals("FAILED", renderOverview(ForgeSnapshot(session = failed)).debugStatus)
        assertEquals("网络中断", renderOverview(ForgeSnapshot(session = failed)).localFailure)
    }

    @Test
    fun `空闲快照 → IDLE 且不虚构任何字段`() {
        val vm = renderOverview(EMPTY_SNAPSHOT)
        assertEquals(OverallResult.IDLE.name, vm.overall)
        assertNull(vm.jobId)
        assertNull(vm.remoteStatus)
        assertNull(vm.runnerPhase)
        assertNull(vm.uncertainSince)
        assertNull(vm.debugStatus)
        assertTrue(vm.devices.isEmpty())
    }

    @Test
    fun `有会话时字段只取事件真实存在的值`() {
        val session = SessionState(
            jobId = "job_1",
            plan = SessionPlan(pullRequired = false, deployTargets = listOf("s1"), debugRequired = true),
            remote = RemoteBuildLayer(
                status = JobStatus.RUNNING,
                runnerPhase = RunnerPhase.IMAGE_BUILD,
                terminal = null,
            ),
            devices = DeviceDeploymentLayer(
                devices = mapOf(
                    "s1" to DeviceDeployment(
                        serial = "s1",
                        boot = StepStatus.SUCCEEDED,
                        install = StepStatus.SUCCEEDED,
                        launch = StepStatus.SUCCEEDED,
                    ),
                ),
            ),
            debug = DebugLayer(status = StepStatus.SUCCEEDED),
            artifacts = ArtifactLayer(pullRequired = false, verified = listOf(ArtifactRef(0, "app.apk", "app.apk", "/tmp/app.apk", "sha"))),
        )
        val vm = renderOverview(ForgeSnapshot(version = 3, session = session))
        assertEquals("job_1", vm.jobId)
        assertEquals("RUNNING", vm.remoteStatus)
        assertEquals("IMAGE_BUILD", vm.runnerPhase)
        assertEquals("SUCCEEDED", vm.debugStatus)
        assertEquals(1, vm.devices.size)
        assertEquals("s1", vm.devices.single().serial)
        assertEquals(1, vm.artifactCount)
    }

    @Test
    fun `debugRequired=false 时不显示 Debug 状态（字段仅在事件存在时关联）`() {
        val session = SessionState(
            jobId = "job_1",
            plan = SessionPlan(pullRequired = false, deployTargets = emptyList(), debugRequired = false),
            debug = DebugLayer(status = StepStatus.PENDING),
        )
        val vm = renderOverview(ForgeSnapshot(version = 1, session = session))
        assertNull(vm.debugStatus)
    }

    @Test
    fun `uncertain 覆盖态展示时间戳`() {
        val session = SessionState(
            jobId = "job_1",
            plan = SessionPlan(pullRequired = false),
            remote = RemoteBuildLayer(status = JobStatus.UNCERTAIN, uncertainSince = 123L),
        )
        val vm = renderOverview(ForgeSnapshot(version = 1, session = session))
        assertEquals(123L, vm.uncertainSince)
        assertEquals("UNCERTAIN", vm.remoteStatus)
    }

    @Test
    fun `pull 失败标志在视图模型可见`() {
        val session = SessionState(
            jobId = "job_1",
            plan = SessionPlan(pullRequired = true),
            remote = RemoteBuildLayer(terminal = TerminalJobStatus.SUCCEEDED),
            artifacts = ArtifactLayer(pullRequired = true, failed = true),
        )
        val vm = renderOverview(ForgeSnapshot(version = 1, session = session))
        assertTrue(vm.artifactFailed)
    }

    @Test
    fun `logs 视图模型展示 Log Warning Error 三类诊断`() {
        val snapshot = ForgeSnapshot(
            recentEvents = listOf(
                LogEvent("job_1", LogSource.CLIENT, null, LogStream.STDOUT, 1L, "同步工作区"),
                WarningEvent("job_1", "SYNC_FALLBACK", "已回退为全量同步", retryable = true, actionHint = null),
                ErrorEvent("job_1", "submit", "BAD_TOKEN", "令牌无效", retryable = false, exitCode = 2L),
                LogEvent("job_1", LogSource.RUNNER, null, LogStream.STDOUT, 2L, "> Task :app:assembleDebug"),
            ),
        )
        val vm = renderLogs(snapshot)
        assertEquals(4, vm.lines.size)
        assertEquals("[forge] 同步工作区", vm.lines[0])
        assertEquals("[forge][warning:SYNC_FALLBACK] 已回退为全量同步", vm.lines[1])
        assertEquals("[forge][error:submit/BAD_TOKEN] 令牌无效", vm.lines[2])
        assertEquals("> Task :app:assembleDebug", vm.lines[3])
    }

    @Test
    fun `反证——overviewLines 对终态快照直接渲染非空行，不依赖未来事件`() {
        // T17 阶段 3 MINOR 的反证：构建已到终态后才首次打开 Tool Window，snapshot() 里有完整
        // 终态结果，但不会再有任何新事件——若渲染只挂在 listener 上会永久空白。overviewLines
        // 是纯函数、对当前快照直接产出内容，构造即渲染才可能拿它画出终态。
        val session = SessionState(
            jobId = "job_1",
            plan = SessionPlan(pullRequired = false, deployTargets = listOf("s1"), debugRequired = true),
            remote = RemoteBuildLayer(status = JobStatus.SUCCEEDED, terminal = TerminalJobStatus.SUCCEEDED),
            devices = DeviceDeploymentLayer(
                devices = mapOf(
                    "s1" to DeviceDeployment(
                        serial = "s1",
                        boot = StepStatus.SUCCEEDED,
                        install = StepStatus.SUCCEEDED,
                        launch = StepStatus.SUCCEEDED,
                    ),
                ),
            ),
            debug = DebugLayer(status = StepStatus.SUCCEEDED),
        )
        val lines = overviewLines(ForgeSnapshot(version = 5, session = session))
        assertTrue(lines.isNotEmpty(), "终态快照必须能直接渲染出非空内容，不得依赖未来事件")
        assertTrue(lines.any { it.contains("SUCCEEDED") })
        assertTrue(lines.any { it.contains("s1") })
    }
}
