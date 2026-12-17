package com.hangox.intellij.forge

import com.hangox.intellij.forge.cli.IDE_PROTOCOL_VERSION
import com.hangox.intellij.forge.cli.REQUIRED_RUN_FEATURES
import com.hangox.intellij.forge.cli.CapabilityVerdict
import com.hangox.intellij.forge.cli.capabilityVerdict
import com.hangox.intellij.forge.cli.parseCapabilityHandshake
import com.hangox.intellij.forge.deploy.DeviceDeployResult
import com.hangox.intellij.forge.deploy.DeviceTargetFact
import com.hangox.intellij.forge.deploy.DeviceTargetKind
import com.hangox.intellij.forge.deploy.resolveDeviceTarget
import com.hangox.intellij.forge.model.EMPTY_SNAPSHOT
import com.hangox.intellij.forge.model.DeviceStep
import com.hangox.intellij.forge.model.DeviceStepResultEvent
import com.hangox.intellij.forge.model.ForgeEvent
import com.hangox.intellij.forge.model.ForgeSnapshot
import com.hangox.intellij.forge.model.JobStatus
import com.hangox.intellij.forge.model.OverallResult
import com.hangox.intellij.forge.model.RunnerPhase
import com.hangox.intellij.forge.model.SessionPlanEvent
import com.hangox.intellij.forge.model.StepStatus
import com.hangox.intellij.forge.model.reduce
import com.hangox.intellij.forge.recovery.RecoveryDecision
import com.hangox.intellij.forge.recovery.SessionRecord
import com.hangox.intellij.forge.recovery.decideRecovery
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertIs
import kotlin.test.assertTrue

/**
 * T17 fake CLI E2E：把「一个 fake forge 会吐出的 NDJSON 事件序列」喂进真实解析器 + reducer，
 * 断言七个场景的最终快照 / 总体结果 / 握手判定 / 恢复决策。
 *
 * 这与 T8 的 parser/reducer 单测互补：那里逐字段、单事件；这里走「整段会话」的集成路径——
 * 场景名即 11-实施任务清单 T17 完成标准里的 waiting/queued/image-build/ARTIFACT_FAILED/partial
 * failure/协议不兼容/恢复，QA 在 black-box lane 用真实 fake CLI 脚本复跑同一批场景时，
 * 这里就是「应该得到什么快照」的机器判据。
 */
class ForgeFakeCliE2ETest {

    private val parser = ForgeCliEventParser.default

    /** 把 fake CLI 的 NDJSON 行序列喂进 reducer，返回最终快照。 */
    private fun runCli(lines: List<String>, vararg localEvents: ForgeEvent): ForgeSnapshot {
        var snapshot = EMPTY_SNAPSHOT
        for (event in localEvents) snapshot = reduce(snapshot, event).snapshot
        for (line in lines) {
            val parsed = parser.parse(line)
            assertIs<ForgeCliEventParser.ParseResult.Ok>(parsed, "fake CLI 行必须是合法协议事件：$line")
            snapshot = reduce(snapshot, parsed.event).snapshot
        }
        return snapshot
    }

    /**
     * 真实时序：plan 先 → CLI NDJSON 流 → 部署结果。
     *
     * 不能复用 [runCli]（它把本地事件全部排在 CLI 行之前）：`job_submitted` 会触发「新 job 重建
     * 会话」（reducer 的跨会话泄漏修复），设备部署事件必须排在 `completed` 之后，否则会被重建
     * 清掉。旧写法能过是泄漏 reducer 的副作用，不是真实时序。
     */
    private fun runSession(
        plan: SessionPlanEvent,
        lines: List<String>,
        vararg trailingEvents: ForgeEvent,
    ): ForgeSnapshot {
        var snapshot = EMPTY_SNAPSHOT
        snapshot = reduce(snapshot, plan).snapshot
        for (line in lines) {
            val parsed = parser.parse(line)
            assertIs<ForgeCliEventParser.ParseResult.Ok>(parsed, "fake CLI 行必须是合法协议事件：$line")
            snapshot = reduce(snapshot, parsed.event).snapshot
        }
        for (event in trailingEvents) snapshot = reduce(snapshot, event).snapshot
        return snapshot
    }

    // ── 场景 1：waiting 与 queued 的区别 ──

    @Test
    fun `waiting（工作区排队）与 queued（runner 槽位）是不同状态`() {
        // waiting 来自 job_submitted（workspaceQueuePosition 非空）；queued 来自 queue（runnerQueuePosition 非空）。
        val waiting = runCli(
            listOf(
                """{"event":"job_submitted","jobId":"job_1","status":"waiting","workspaceQueuePosition":2,"runnerQueuePosition":null,"etaSeconds":null}""",
            ),
        )
        assertEquals(JobStatus.WAITING, waiting.session?.remote?.status, "提交后应是 waiting")

        val queued = runCli(
            listOf(
                """{"event":"job_submitted","jobId":"job_1","status":"waiting","workspaceQueuePosition":2,"runnerQueuePosition":null,"etaSeconds":null}""",
                """{"event":"queue","jobId":"job_1","workspaceQueuePosition":null,"runnerQueuePosition":1,"etaSeconds":240}""",
            ),
        )
        assertEquals(JobStatus.QUEUED, queued.session?.remote?.status, "queue 事件后应是 queued")
    }

    // ── 场景 2：image-build 阶段可观测 ──

    @Test
    fun `image-build runnerPhase 落在 remote 层可观测`() {
        val snapshot = runCli(
            listOf(
                """{"event":"status","jobId":"job_1","jobStatus":"running","runnerPhase":"image-build","timestamp":1000,"errorCode":null}""",
            ),
        )
        assertEquals(RunnerPhase.IMAGE_BUILD, snapshot.session?.remote?.runnerPhase)
    }

    // ── 场景 3：ARTIFACT_FAILED ──

    @Test
    fun `远程 succeeded 但 pull 失败 → ARTIFACT_FAILED`() {
        val snapshot = runCli(
            listOf(
                """{"event":"completed","jobId":"job_1","jobStatus":"succeeded","exitCode":3,"durationMs":1000}""",
            ),
            SessionPlanEvent(pullRequired = true, deployTargets = emptyList(), debugRequired = false),
        )
        assertEquals(OverallResult.ARTIFACT_FAILED, snapshot.overall)
    }

    // ── 场景 4：partial failure（2/3 安装成功）──

    @Test
    fun `2-3 安装成功 → PARTIAL_FAILURE，不是 BUILD_FAILED`() {
        val snapshot = runCli(
            listOf(
                """{"event":"completed","jobId":"job_1","jobStatus":"succeeded","exitCode":0,"durationMs":1000}""",
            ),
            SessionPlanEvent(pullRequired = false, deployTargets = listOf("s1", "s2", "s3"), debugRequired = false),
            DeviceStepResultEvent("s1", DeviceStep.INSTALL, StepStatus.SUCCEEDED),
            DeviceStepResultEvent("s1", DeviceStep.LAUNCH, StepStatus.SUCCEEDED),
            DeviceStepResultEvent("s2", DeviceStep.INSTALL, StepStatus.SUCCEEDED),
            DeviceStepResultEvent("s2", DeviceStep.LAUNCH, StepStatus.SUCCEEDED),
            DeviceStepResultEvent("s3", DeviceStep.INSTALL, StepStatus.FAILED, "INSTALL_UNKNOWN"),
            DeviceStepResultEvent("s3", DeviceStep.LAUNCH, StepStatus.SKIPPED),
        )
        assertEquals(OverallResult.PARTIAL_FAILURE, snapshot.overall)
        assertEquals(com.hangox.intellij.forge.model.TerminalJobStatus.SUCCEEDED, snapshot.session?.remote?.terminal)
    }

    // ── 场景 5：协议不兼容（capabilities 握手阻断）──

    @Test
    fun `capabilities 协议版本不在 {2} → IncompatibleVersion 阻断 Run 和 Debug`() {
        val handshake = parseCapabilityHandshake(
            """{"clientVersion":"9.9.9","ideProtocolVersion":3,"features":["build.ndjson","inspect.json","attach.ndjson","cancel.json","pull.ndjson","artifacts.local-path"]}""",
        )!!
        assertEquals(CapabilityVerdict.IncompatibleVersion, capabilityVerdict(handshake))
    }

    @Test
    fun `capabilities 协议 v2 但缺必需 feature → MissingRequiredFeatures`() {
        val handshake = parseCapabilityHandshake(
            """{"clientVersion":"0.8.0","ideProtocolVersion":$IDE_PROTOCOL_VERSION,"features":["inspect.json"]}""",
        )!!
        val verdict = capabilityVerdict(handshake)
        assertIs<CapabilityVerdict.MissingRequiredFeatures>(verdict)
        assertTrue(verdict.missing.isNotEmpty())
        assertTrue(REQUIRED_RUN_FEATURES - setOf("inspect.json") == verdict.missing)
    }

    // ── 场景 6：恢复（持久化会话 + inspect）──

    @Test
    fun `持久化非终态 job + inspect 非终态 → 恢复横幅 Recoverable`() {
        val decision = decideRecovery(SessionRecord(jobId = "job_1"), inspectStatus = "running")
        assertEquals(RecoveryDecision.Recoverable("job_1"), decision)
    }

    @Test
    fun `持久化 succeeded 未部署 → DeployPending`() {
        val decision = decideRecovery(SessionRecord(jobId = "job_1"), inspectStatus = "succeeded")
        assertEquals(RecoveryDecision.DeployPending("job_1"), decision)
    }

    // ── 场景 7：完整快乐路径（waiting → running → image-build → succeeded → 全设备成功）──

    @Test
    fun `完整快乐路径 → SUCCEEDED`() {
        // 真实时序：plan → CLI 流（job_submitted 触发新 job 重建会话）→ 部署结果。
        val snapshot = runSession(
            plan = SessionPlanEvent(pullRequired = false, deployTargets = listOf("s1"), debugRequired = false),
            lines = listOf(
                """{"event":"job_submitted","jobId":"job_1","status":"waiting","workspaceQueuePosition":0,"runnerQueuePosition":null,"etaSeconds":null}""",
                """{"event":"status","jobId":"job_1","jobStatus":"running","runnerPhase":"image-build","timestamp":1000,"errorCode":null}""",
                """{"event":"status","jobId":"job_1","jobStatus":"running","runnerPhase":"running","timestamp":2000,"errorCode":null}""",
                """{"event":"completed","jobId":"job_1","jobStatus":"succeeded","exitCode":0,"durationMs":1000}""",
            ),
            DeviceStepResultEvent("s1", DeviceStep.BOOT, StepStatus.SKIPPED),
            DeviceStepResultEvent("s1", DeviceStep.INSTALL, StepStatus.SUCCEEDED),
            DeviceStepResultEvent("s1", DeviceStep.LAUNCH, StepStatus.SUCCEEDED),
        )
        assertEquals(OverallResult.SUCCEEDED, snapshot.overall)
    }

    // ── 反证：fake CLI 坏行终止会话解析（协议破坏不容忍）──

    @Test
    fun `fake CLI 输出协议破坏行 → 解析终止，后续行不再喂 reducer`() {
        val snapshot = runCli(
            listOf(
                """{"event":"job_submitted","jobId":"job_1","status":"waiting","workspaceQueuePosition":0,"runnerQueuePosition":null,"etaSeconds":null}""",
            ),
        )
        assertEquals(JobStatus.WAITING, snapshot.session?.remote?.status)

        // 手工喂一条坏行：解析器必须判 Failed（对应 runCli 里的 assertIs 会红），
        // 这里直接断言 parser 层行为。
        val bad = parser.parse("not json")
        assertIs<ForgeCliEventParser.ParseResult.Failed>(bad)
    }

    // ── 设备目标解析（T12 遗留 ⑦ 的纯层判据：在线设备直接用，不 boot）──

    @Test
    fun `在线设备解析为 ONLINE 不需 boot`() {
        val target = resolveDeviceTarget(DeviceTargetFact("emulator-5554", online = true, virtual = true), null)
        assertEquals(DeviceTargetKind.ONLINE, target.kind)
        assertEquals(false, target.requiresBoot)
    }

    @Test
    fun `离线 AVD 需要 boot`() {
        val target = resolveDeviceTarget(DeviceTargetFact("Pixel_9", online = false, virtual = true), null)
        assertEquals(DeviceTargetKind.OFFLINE_AVD, target.kind)
        assertTrue(target.requiresBoot)
    }

    // ── DeviceDeployResult 判定（T13 遗留 ⑦ 的纯层判据）──

    @Test
    fun `install 成功 launch 成功 → fullySucceeded`() {
        val r = DeviceDeployResult("s1", StepStatus.SUCCEEDED, null, StepStatus.SUCCEEDED, null)
        assertTrue(r.fullySucceeded)
        assertEquals(false, r.skipped)
    }
}
