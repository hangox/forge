package com.hangox.intellij.forge

import com.google.gson.JsonParser
import java.io.InputStreamReader
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertIs

/**
 * Gson Unsafe 的结构性反证：schema 的每类事件仅带 discriminator 时都缺必填字段，必须逐条 fail-closed。
 *
 * 名称不手抄：直接从打包资源 `ideEvent.json` 的 anyOf 常量抽取，所以新增事件会自动进入矩阵。
 * fixture 锁住历史具体样本；本矩阵锁住「所有类型都不可因 Gson 默认值/nullable enum 静默通过」这一机制。
 */
class ForgeCliEventParserSchemaMatrixTest {
    private val parser = ForgeCliEventParser.default

    @Test
    fun `schema 中每类事件仅有 discriminator 时都必须因缺必填字段失败`() {
        val eventNames = schemaEventNames()
        require(eventNames.isNotEmpty()) { "ideEvent schema 不能是空联合，否则矩阵没有验证任何事件" }
        assertEquals(
            eventNames.toSet(),
            ForgeCliEventParser.KNOWN_EVENT_NAMES,
            "schema 事件集合与 Kotlin discriminator 映射必须同步；新增事件不能只改一侧",
        )
        println("schema event types=${eventNames.size}: ${eventNames.joinToString()}")

        for (eventName in eventNames) {
            val result = parser.parse("{\"event\":\"$eventName\"}")
            val failed = assertIs<ForgeCliEventParser.ParseResult.Failed>(
                result,
                "$eventName 缺失 schema 必填字段却被接受；这会重开 Gson Unsafe fail-open 漏洞",
            )
            println("$eventName -> ${failed.reason}")
        }
    }

    @Test
    fun `schema 资源缺失时 parser 必须 fail-closed 而不能回退 Gson`() {
        val missingResource = runCatching {
            ForgeCliSchemaValidator.load(object : ClassLoader(null) {})
        }
        val parserWithoutSchema = ForgeCliEventParser(schemaValidatorResult = missingResource)
        val result = parserWithoutSchema.parse(
            "{\"event\":\"session_started\",\"protocolVersion\":2,\"clientVersion\":\"test\",\"cwd\":\"/tmp\",\"command\":[\"forge\"]}",
        )
        val failed = assertIs<ForgeCliEventParser.ParseResult.Failed>(result)
        require(failed.reason.contains("schema 不可用")) { "资源缺失必须报告 schema 原因，实际：${failed.reason}" }
    }

    private fun schemaEventNames(): List<String> {
        val stream = javaClass.classLoader.getResourceAsStream(ForgeCliSchemaValidator.RESOURCE_PATH)
            ?: error("测试资源缺少 ${ForgeCliSchemaValidator.RESOURCE_PATH}")
        stream.use {
            val root = JsonParser.parseReader(InputStreamReader(it)).asJsonObject
            return buildList {
                root.getAsJsonObject("definitions")
                    .getAsJsonObject("ideEvent")
                    .getAsJsonArray("anyOf")
                    .forEach { collectEventConsts(it, this) }
            }.distinct()
        }
    }

    private fun collectEventConsts(node: com.google.gson.JsonElement, output: MutableList<String>) {
        val obj = node.asJsonObject
        obj.getAsJsonObject("properties")
            ?.getAsJsonObject("event")
            ?.get("const")
            ?.asString
            ?.let(output::add)
        obj.getAsJsonArray("anyOf")?.forEach { collectEventConsts(it, output) }
    }
}
