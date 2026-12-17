package com.hangox.intellij.forge.recovery

import com.google.gson.Gson
import com.google.gson.JsonObject
import com.google.gson.JsonParser
import com.hangox.intellij.forge.model.SessionState
import com.hangox.intellij.forge.model.TerminalJobStatus
import com.hangox.intellij.forge.run.inspectStatusToTerminal
import java.nio.file.Path

/**
 * T15 纯模型：会话持久化内容 + 恢复决策 + 关闭策略（08-取消与会话恢复.md §二）。
 *
 * 只依赖纯 Kotlin + T8 的 [SessionState]/[TerminalJobStatus]（均无 AS 依赖），可普通 JVM 单测。
 * 三个反证（10 篇 3.2）：
 *
 * 1. **IDE 重开后把远端构建当作不存在**——[decideRecovery] 对「有持久化 jobId 且远端仍非终态」
 *    必须返回 [RecoveryDecision.Recoverable]，而不是 [RecoveryDecision.None]；笨实现「持久化了但
 *    项目重开时当不存在」会被 `decideRecovery 非 None` 这条断言拦住。
 * 2. **Stop 永远只 kill 本地进程**——由 T11 的 [decideStop]（run 包）钉住：job 非终态 → CancelRemote。
 * 3. **Stop 永远调用远端 cancel（含 job 已终态）**——同样由 T11 [decideStop] 钉住：已终态 → LocalOnly。
 *    2/3 的测试在 T11 ForgeStopDeciderTest，T15 不重复实现 Stop 语义。
 *
 * 关闭策略单独一条：默认 detach（close 不杀远端），只有用户显式开启「关闭时取消远端」才取消。
 */

/**
 * 持久化的会话事实（08 §2.1，**不含凭据**——jobSecret 由 CLI/manager 在 attach 时重取，
 * 不进入 IDE state）。
 *
 * @param jobId 远端 job id，恢复的主键；也是「有未完成会话」的唯一判据。
 * @param sourceConfigurationId 源 Run Configuration 的稳定标识（诊断展示用）。
 * @param submittedAt 提交时间戳（展示用，0 = 未知）。
 * @param lastKnownJobStatus 最后已知远端状态（展示用，恢复横幅上显示「running · 已运行 6m18s」）。
 * @param artifactPaths 已校验产物本地路径（终态成功但未部署时提供 Pull/Install 的依据）。
 * @param deploymentTargetSummary 部署目标**展示摘要**（08 §2.1：target id 跨重启稳定性未验证，
 *   只存展示摘要，不存可跨重启映射的 target id；恢复部署时要求重选设备）。
 */
data class SessionRecord(
    val jobId: String,
    val workspaceTag: String? = null,
    val sourceConfigurationId: String? = null,
    val submittedAt: Long = 0,
    val lastKnownJobStatus: String? = null,
    val artifactPaths: List<String> = emptyList(),
    val deploymentTargetSummary: List<String> = emptyList(),
)

/** 恢复决策：项目打开时基于持久化记录 + inspect 结果决定 Overview 顶部显示什么。 */
sealed interface RecoveryDecision {
    /** 无未完成会话（没有持久化 jobId，或远端已 failed/expired/canceled）：不显示恢复横幅。 */
    data object None : RecoveryDecision

    /** 远端仍非终态（或 inspect 拿不到状态）：显示「重新订阅 / 取消远端构建 / 忽略并保留运行」。 */
    data class Recoverable(val jobId: String) : RecoveryDecision

    /** 远端已 succeeded 但尚未部署：显示「下载并部署 / 仅下载 / 忽略」（UC-37）。 */
    data class DeployPending(val jobId: String) : RecoveryDecision
}

/**
 * 恢复决策（08 §2.2 步骤 2-6）。
 *
 * - 无持久化 jobId → [RecoveryDecision.None]。
 * - inspect 状态非终态（或 inspect 失败拿不到状态）→ [RecoveryDecision.Recoverable]——宁可显示
 *   恢复横幅让用户决定，也不把「拿不到状态」当成「远端已结束」。
 * - succeeded → [RecoveryDecision.DeployPending]。
 * - failed / expired / canceled → [RecoveryDecision.None]。
 *
 * @param record 上次持久化的会话记录；null = 没有未完成会话。
 * @param inspectStatus `forge inspect --output json` 返回的 status 字符串；null = inspect 失败/未执行。
 */
fun decideRecovery(record: SessionRecord?, inspectStatus: String?): RecoveryDecision {
    val jobId = record?.jobId ?: return RecoveryDecision.None
    return when (inspectStatus?.let(::inspectStatusToTerminal)) {
        null -> RecoveryDecision.Recoverable(jobId)
        TerminalJobStatus.SUCCEEDED -> RecoveryDecision.DeployPending(jobId)
        else -> RecoveryDecision.None
    }
}

/** 关闭策略（08 §2.3 / UC-18）。 */
enum class CloseAction {
    /** 默认：detach，不取消远端构建，只持久化恢复信息、停本地子任务。 */
    DETACH,

    /** 用户显式开启「关闭项目时取消远端构建」：发 cancel 请求（不等终态阻塞退出）。 */
    CANCEL_REMOTE,
}

/**
 * 关闭动作决策。默认 detach；只有「有活跃远端 job 且用户开启设置」才取消远端。
 * 反证落点：`closePolicy(hasActiveJob=true, cancelOnCloseEnabled=false)` → DETACH——
 * 「close 默认不杀远端」的笨实现（永远取消）会被这条断言拦住。
 */
fun closePolicy(hasActiveJob: Boolean, cancelOnCloseEnabled: Boolean): CloseAction =
    if (hasActiveJob && cancelOnCloseEnabled) CloseAction.CANCEL_REMOTE else CloseAction.DETACH

/**
 * 从当前会话归约出可持久化的 [SessionRecord]（无 jobId 返回 null = 无可恢复会话）。
 * 只取恢复真正需要的字段，不落任何凭据。
 */
fun sessionRecordOf(session: SessionState?, sourceConfigurationId: String? = null): SessionRecord? {
    val jobId = session?.jobId ?: return null
    return SessionRecord(
        jobId = jobId,
        sourceConfigurationId = sourceConfigurationId,
        lastKnownJobStatus = session.remote.status?.name ?: session.remote.terminal?.name,
        artifactPaths = session.artifacts.verified.map { it.localPath },
        deploymentTargetSummary = session.plan.deployTargets,
    )
}

/** 恢复重订阅命令：`forge attach <jobId> --output ndjson`（05 §二命令面）。 */
fun attachCommand(forgeExecutable: Path, jobId: String): List<String> =
    listOf(forgeExecutable.toString(), "attach", jobId, "--output", "ndjson")

/** 无持久化 jobId 时的兜底命令；当前没有运行时入口，只统一 argv[0] 契约。 */
fun attachLastCommand(forgeExecutable: Path): List<String> =
    listOf(forgeExecutable.toString(), "attach", "--last", "--output", "ndjson")

/** 恢复前查状态：`forge inspect <jobId> --output json`（08 §2.2 步骤 2）。 */
fun inspectCommand(forgeExecutable: Path, jobId: String): List<String> =
    listOf(forgeExecutable.toString(), "inspect", jobId, "--output", "json")

private val recoveryGson = Gson()

/**
 * [SessionRecord] → 持久化 JSON。只序列化本数据类的公开字段；不含凭据（jobSecret 不进 IDE state）。
 */
fun sessionRecordToJson(record: SessionRecord): String = recoveryGson.toJson(record)

/**
 * JSON → [SessionRecord]（持久化读取）。
 *
 * 返回 null 表示「无可恢复会话」（空白 / 非 JSON / jobId 缺失或为空）——调用方按 None 处理，
 * 而不是把「读不到」当成「远端已结束」。
 */
fun sessionRecordFromJson(json: String): SessionRecord? {
    if (json.isBlank()) return null
    val root = runCatching { JsonParser.parseString(json) }.getOrNull() ?: return null
    if (!root.isJsonObject) return null
    val obj = root.asJsonObject
    val jobId = obj.get("jobId")?.takeIf { !it.isJsonNull }?.asString ?: return null
    if (jobId.isBlank()) return null
    return SessionRecord(
        jobId = jobId,
        workspaceTag = obj.stringOrNull("workspaceTag"),
        sourceConfigurationId = obj.stringOrNull("sourceConfigurationId"),
        submittedAt = obj.longOrZero("submittedAt"),
        lastKnownJobStatus = obj.stringOrNull("lastKnownJobStatus"),
        artifactPaths = obj.stringArrayOrEmpty("artifactPaths"),
        deploymentTargetSummary = obj.stringArrayOrEmpty("deploymentTargetSummary"),
    )
}

private fun JsonObject.stringOrNull(key: String): String? =
    get(key)?.takeIf { !it.isJsonNull }?.takeIf { it.isJsonPrimitive }?.asString

private fun JsonObject.longOrZero(key: String): Long =
    get(key)?.takeIf { !it.isJsonNull }?.takeIf { it.isJsonPrimitive }?.asLong ?: 0L

private fun JsonObject.stringArrayOrEmpty(key: String): List<String> =
    runCatching {
        get(key)?.takeIf { it.isJsonArray }?.asJsonArray
            ?.mapNotNull { element -> element.takeIf { !it.isJsonNull && it.isJsonPrimitive }?.asString }
    }.getOrNull() ?: emptyList()
