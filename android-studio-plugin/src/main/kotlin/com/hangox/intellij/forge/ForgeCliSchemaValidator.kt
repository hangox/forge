package com.hangox.intellij.forge

import com.fasterxml.jackson.databind.JsonNode
import com.fasterxml.jackson.databind.ObjectMapper
import com.networknt.schema.JsonSchema
import com.networknt.schema.JsonSchemaFactory
import com.networknt.schema.SpecVersion

/**
 * `ide-protocol/schema/ideEvent.json` 的单事件 fail-closed 校验器。
 *
 * Gson 对 Kotlin data class 会用 Unsafe 绕过构造器：缺字段、非法 enum、数值默认值都可能静默变成 null/0/false。
 * 因而不能逐个事件手写补丁；这里加载 anyOf 总 schema，使新增事件自动继承 required/enum/minimum/XOR/
 * additionalProperties 等约束。跨事件时序/seq 唯一性不属于 JSON Schema，交给每个 CLI 进程独有的
 * ForgeCliSequenceValidator（另行接线）。
 *
 * ⚠️ 首次接线，未真机验证：networknt + Jackson 会打进插件 ZIP；AS 261 平台自带 Jackson 的类加载兼容性
 * 必须在真实 IDE 里验证。schema 资源缺失/加载失败一律返回失败，不允许降级为 Gson 直解析。
 */
class ForgeCliSchemaValidator private constructor(
    private val mapper: ObjectMapper,
    private val schema: JsonSchema,
) {
    sealed interface Verdict {
        data object Valid : Verdict
        data class Invalid(val reasons: List<String>) : Verdict
    }

    fun validate(line: String): Verdict = try {
        val node = mapper.readTree(line)
        val errors = schema.validate(node)
        if (errors.isEmpty()) {
            Verdict.Valid
        } else {
            // 失败原因是诊断的一部分：数组根错误和真正违反 event 约束不能同形。
            Verdict.Invalid(errors.map { it.message }.sorted())
        }
    } catch (error: Exception) {
        Verdict.Invalid(listOf("schema 输入/校验异常：${error.message ?: error.javaClass.simpleName}"))
    }

    companion object {
        const val RESOURCE_PATH = "ide-protocol/schema/ideEvent.json"

        fun load(classLoader: ClassLoader = ForgeCliSchemaValidator::class.java.classLoader): ForgeCliSchemaValidator {
            val schemaStream = classLoader.getResourceAsStream(RESOURCE_PATH)
                ?: error("插件资源缺少 $RESOURCE_PATH；不得跳过协议校验")
            schemaStream.use { input ->
                val mapper = ObjectMapper()
                val factory = JsonSchemaFactory.getInstance(SpecVersion.VersionFlag.V7)
                return ForgeCliSchemaValidator(mapper, factory.getSchema(input))
            }
        }
    }
}
