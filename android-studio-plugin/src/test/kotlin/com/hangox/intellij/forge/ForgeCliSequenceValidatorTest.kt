package com.hangox.intellij.forge

import com.google.gson.JsonParser
import com.hangox.intellij.forge.ForgeCliSequenceValidator.Invariant
import com.hangox.intellij.forge.ForgeCliSequenceValidator.ValidationResult
import com.hangox.intellij.forge.model.ForgeCliEvent
import com.hangox.intellij.forge.model.JobStatus
import com.hangox.intellij.forge.model.LogEvent
import com.hangox.intellij.forge.model.LogSource
import com.hangox.intellij.forge.model.LogStream
import com.hangox.intellij.forge.model.LogTransport
import com.hangox.intellij.forge.model.StatusEvent
import com.hangox.intellij.forge.model.SyncCompletedEvent
import com.hangox.intellij.forge.model.SyncMode
import java.io.File
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertIs
import kotlin.test.assertNull
import kotlin.test.assertTrue
import kotlin.test.fail

/**
 * 真读 `ide-protocol/fixtures` 的序列契约测试。
 *
 * fixture 的 JSON 数组会展开为单行事件，逐行经过 parser 后再送 validator；这样失败一定来自跨行语义，
 * 不会把“数组根不是单事件对象”的 parser 失败误报成序列校验成功。每个 fixture 都新建 validator，
 * 同时锁住“一个 CLI stream 独占一份状态”的生命周期边界。
 */
class ForgeCliSequenceValidatorTest {

    private data class FixtureEntry(
        val id: String,
        val file: String,
        val schema: String,
        val valid: Boolean,
    )

    private data class SequenceFailure(
        val lineIndex: Int,
        val violation: ValidationResult.Violated,
    )

    private data class ExpectedViolation(
        val lineIndex: Int,
        val invariant: Invariant,
        val reasonParts: List<String>,
    )

    private val parser = ForgeCliEventParser.default

    private val expectedInvalid = mapOf(
        "attach-running-before-queued" to ExpectedViolation(
            lineIndex = 2,
            invariant = Invariant.STATUS_MONOTONICITY,
            reasonParts = listOf("job_example", "running(6)", "queued(4)"),
        ),
        "attach-runner-log-duplicate-seq" to ExpectedViolation(
            lineIndex = 3,
            invariant = Invariant.LOG_SEQUENCE,
            reasonParts = listOf("runner:job_example", "20 → 20"),
        ),
        "attach-active-job-uses-manager-proxy" to ExpectedViolation(
            lineIndex = 2,
            invariant = Invariant.RUNNER_LOG_TRANSPORT,
            reasonParts = listOf("job_example", "queued", "job-transport", "manager-proxy"),
        ),
    )

    @Test
    fun `manifest 中三条 invalid 各由对应不变量拒绝`() {
        val entries = sequenceFixtures().filterNot(FixtureEntry::valid)
        assertEquals(expectedInvalid.keys, entries.mapTo(linkedSetOf(), FixtureEntry::id))

        println("反证基础事实：invalid 序列=${entries.map(FixtureEntry::id)}")
        for (entry in entries) {
            val failure = validateFixture(entry)
                ?: fail("${entry.id}：期望序列违规，实际全部逐行通过")
            val expected = expectedInvalid.getValue(entry.id)

            assertEquals(expected.lineIndex, failure.lineIndex, "${entry.id} 首个违规行错误")
            assertEquals(expected.invariant, failure.violation.invariant, "${entry.id} 命中的规则错误")
            expected.reasonParts.forEach { part ->
                assertTrue(
                    part in failure.violation.reason,
                    "${entry.id} 失败原因缺少 `$part`：${failure.violation.reason}",
                )
            }
            println(
                "  ${entry.id}: 第${failure.lineIndex + 1}行 ${failure.violation.invariant}，" +
                    failure.violation.reason,
            )
        }
    }

    @Test
    fun `manifest 中六条 valid 全部逐行通过`() {
        val entries = sequenceFixtures().filter(FixtureEntry::valid)
        assertEquals(6, entries.size, "valid 序列数量变化时必须重新核对全部契约，而不是静默少测")

        println("反证基础事实：valid 序列=${entries.map(FixtureEntry::id)}")
        entries.forEach { entry ->
            val failure = validateFixture(entry)
            assertNull(
                failure,
                "${entry.id}：合法序列第${failure?.lineIndex?.plus(1)}行被误杀：${failure?.violation?.reason}",
            )
            println("  ${entry.id}: 全部逐行通过")
        }
    }

    @Test
    fun `uncertain 与 sync completed 不误改 status rank`() {
        val validator = ForgeCliSequenceValidator()

        assertOk(validator.validate(status("job_a", JobStatus.RUNNING)))
        assertOk(validator.validate(status("job_a", JobStatus.UNCERTAIN)))
        assertOk(validator.validate(status("job_a", JobStatus.RUNNING)))

        assertOk(validator.validate(status("job_b", JobStatus.LEASED)))
        assertOk(
            validator.validate(
                SyncCompletedEvent(
                    jobId = "job_b",
                    mode = SyncMode.INCREMENTAL,
                    files = 1,
                    bytes = 2,
                    durationMs = 3,
                    throughputBytesPerSecond = 4.0,
                ),
            ),
        )
        assertOk(validator.validate(status("job_b", JobStatus.READY)))

        val rankPreservingValidator = ForgeCliSequenceValidator()
        assertOk(rankPreservingValidator.validate(status("job_c", JobStatus.RUNNING)))
        assertOk(rankPreservingValidator.validate(status("job_c", JobStatus.UNCERTAIN)))
        val violation = assertIs<ValidationResult.Violated>(
            rankPreservingValidator.validate(status("job_c", JobStatus.QUEUED)),
        )
        assertEquals(Invariant.STATUS_MONOTONICITY, violation.invariant)
    }

    @Test
    fun `非活跃状态的 runner manager proxy 与终态同 rank 转换不误杀`() {
        val validator = ForgeCliSequenceValidator()
        assertOk(validator.validate(status("job_history", JobStatus.FAILED)))
        assertOk(validator.validate(status("job_history", JobStatus.CANCELED)))
        assertOk(
            validator.validate(
                log(
                    jobId = "job_history",
                    source = LogSource.RUNNER,
                    transport = LogTransport.MANAGER_PROXY,
                    seq = 1,
                ),
            ),
        )

        assertOk(validator.validate(status("job_assigned", JobStatus.ASSIGNED)))
        assertOk(
            validator.validate(
                log(
                    jobId = "job_assigned",
                    source = LogSource.RUNNER,
                    transport = LogTransport.MANAGER_PROXY,
                    seq = 1,
                ),
            ),
        )
    }

    @Test
    fun `source 与 jobId 共同构成独立 seq 桶`() {
        val validator = ForgeCliSequenceValidator()
        val independentFirstEvents = listOf(
            log(jobId = null, source = LogSource.CLIENT, transport = null, seq = 10),
            log(jobId = "job_a", source = LogSource.CLIENT, transport = null, seq = 10),
            log(jobId = "job_a", source = LogSource.RUNNER, transport = LogTransport.MANAGER_PROXY, seq = 10),
            log(jobId = "job_b", source = LogSource.RUNNER, transport = LogTransport.MANAGER_PROXY, seq = 10),
        )

        independentFirstEvents.forEach { assertOk(validator.validate(it)) }
        assertOk(
            validator.validate(
                log(jobId = "job_a", source = LogSource.RUNNER, transport = LogTransport.MANAGER_PROXY, seq = 11),
            ),
        )
    }

    @Test
    fun `反证 只实现 seq 只能拦一条 invalid`() {
        val rejected = sequenceFixtures()
            .filterNot(FixtureEntry::valid)
            .filter { firstSeqOnlyViolation(it) != null }
            .map(FixtureEntry::id)
            .toSet()
        val leaked = expectedInvalid.keys - rejected

        println("反证①原始输出：only-seq rejected=$rejected, leaked=$leaked")
        assertEquals(setOf("attach-runner-log-duplicate-seq"), rejected)
        assertEquals(
            setOf("attach-running-before-queued", "attach-active-job-uses-manager-proxy"),
            leaked,
        )
    }

    @Test
    fun `反证 拒绝全部会被六条 valid 抓住`() {
        val valid = sequenceFixtures().filter(FixtureEntry::valid)
        val rejectedByDumbImplementation = valid.filter { entry ->
            parseEvents(entry).firstOrNull()?.let { ValidationResult.Violated(Invariant.LOG_SEQUENCE, "拒绝全部") } != null
        }

        println("反证②原始输出：reject-all 误杀=${rejectedByDumbImplementation.map(FixtureEntry::id)}")
        assertEquals(6, rejectedByDumbImplementation.size)
        assertEquals(valid.map(FixtureEntry::id), rejectedByDumbImplementation.map(FixtureEntry::id))
    }

    private fun validateFixture(entry: FixtureEntry): SequenceFailure? {
        val validator = ForgeCliSequenceValidator()
        parseEvents(entry).forEachIndexed { index, event ->
            val result = validator.validate(event)
            if (result is ValidationResult.Violated) return SequenceFailure(index, result)
        }
        return null
    }

    /** 测试用“笨实现”：故意只保留规则②，用来证明另外两条 invalid 不会碰巧被它拦住。 */
    private fun firstSeqOnlyViolation(entry: FixtureEntry): Int? {
        val lastSeq = mutableMapOf<Pair<LogSource, String?>, Long>()
        parseEvents(entry).forEachIndexed { index, event ->
            if (event is LogEvent) {
                val key = event.source to event.jobId
                val previous = lastSeq[key]
                if (previous != null && event.seq <= previous) return index
                lastSeq[key] = event.seq
            }
        }
        return null
    }

    private fun sequenceFixtures(): List<FixtureEntry> {
        val root = fixturesRoot()
        val manifest = File(root, "manifest.json")
        if (!manifest.isFile) fail("manifest.json 不存在：${manifest.absolutePath}")
        val entries = JsonParser.parseString(manifest.readText()).asJsonObject
            .getAsJsonArray("fixtures")
            .map { it.asJsonObject }
            .map {
                FixtureEntry(
                    id = it.get("id").asString,
                    file = it.get("file").asString,
                    schema = it.get("schema").asString,
                    valid = it.get("valid").asBoolean,
                )
            }
            .filter { it.schema == "ideEventSequence" }
        assertEquals(9, entries.size, "ideEventSequence fixture 数量变化时必须显式复核测试覆盖")
        return entries
    }

    private fun parseEvents(entry: FixtureEntry): List<ForgeCliEvent> {
        val file = File(fixturesRoot(), entry.file)
        if (!file.isFile) fail("${entry.id} 的 fixture 不存在：${file.absolutePath}")
        val root = JsonParser.parseString(file.readText())
        if (!root.isJsonArray) fail("${entry.id} 根节点不是事件数组：${file.absolutePath}")

        return root.asJsonArray.mapIndexed { index, json ->
            when (val parsed = parser.parse(json.toString())) {
                is ForgeCliEventParser.ParseResult.Ok -> parsed.event as? ForgeCliEvent
                    ?: fail("${entry.id} 第${index + 1}行不是 CLI 事件：${parsed.event}")
                is ForgeCliEventParser.ParseResult.Failed ->
                    fail("${entry.id} 第${index + 1}行单行解析失败（不属于序列 validator 责任）：${parsed.reason}")
            }
        }
    }

    private fun fixturesRoot(): File {
        var dir: File? = File(".").absoluteFile
        while (dir != null) {
            val candidate = File(dir, "ide-protocol/fixtures")
            if (candidate.isDirectory) return candidate
            dir = dir.parentFile
        }
        fail("找不到 ide-protocol/fixtures（从 ${File(".").absolutePath} 起逐级向上查找均未命中）")
    }

    private fun status(jobId: String, status: JobStatus) = StatusEvent(
        jobId = jobId,
        jobStatus = status,
        runnerPhase = null,
        timestamp = 1,
        errorCode = null,
    )

    private fun log(
        jobId: String?,
        source: LogSource,
        transport: LogTransport?,
        seq: Long,
    ) = LogEvent(
        jobId = jobId,
        source = source,
        transport = transport,
        stream = LogStream.STDOUT,
        seq = seq,
        line = "test",
    )

    private fun assertOk(result: ValidationResult) {
        assertIs<ValidationResult.Ok>(result)
    }
}
