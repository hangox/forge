package com.hangox.intellij.forge

import com.google.gson.Gson
import com.google.gson.JsonParseException
import com.google.gson.JsonParser
import com.hangox.intellij.forge.model.ArtifactCompletedEvent
import com.hangox.intellij.forge.model.ArtifactStartedEvent
import com.hangox.intellij.forge.model.CompletedEvent
import com.hangox.intellij.forge.model.ContextEvent
import com.hangox.intellij.forge.model.ErrorEvent
import com.hangox.intellij.forge.model.ExecutionStatsEvent
import com.hangox.intellij.forge.model.ForgeCliEvent
import com.hangox.intellij.forge.model.ForgeEvent
import com.hangox.intellij.forge.model.HookStepFinishedEvent
import com.hangox.intellij.forge.model.HookStepStartedEvent
import com.hangox.intellij.forge.model.JobSubmittedEvent
import com.hangox.intellij.forge.model.LogEvent
import com.hangox.intellij.forge.model.QueueEvent
import com.hangox.intellij.forge.model.RunnerAllocatedEvent
import com.hangox.intellij.forge.model.SessionStartedEvent
import com.hangox.intellij.forge.model.StatusEvent
import com.hangox.intellij.forge.model.SyncCompletedEvent
import com.hangox.intellij.forge.model.UncertainEvent
import com.hangox.intellij.forge.model.WarningEvent

/**
 * forge CLI machine-mode stdout 的逐行解析器（NDJSON）。
 *
 * 每行必须是一个合法协议事件（`{"event": "..."}` 判别 + 各事件自己的字段）。任何非 JSON 行、
 * 未知 `event` 值、缺判别字段，都视为协议破坏——返回 [ParseResult.Failed]，由调用方终止解析并
 * 给出 CLI 版本/原始行诊断（05-CLI与IDE协议.md §四「NDJSON 输出纯净性」）。
 *
 * 用 Gson 手写反序列化（跟 T5 Rust 侧手写 serde 同一思路：不引入 ide-protocol 的生成链）。
 * 反序列化只用于把 CLI 事实喂给 reducer，是运行时功能。
 */
class ForgeCliEventParser(
    private val gson: Gson = Gson(),
    private val schemaValidatorResult: Result<ForgeCliSchemaValidator> = runCatching { ForgeCliSchemaValidator.load() },
) {

    sealed interface ParseResult {
        data class Ok(val event: ForgeEvent) : ParseResult
        data class Failed(val line: String, val reason: String) : ParseResult
    }

    fun parse(line: String): ParseResult {
        val trimmed = line.trim()
        if (trimmed.isEmpty()) return ParseResult.Failed(line, "空行")

        val root = try {
            JsonParser.parseString(trimmed)
        } catch (error: JsonParseException) {
            return ParseResult.Failed(line, "非合法 JSON：${error.message}")
        }
        if (!root.isJsonObject) return ParseResult.Failed(line, "根节点不是 JSON 对象")

        val obj = root.asJsonObject
        val eventName = try {
            obj.get("event")?.asString
        } catch (error: IllegalStateException) {
            return ParseResult.Failed(line, "event 字段不是字符串")
        } ?: return ParseResult.Failed(line, "缺少 event 字段")
        if (eventName !in KNOWN_EVENT_NAMES) return ParseResult.Failed(line, "未知 event 类型：$eventName")

        // 先以 schema 真相源验证，再让 Gson 映射 Kotlin 模型。不能反过来：Gson Unsafe 会把缺字段/非法 enum
        // 静默塞进非空属性，令一条损坏 CLI 输出伪装成 reducer 事实。
        val validator = schemaValidatorResult.getOrElse { error ->
            return ParseResult.Failed(line, "协议 schema 不可用：${error.message ?: error.javaClass.simpleName}")
        }
        when (val verdict = validator.validate(trimmed)) {
            ForgeCliSchemaValidator.Verdict.Valid -> Unit
            is ForgeCliSchemaValidator.Verdict.Invalid -> {
                return ParseResult.Failed(line, "协议 schema 校验失败：${verdict.reasons.take(3).joinToString("；")}")
            }
        }

        val event = try {
            when (eventName) {
                "session_started" -> gson.fromJson(trimmed, SessionStartedEvent::class.java)
                "context" -> gson.fromJson(trimmed, ContextEvent::class.java)
                "job_submitted" -> gson.fromJson(trimmed, JobSubmittedEvent::class.java)
                "runner_allocated" -> gson.fromJson(trimmed, RunnerAllocatedEvent::class.java)
                "status" -> gson.fromJson(trimmed, StatusEvent::class.java)
                "queue" -> gson.fromJson(trimmed, QueueEvent::class.java)
                "uncertain" -> gson.fromJson(trimmed, UncertainEvent::class.java)
                "sync_completed" -> gson.fromJson(trimmed, SyncCompletedEvent::class.java)
                "execution_stats" -> gson.fromJson(trimmed, ExecutionStatsEvent::class.java)
                "log" -> gson.fromJson(trimmed, LogEvent::class.java)
                "hook_step_started" -> gson.fromJson(trimmed, HookStepStartedEvent::class.java)
                "hook_step_finished" -> gson.fromJson(trimmed, HookStepFinishedEvent::class.java)
                "artifact_started" -> gson.fromJson(trimmed, ArtifactStartedEvent::class.java)
                "artifact_completed" -> gson.fromJson(trimmed, ArtifactCompletedEvent::class.java)
                "warning" -> gson.fromJson(trimmed, WarningEvent::class.java)
                "error" -> gson.fromJson(trimmed, ErrorEvent::class.java)
                "completed" -> gson.fromJson(trimmed, CompletedEvent::class.java)
                else -> return ParseResult.Failed(line, "未知 event 类型：$eventName")
            }
        } catch (error: JsonParseException) {
            return ParseResult.Failed(line, "事件字段解析失败：${error.message}")
        }

        return ParseResult.Ok(event)
    }

    companion object {
        /** Kotlin model discriminator；schema 负责字段约束，新增事件仍必须在映射联合中显式落一个模型。 */
        internal val KNOWN_EVENT_NAMES = setOf(
            "session_started", "context", "job_submitted", "runner_allocated", "status", "queue", "uncertain",
            "sync_completed", "execution_stats", "log", "artifact_started", "artifact_completed", "warning", "error", "completed",
            "hook_step_started", "hook_step_finished",
        )

        /** 默认共享实例（无状态，线程安全）。 */
        val default = ForgeCliEventParser()
    }
}
