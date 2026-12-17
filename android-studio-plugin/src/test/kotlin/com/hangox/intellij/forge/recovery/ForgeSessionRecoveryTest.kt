package com.hangox.intellij.forge.recovery

import com.hangox.intellij.forge.model.ArtifactLayer
import com.hangox.intellij.forge.model.ArtifactRef
import com.hangox.intellij.forge.model.SessionPlan
import com.hangox.intellij.forge.model.SessionState
import java.nio.file.Path
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertNull

/**
 * T15 三条反证 + 恢复/关闭策略正反对照（08-取消与会话恢复.md / 10 篇 3.2）。
 *
 * 反证 1（IDE 重开后把远端构建当作不存在）：持久化了非终态 jobId、inspect 也确认非终态时，
 * [decideRecovery] 必须返回 [RecoveryDecision.Recoverable]，不能返回 [RecoveryDecision.None]。
 * 反证 2（Stop 永远只 kill 本地进程）与反证 3（Stop 永远调远端 cancel 含已终态）由 T11 的
 * ForgeStopDeciderTest 钉住（decideStop：非终态→CancelRemote、已终态→LocalOnly），T15 不重复实现。
 */
class ForgeRecoveryDecisionTest {

    @Test
    fun `反证——持久化非终态 job 必须 Recoverable，不得当不存在`() {
        val decision = decideRecovery(SessionRecord(jobId = "job_1"), inspectStatus = "running")
        assertEquals(RecoveryDecision.Recoverable("job_1"), decision, "IDE 重开后把远端构建当作不存在的笨实现会返回 None")
    }

    @Test
    fun `反证——inspect 拿不到状态也按 Recoverable 处理，不把读不到当已结束`() {
        val decision = decideRecovery(SessionRecord(jobId = "job_1"), inspectStatus = null)
        assertEquals(RecoveryDecision.Recoverable("job_1"), decision)
    }

    @Test
    fun `无持久化记录返回 None`() {
        assertEquals(RecoveryDecision.None, decideRecovery(null, inspectStatus = "running"))
    }

    @Test
    fun `远端 succeeded 但未部署返回 DeployPending（UC-37）`() {
        val decision = decideRecovery(SessionRecord(jobId = "job_1"), inspectStatus = "succeeded")
        assertEquals(RecoveryDecision.DeployPending("job_1"), decision)
    }

    @Test
    fun `远端 failed、expired、canceled 均返回 None（无需恢复）`() {
        assertEquals(RecoveryDecision.None, decideRecovery(SessionRecord("job_1"), "failed"))
        assertEquals(RecoveryDecision.None, decideRecovery(SessionRecord("job_1"), "expired"))
        assertEquals(RecoveryDecision.None, decideRecovery(SessionRecord("job_1"), "canceled"))
    }
}

class ForgeClosePolicyTest {

    @Test
    fun `反证——close 默认 detach，即使远端仍活跃也不取消（close 默认不杀远端）`() {
        val action = closePolicy(hasActiveJob = true, cancelOnCloseEnabled = false)
        assertEquals(CloseAction.DETACH, action, "close 永远取消远端的笨实现会返回 CANCEL_REMOTE")
    }

    @Test
    fun `用户开启关闭时取消且远端活跃才 CANCEL_REMOTE`() {
        assertEquals(CloseAction.CANCEL_REMOTE, closePolicy(hasActiveJob = true, cancelOnCloseEnabled = true))
    }

    @Test
    fun `无活跃远端时即使开启设置也 DETACH（没有可取消的）`() {
        assertEquals(CloseAction.DETACH, closePolicy(hasActiveJob = false, cancelOnCloseEnabled = true))
    }
}

class ForgeSessionRecordTest {

    @Test
    fun `无 jobId 的会话不产生持久化记录`() {
        assertNull(sessionRecordOf(SessionState(jobId = null)))
    }

    @Test
    fun `会话归约保留恢复需要的字段且不含凭据`() {
        val session = SessionState(
            jobId = "job_1",
            plan = SessionPlan(pullRequired = true, deployTargets = listOf("emulator-5554"), debugRequired = false),
            artifacts = ArtifactLayer(
                pullRequired = true,
                verified = listOf(
                    ArtifactRef(index = 0, name = "app.apk", relativePath = "app.apk", localPath = "/tmp/app.apk", sha256 = "abc"),
                ),
            ),
        )
        val record = sessionRecordOf(session, sourceConfigurationId = "Forge • app")!!
        assertEquals("job_1", record.jobId)
        assertEquals("Forge • app", record.sourceConfigurationId)
        assertEquals(listOf("/tmp/app.apk"), record.artifactPaths)
        assertEquals(listOf("emulator-5554"), record.deploymentTargetSummary)
    }

    @Test
    fun `JSON 往返——jobId 与关键字段不丢（持久化→恢复的判据）`() {
        val record = SessionRecord(
            jobId = "job_abc",
            workspaceTag = "tag-1",
            sourceConfigurationId = "Forge • app",
            submittedAt = 123L,
            lastKnownJobStatus = "running",
            artifactPaths = listOf("/tmp/app.apk"),
            deploymentTargetSummary = listOf("Pixel 8"),
        )
        val restored = sessionRecordFromJson(sessionRecordToJson(record))!!
        assertEquals(record, restored)
    }

    @Test
    fun `空 JSON 与缺 jobId 的 JSON 都返回 null（读不到≠有会话）`() {
        assertNull(sessionRecordFromJson(""))
        assertNull(sessionRecordFromJson("   "))
        assertNull(sessionRecordFromJson("not-json"))
        assertNull(sessionRecordFromJson("""{"artifactPaths":[]}"""))
    }
}

class ForgeRecoveryCommandTest {

    private val forgeExecutable = Path.of("/opt/forge/bin/forge")

    @Test
    fun `重新订阅命令——attach 带 jobId 与 ndjson`() {
        assertEquals(
            listOf(forgeExecutable.toString(), "attach", "job_1", "--output", "ndjson"),
            attachCommand(forgeExecutable, "job_1"),
        )
    }

    @Test
    fun `无 jobId 兜底命令——attach --last`() {
        assertEquals(
            listOf(forgeExecutable.toString(), "attach", "--last", "--output", "ndjson"),
            attachLastCommand(forgeExecutable),
        )
    }

    @Test
    fun `恢复前查状态命令——inspect 带 jobId 与 json`() {
        assertEquals(
            listOf(forgeExecutable.toString(), "inspect", "job_1", "--output", "json"),
            inspectCommand(forgeExecutable, "job_1"),
        )
    }
}
