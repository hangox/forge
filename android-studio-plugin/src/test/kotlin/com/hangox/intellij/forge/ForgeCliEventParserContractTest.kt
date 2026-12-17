package com.hangox.intellij.forge

import com.google.gson.JsonParser
import com.hangox.intellij.forge.cli.CapabilityVerdict
import com.hangox.intellij.forge.cli.capabilityVerdict
import com.hangox.intellij.forge.cli.parseCapabilityHandshake
import java.io.File
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertTrue
import kotlin.test.fail

/**
 * 协议契约测试：**真读** `ide-protocol/fixtures/` 目录下的 fixture 文件，逐条喂给
 * [ForgeCliEventParser]，断言 valid 全部解析成功、invalid 全部 fail-closed。
 *
 * 【为什么要有这个，而不是复用 ForgeCliEventParserTest】
 * 那个测试的类注释写着"与 ide-protocol/fixtures/valid 逐字对齐（drift 检测的 Kotlin 侧落点）"，
 * 但它用的是**内联 JSON 字面量**——fixture 文件真的改了字段名，它一行都不会红。
 * 声称的机制（drift 检测）和实际机制（手抄副本的自洽断言）对不上。本测试补的就是这一层：
 * 唯一真相源是磁盘上的 fixture 文件，任何一侧漂移都在这里当场报错。
 *
 * 【三类 fixture，只有第一类归 parser 管】
 * 按 manifest 的 `schema` 字段分：
 *  1. **单事件类**（`ideEvent` / `sessionStarted` / `log` / `jobSubmitted` …）——parser 的责任，
 *     本测试完整覆盖：valid 必须 Ok，invalid 必须 Failed。
 *  2. **序列类**（`ideEventSequence`）——违规在事件之间的顺序/编号上（如 running 早于 queued、
 *     runner log 的 seq 重复），**逐行看每一行都合法**，parser 结构上不可能拦住。需要一个
 *     `ForgeCliSequenceValidator`，交给专用序列测试覆盖。
 *  3. **握手类**（`capabilityHandshake` / `pluginAuditEvent`）——不走 NDJSON 事件流，
 *     握手在本文件独立验证，审计交给 writer 测试。
 *
 * 【本测试自己的防坏探针】
 * 每次运行都先打印**扫描到的原始清单**（三类各多少、逐个 id），再打印**逐条判定结果**。
 * 理由是本仓库反复踩过的那类事故：判定语句与它声称判定的事实之间没有因果连接时，
 * 失败输出和成功完全同形。所以这里不只打印结论——先打印"我看到了什么"，
 * 再打印"我据此判定了什么"，两者矛盾时能当场被人看出来。
 * 另外 [fixturesRoot] 找不到目录、或某类 fixture 数量为 0 时直接 fail，
 * 避免"没扫到任何东西"被显示成"全部通过"。
 */
class ForgeCliEventParserContractTest {

    private val parser = ForgeCliEventParser.default

    /** manifest 里一条 fixture 的元信息。 */
    private data class FixtureEntry(val id: String, val file: String, val schema: String, val valid: Boolean)

    /** 走 NDJSON 事件流、由 parser 负责的 schema 之外的两类（本测试只列出不断言）。 */
    private val sequenceSchema = "ideEventSequence"
    private val nonStreamSchemas = setOf("capabilityHandshake", "pluginAuditEvent")

    /**
     * 单事件类 schema 的显式名单。
     *
     * 【为什么要显式列，而不是"除了序列和非流式，剩下的都算单事件"】
     * 那种写法有一个安静的失效方式：将来 ide-protocol 新增一个**非事件**的 schema
     * （某种元数据、报告、配置之类），它会被默认归进单事件类，然后被当成 NDJSON 事件
     * 喂给 parser —— 断言失败的原因会指向 parser，而真正的错在分类。
     * 显式名单配合 [assertSchemaTaxonomyComplete] 的并集断言，使得"新增了 schema 却没分类"
     * 变成一条当场失败的测试，而不是一次静默误分类。
     */
    private val singleEventSchemas = setOf(
        "ideEvent", "sessionStarted", "context", "jobSubmitted", "runnerAllocated",
        "status", "queue", "uncertain", "syncCompleted", "executionStats", "log",
        "artifactStarted", "artifactCompleted", "warning", "error", "completed",
        "hookStepStarted", "hookStepFinished",
    )

    private fun repoRoot(): File {
        // gradle test 的工作目录是 android-studio-plugin/；ide-protocol 是它的同级目录。
        // 逐级向上找，避免因 IDE 或 CI 换了工作目录就静默跳过整个测试。
        var dir: File? = File(".").absoluteFile
        while (dir != null) {
            if (File(dir, "ide-protocol/fixtures").isDirectory) return dir
            dir = dir.parentFile
        }
        fail("找不到 ide-protocol/fixtures 目录（从 ${File(".").absolutePath} 起逐级向上查找均未命中）")
    }

    private fun fixturesRoot(): File = File(repoRoot(), "ide-protocol/fixtures")

    /**
     * 断言"三个分类集合的并集"恰好等于 `ide-protocol/schema/` 下实际存在的 schema。
     * 多出来或少掉一个都当场失败，逼着新增 schema 的人明确它属于哪一类。
     * （`_index.json` 是索引不是 schema，排除。）
     */
    private fun assertSchemaTaxonomyComplete() {
        val schemaDir = File(repoRoot(), "ide-protocol/schema")
        if (!schemaDir.isDirectory) fail("找不到 ide-protocol/schema 目录：${schemaDir.absolutePath}")
        val onDisk = schemaDir.listFiles { f -> f.name.endsWith(".json") && f.name != "_index.json" }
            ?.map { it.nameWithoutExtension }?.toSet()
            ?: fail("无法列出 ${schemaDir.absolutePath}")
        val classified = singleEventSchemas + sequenceSchema + nonStreamSchemas

        println("=== schema 分类完整性（原始事实）===")
        println("磁盘上的 schema（除 _index）：${onDisk.size} 个")
        println("已分类：${classified.size} 个 = 单事件 ${singleEventSchemas.size} + 序列 1 + 非事件流 ${nonStreamSchemas.size}")

        val unclassified = onDisk - classified
        val phantom = classified - onDisk
        if (unclassified.isNotEmpty()) {
            fail(
                "ide-protocol/schema 下有 ${unclassified.size} 个 schema 未被本测试分类：$unclassified\n" +
                    "请把它加进 singleEventSchemas / sequenceSchema / nonStreamSchemas 之一。" +
                    "不分类的话它会被默认当成单事件喂给 parser，失败原因会误指向 parser。",
            )
        }
        if (phantom.isNotEmpty()) {
            fail("本测试分类里有 ${phantom.size} 个 schema 在磁盘上不存在（已删除或改名？）：$phantom")
        }
        println("✅ 分类完整，无未归类、无幽灵条目")
        println()
    }

    private fun loadManifest(root: File): List<FixtureEntry> {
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
        if (entries.isEmpty()) fail("manifest.json 里没有任何 fixture 条目——扫描到 0 条不等于全部通过")
        return entries
    }

    /** 把 fixture 文件读成"若干行 NDJSON"：数组根展开成多行，对象根就是单行。 */
    private fun readEventLines(file: File): List<String> {
        val root = JsonParser.parseString(file.readText())
        return when {
            root.isJsonArray -> root.asJsonArray.map { it.toString() }
            root.isJsonObject -> listOf(root.toString())
            else -> fail("fixture 根节点既不是对象也不是数组：${file.path}")
        }
    }

    @Test
    fun `握手模型与仓库协议样本同步，既接受现役特性也拒绝错误版本或未知特性`() {
        val root = fixturesRoot()
        val fixtures = loadManifest(root).filter { it.schema == "capabilityHandshake" }
        assertTrue(fixtures.any { it.valid } && fixtures.any { !it.valid }, "握手协议必须包含正反样本")
        for (fixture in fixtures) {
            val handshake = parseCapabilityHandshake(File(root, fixture.file).readText())
            val compatible = capabilityVerdict(handshake) == CapabilityVerdict.Compatible
            assertEquals(fixture.valid, compatible, fixture.id)
        }
    }

    @Test
    fun `ide-protocol fixtures 与 parser 的契约`() {
        assertSchemaTaxonomyComplete()

        val root = fixturesRoot()
        val all = loadManifest(root)

        // manifest 里出现了名单外的 schema —— 当场失败，不默默归入单事件类。
        val unknown = all.map { it.schema }.toSet() - singleEventSchemas - sequenceSchema - nonStreamSchemas
        if (unknown.isNotEmpty()) {
            fail("manifest.json 里出现了未分类的 schema：$unknown（引用它的 fixture：" +
                all.filter { it.schema in unknown }.joinToString { it.id } + "）")
        }

        val streamFixtures = all.filter { it.schema in singleEventSchemas }
        val sequenceFixtures = all.filter { it.schema == sequenceSchema }
        val nonStreamFixtures = all.filter { it.schema in nonStreamSchemas }

        // ── 原始事实（不经过任何判定逻辑）──
        println("=== 扫描到的 fixture 清单（原始事实，未经判定）===")
        println("fixtures 目录：${root.absolutePath}")
        println("manifest 总条目：${all.size}")
        println("① 单事件类（parser 负责，本测试断言）：${streamFixtures.size}")
        streamFixtures.forEach { println("     [${if (it.valid) "valid  " else "INVALID"}] ${it.schema.padEnd(18)} ${it.id}") }
        println("② 序列类（交给 ForgeCliSequenceValidator 独立覆盖）：${sequenceFixtures.size}")
        sequenceFixtures.forEach { println("     [${if (it.valid) "valid  " else "INVALID"}] ${it.id}") }
        println("③ 非事件流类（握手/审计，各自路径负责，本测试不断言）：${nonStreamFixtures.size}")
        nonStreamFixtures.forEach { println("     [${if (it.valid) "valid  " else "INVALID"}] ${it.schema.padEnd(18)} ${it.id}") }

        if (streamFixtures.isEmpty()) {
            fail("单事件类 fixture 为 0——本测试什么都没验，不能算通过")
        }
        if (streamFixtures.none { !it.valid }) {
            fail("单事件类里没有任何 invalid fixture——fail-closed 这一半完全没被验证")
        }

        // ── 逐条判定 ──
        println()
        println("=== 逐条判定（期望 vs 实际）===")
        val violations = mutableListOf<String>()
        for (entry in streamFixtures) {
            val file = File(root, entry.file)
            if (!file.isFile) {
                violations += "${entry.id}：manifest 指向的文件不存在（${entry.file}）"
                continue
            }
            val lines = readEventLines(file)
            val results = lines.map { parser.parse(it) }
            val failedIndex = results.indexOfFirst { it is ForgeCliEventParser.ParseResult.Failed }

            val actual = if (failedIndex < 0) {
                "全部 ${lines.size} 行 Ok"
            } else {
                val failed = results[failedIndex] as ForgeCliEventParser.ParseResult.Failed
                "第 ${failedIndex + 1} 行 Failed（${failed.reason}）"
            }
            val expected = if (entry.valid) "全部 Ok" else "某一行 Failed"
            val pass = entry.valid == (failedIndex < 0)
            println("  ${if (pass) "✅" else "❌"} ${entry.id.padEnd(52)} 期望=${expected.padEnd(14)} 实际=$actual")

            if (!pass) {
                violations += if (entry.valid) {
                    "${entry.id}：合法 fixture 被拒——$actual"
                } else {
                    "${entry.id}：**非法 fixture 被接受**（fail-open）——$actual；" +
                        "首行原文=${lines.first().take(200)}"
                }
            }
        }

        println()
        if (violations.isEmpty()) {
            println("结论：单事件类 ${streamFixtures.size} 条全部符合契约。")
        } else {
            println("结论：${violations.size} 条违反契约。")
        }

        if (violations.isNotEmpty()) {
            fail(
                "ide-protocol fixture 契约未满足（${violations.size} 条）：\n" +
                    violations.joinToString("\n") { "  - $it" } +
                    "\n\n注：fail-open 意味着损坏/越界的 CLI 输出会被当成合法事实喂进 reducer，" +
                    "UI 会显示一个看似正常但错误的状态——错了但什么都不响。",
            )
        }
    }
}
