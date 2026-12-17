package com.hangox.intellij.forge.run

import com.hangox.intellij.forge.model.ArtifactLayer
import com.hangox.intellij.forge.model.DeviceDeployment
import com.hangox.intellij.forge.model.ErrorEvent
import com.hangox.intellij.forge.model.DeviceDeploymentLayer
import com.hangox.intellij.forge.model.LogEvent
import com.hangox.intellij.forge.model.LogSource
import com.hangox.intellij.forge.model.LogStream
import com.hangox.intellij.forge.model.RemoteBuildLayer
import com.hangox.intellij.forge.model.SessionPlan
import com.hangox.intellij.forge.model.SessionState
import com.hangox.intellij.forge.model.StepStatus
import com.hangox.intellij.forge.model.WarningEvent
import java.nio.file.Path
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertTrue

/**
 * ADR-07 §3.7 Stop 语义表 + G5 取消断言 + 05 §二 cancel 命令面的正反对照。
 *
 * 重点反证（G5）：INSTALLING 阶段 Stop 不得调远端 cancel（避免 ALREADY_TERMINAL）；
 * uncertain 不得静默带 --force（需用户确认）；jobId 前只停本地。
 */
class ForgeStopDeciderTest {

    private fun session(
        jobId: String? = "job_1",
        terminal: com.hangox.intellij.forge.model.TerminalJobStatus? = null,
        uncertainSince: Long? = null,
        plan: SessionPlan = SessionPlan(pullRequired = false, deployTargets = emptyList(), debugRequired = false),
        artifacts: ArtifactLayer = ArtifactLayer(pullRequired = false),
        devices: DeviceDeploymentLayer = DeviceDeploymentLayer(),
        debugStatus: StepStatus = StepStatus.PENDING,
    ) = SessionState(
        jobId = jobId,
        plan = plan,
        remote = RemoteBuildLayer(terminal = terminal, uncertainSince = uncertainSince),
        artifacts = artifacts,
        devices = devices,
        debug = com.hangox.intellij.forge.model.DebugLayer(status = debugStatus),
    )

    // ── 尚无 jobId → 只停本地 ──

    @Test
    fun `尚无 jobId 时 Stop 只停本地`() {
        val action = decideStop(session(jobId = null), debugAttached = false)
        assertTrue(action is StopAction.LocalOnly)
    }

    @Test
    fun `无会话时 Stop 只停本地`() {
        val action = decideStop(null, debugAttached = false)
        assertTrue(action is StopAction.LocalOnly)
    }

    // ── job 非终态 → 远端取消 ──

    @Test
    fun `job 非终态时 Stop 调远端取消`() {
        val action = decideStop(session(jobId = "job_1", terminal = null), debugAttached = false)
        assertEquals(StopAction.CancelRemote("job_1"), action)
    }

    // ── runner uncertain → 强制取消需确认 ──

    @Test
    fun `runner uncertain 时 Stop 返回 ForceCancel（需确认，不静默带 --force）`() {
        val action = decideStop(
            session(jobId = "job_1", terminal = null, uncertainSince = 123L),
            debugAttached = false,
        )
        assertEquals(StopAction.ForceCancel("job_1"), action)
    }

    // ── 已终态：按本地阶段决定 ──

    @Test
    fun `远端已终态且设备 install 进行中时跳过远端 cancel（G5 INSTALLING 反证）`() {
        val installing = DeviceDeploymentLayer(
            devices = mapOf(
                "serial_1" to DeviceDeployment(
                    serial = "serial_1",
                    boot = StepStatus.SUCCEEDED,
                    install = StepStatus.RUNNING,
                ),
            ),
        )
        val action = decideStop(
            session(
                jobId = "job_1",
                terminal = com.hangox.intellij.forge.model.TerminalJobStatus.SUCCEEDED,
                devices = installing,
            ),
            debugAttached = false,
        )
        // 必须不是 CancelRemote / ForceCancel——跳过远端 cancel。
        assertTrue(action is StopAction.LocalOnly, "INSTALLING 阶段不得调远端 cancel，实际：$action")
    }

    @Test
    fun `远端已终态且无本地阶段时只停本地`() {
        val action = decideStop(
            session(jobId = "job_1", terminal = com.hangox.intellij.forge.model.TerminalJobStatus.SUCCEEDED),
            debugAttached = false,
        )
        assertTrue(action is StopAction.LocalOnly)
    }

    @Test
    fun `远端 canceled 终态时 Stop 不调远端 cancel（避免 ALREADY_TERMINAL）`() {
        val action = decideStop(
            session(jobId = "job_1", terminal = com.hangox.intellij.forge.model.TerminalJobStatus.CANCELED),
            debugAttached = false,
        )
        assertTrue(action is StopAction.LocalOnly)
    }

    // ── Debug attached → 结束 debugger session ──

    @Test
    fun `Debug attached 时 Stop 结束 debugger session 不调远端 cancel`() {
        val action = decideStop(session(jobId = "job_1", terminal = null), debugAttached = true)
        assertEquals(StopAction.EndDebugger("job_1"), action)
    }

    // ── 本地阶段进行中判定 ──

    @Test
    fun `pull 未完成时本地阶段进行中`() {
        val s = session(
            jobId = "job_1",
            plan = SessionPlan(pullRequired = true, deployTargets = emptyList(), debugRequired = false),
            artifacts = ArtifactLayer(pullRequired = true, completed = false, failed = false),
        )
        assertTrue(isLocalPhaseActive(s))
    }

    @Test
    fun `pull 失败或完成时本地阶段不进行中`() {
        val failed = session(
            jobId = "job_1",
            plan = SessionPlan(pullRequired = true),
            artifacts = ArtifactLayer(pullRequired = true, completed = false, failed = true),
        )
        assertFalse(isLocalPhaseActive(failed))
        val done = session(
            jobId = "job_1",
            plan = SessionPlan(pullRequired = true),
            artifacts = ArtifactLayer(pullRequired = true, completed = true, failed = false),
        )
        assertFalse(isLocalPhaseActive(done))
    }

    @Test
    fun `debug PENDING 时本地阶段进行中`() {
        val s = session(
            jobId = "job_1",
            plan = SessionPlan(pullRequired = false, deployTargets = emptyList(), debugRequired = true),
            debugStatus = StepStatus.PENDING,
        )
        assertTrue(isLocalPhaseActive(s))
    }
}

class ForgeCancelCommandTest {

    private val forgeExecutable = Path.of("/opt/forge/bin/forge")

    @Test
    fun `普通取消命令行`() {
        assertEquals(
            listOf(forgeExecutable.toString(), "cancel", "job_1", "--output", "json"),
            cancelCommand(forgeExecutable, "job_1", force = false),
        )
    }

    @Test
    fun `强制取消命令行带 --force`() {
        assertEquals(
            listOf(forgeExecutable.toString(), "cancel", "job_1", "--force", "--output", "json"),
            cancelCommand(forgeExecutable, "job_1", force = true),
        )
    }
}

class ForgeLogRendererTest {

    @Test
    fun `runner stdout 日志原样渲染`() {
        val line = renderLog(
            LogEvent(jobId = "job_1", source = LogSource.RUNNER, transport = null, stream = LogStream.STDOUT, seq = 1L, line = "> Task :app:assembleDebug"),
        )
        assertEquals("> Task :app:assembleDebug", line.text)
        assertFalse(line.errorStream)
    }

    @Test
    fun `runner stderr 标记 errorStream`() {
        val line = renderLog(
            LogEvent(jobId = "job_1", source = LogSource.RUNNER, transport = null, stream = LogStream.STDERR, seq = 2L, line = "warning: ..."),
        )
        assertEquals("warning: ...", line.text)
        assertTrue(line.errorStream)
    }

    @Test
    fun `Warning 和 Error 都有 Run Console fallback`() {
        val warning = renderConsoleEvent(
            WarningEvent(jobId = "job_1", code = "SYNC_FALLBACK", message = "已回退为全量同步", retryable = true, actionHint = null),
        ) ?: error("warning 必须可渲染")
        val error = renderConsoleEvent(
            ErrorEvent(jobId = "job_1", stage = "submit", code = "BAD_TOKEN", message = "令牌无效", retryable = false, exitCode = 2L),
        ) ?: error("error 必须可渲染")

        assertEquals("[forge][warning:SYNC_FALLBACK] 已回退为全量同步", warning.text)
        assertFalse(warning.errorStream)
        assertEquals("[forge][error:submit/BAD_TOKEN] 令牌无效", error.text)
        assertTrue(error.errorStream)
    }

    @Test
    fun `client 日志加 forge 前缀区分来源`() {
        val line = renderLog(
            LogEvent(jobId = null, source = LogSource.CLIENT, transport = null, stream = LogStream.STDOUT, seq = 0L, line = "同步工作区"),
        )
        assertEquals("[forge] 同步工作区", line.text)
    }
}
