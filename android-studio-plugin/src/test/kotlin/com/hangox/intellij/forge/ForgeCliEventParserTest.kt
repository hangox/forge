package com.hangox.intellij.forge

import com.hangox.intellij.forge.model.ArtifactCompletedEvent
import com.hangox.intellij.forge.model.ArtifactMode
import com.hangox.intellij.forge.model.CompletedEvent
import com.hangox.intellij.forge.model.ErrorEvent
import com.hangox.intellij.forge.model.ForgeSnapshot
import com.hangox.intellij.forge.model.HookOn
import com.hangox.intellij.forge.model.HookPhase
import com.hangox.intellij.forge.model.HookStepFinishedEvent
import com.hangox.intellij.forge.model.HookStepStartedEvent
import com.hangox.intellij.forge.model.JobStatus
import com.hangox.intellij.forge.model.LogSource
import com.hangox.intellij.forge.model.LogStream
import com.hangox.intellij.forge.model.LogTransport
import com.hangox.intellij.forge.model.QueueEvent
import com.hangox.intellij.forge.model.StatusEvent
import com.hangox.intellij.forge.model.TerminalJobStatus
import com.hangox.intellij.forge.model.UncertainEvent
import com.hangox.intellij.forge.model.reduce
import com.hangox.intellij.forge.run.renderConsoleEvent
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertIs
import kotlin.test.assertTrue

/**
 * NDJSON 解析器测试：内联 JSON 样本与 `ide-protocol/fixtures/valid` 目录下的 fixture 逐字对齐
 * （drift 检测的 Kotlin 侧落点）。解析的是单行 NDJSON（fixture 是格式化 JSON，语义同一份字段），
 * 断言字段值逐个对上——字段名一旦漂移，Gson 反序列化会得到 null/默认值，断言当场红。
 */
class ForgeCliEventParserTest {

    private val parser = ForgeCliEventParser()

    private fun parseOk(line: String) =
        parser.parse(line) as ForgeCliEventParser.ParseResult.Ok

    private fun parseFailed(line: String) =
        parser.parse(line) as ForgeCliEventParser.ParseResult.Failed

    @Test
    fun `提交前钩子允许空 jobId，信号终止不能伪造退出码或更改远端状态`() {
        val started = assertIs<HookStepStartedEvent>(
            parseOk("""{"event":"hook_step_started","jobId":null,"on":"client","phase":"before","stepIndex":1,"attemptId":"att_7"}""").event,
        )
        assertEquals(HookStepStartedEvent(null, HookOn.CLIENT, HookPhase.BEFORE, 1, "att_7"), started)
        val snapshot = reduce(ForgeSnapshot(), started).snapshot
        assertEquals(null, snapshot.session)
        val finished = assertIs<HookStepFinishedEvent>(
            parseOk(
                """{"event":"hook_step_finished","jobId":null,"on":"client","phase":"before","stepIndex":1,"attemptId":"att_7","exitCode":null,"signal":9,"durationMs":5,"resultDir":null}""",
            ).event,
        )
        assertEquals(HookStepFinishedEvent(null, HookOn.CLIENT, HookPhase.BEFORE, 1, "att_7", null, 9, 5, null), finished)
        assertEquals(null, reduce(snapshot, finished).snapshot.session)
        val line = checkNotNull(renderConsoleEvent(finished))
        assertTrue(line.errorStream && "信号 9" in line.text && "att_7" in line.text)
    }

    @Test
    fun `协议一的 session_started 必须在解析时被拒绝`() {
        val failed = parseFailed(
            """{"event":"session_started","protocolVersion":1,"clientVersion":"test","cwd":"/tmp","command":["./gradlew"]}""",
        )
        assertTrue(failed.reason.contains("schema 校验失败"))
    }

    @Test
    fun `completed 事件逐字段解析`() {
        val ok = parseOk(
            """{"event":"completed","jobId":"job_example","jobStatus":"succeeded","exitCode":0,"durationMs":42000}""",
        )
        val completed = assertIs<CompletedEvent>(ok.event)
        assertEquals("job_example", completed.jobId)
        assertEquals(TerminalJobStatus.SUCCEEDED, completed.jobStatus)
        assertEquals(0L, completed.exitCode)
        assertEquals(42000L, completed.durationMs)
    }

    @Test
    fun `status 事件解析含 runnerPhase 与 errorCode`() {
        val ok = parseOk(
            """{"event":"status","jobId":"job_example","jobStatus":"running","runnerPhase":"image-build","timestamp":2000,"errorCode":null}""",
        )
        val status = assertIs<StatusEvent>(ok.event)
        assertEquals(JobStatus.RUNNING, status.jobStatus)
        assertEquals(com.hangox.intellij.forge.model.RunnerPhase.IMAGE_BUILD, status.runnerPhase)
        assertEquals(2000L, status.timestamp)
    }

    @Test
    fun `log runner 分支解析含 transport`() {
        val ok = parseOk(
            """{"event":"log","jobId":"job_example","source":"runner","transport":"job-transport","stream":"stdout","seq":42,"line":"> Task :app:assembleDebug"}""",
        )
        val log = assertIs<com.hangox.intellij.forge.model.LogEvent>(ok.event)
        assertEquals(LogSource.RUNNER, log.source)
        assertEquals(LogTransport.JOB_TRANSPORT, log.transport)
        assertEquals(LogStream.STDOUT, log.stream)
        assertEquals(42L, log.seq)
    }

    @Test
    fun `artifact_completed 解析含 relativePath`() {
        val ok = parseOk(
            """{"event":"artifact_completed","jobId":"job_example","index":0,"name":"app-debug.apk","relativePath":"outputs/apk/debug/app-debug.apk","localPath":"/tmp/forge/outputs/app-debug.apk","sha256":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","mode":"delta","bytesTransferred":1024,"savedBytes":2048}""",
        )
        val artifact = assertIs<ArtifactCompletedEvent>(ok.event)
        assertEquals("outputs/apk/debug/app-debug.apk", artifact.relativePath)
        assertEquals(ArtifactMode.DELTA, artifact.mode)
        assertEquals(1024L, artifact.bytesTransferred)
        assertEquals(2048L, artifact.savedBytes)
    }

    @Test
    fun `queue 事件解析两个位次恰好一个非空`() {
        val ok = parseOk(
            """{"event":"queue","jobId":"job_example","workspaceQueuePosition":0,"runnerQueuePosition":null,"etaSeconds":30}""",
        )
        val queue = assertIs<QueueEvent>(ok.event)
        assertEquals(0L, queue.workspaceQueuePosition)
        assertEquals(null, queue.runnerQueuePosition)
    }

    @Test
    fun `uncertain 事件解析 lastKnownStatus`() {
        val ok = parseOk(
            """{"event":"uncertain","jobId":"job_example","uncertainSince":5000,"lastKnownStatus":"running","runnerId":"run_example"}""",
        )
        val uncertain = assertIs<UncertainEvent>(ok.event)
        assertEquals(JobStatus.RUNNING, uncertain.lastKnownStatus)
        assertEquals(5000L, uncertain.uncertainSince)
    }

    @Test
    fun `error 事件解析 exitCode 为 Long`() {
        val ok = parseOk(
            """{"event":"error","jobId":"job_example","stage":"submit","code":"BAD_TOKEN","message":"提交构建被拒绝","retryable":false,"exitCode":2}""",
        )
        val error = assertIs<ErrorEvent>(ok.event)
        assertEquals("submit", error.stage)
        assertEquals("BAD_TOKEN", error.code)
        assertEquals(2L, error.exitCode)
    }

    @Test
    fun `非 JSON 行视为协议破坏`() {
        val failed = parseFailed("这不是 JSON")
        assertTrue(failed.reason.isNotEmpty())
    }

    @Test
    fun `未知 event 类型视为协议破坏`() {
        val failed = parseFailed("""{"event":"made_up_event","jobId":"job_1"}""")
        assertTrue(failed.reason.contains("made_up_event"))
    }

    @Test
    fun `缺少 event 字段视为协议破坏`() {
        val failed = parseFailed("""{"jobId":"job_1"}""")
        assertTrue(failed.reason.contains("event"))
    }
}
