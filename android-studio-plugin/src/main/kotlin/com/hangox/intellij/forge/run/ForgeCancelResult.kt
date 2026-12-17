package com.hangox.intellij.forge.run

import com.google.gson.JsonParser
import com.hangox.intellij.forge.model.CompletedEvent
import com.hangox.intellij.forge.model.TerminalJobStatus

/**
 * T11 纯逻辑：把 `forge cancel` / `forge inspect` 的单文档 JSON 响应映射成 reducer 事件。
 *
 * 背景（reviewer T11 MAJOR 的根因）：run 进程被杀后 reducer 唯一的 NDJSON 事件源就没了，
 * 而 `forge cancel --output json` 本身只产出一份单文档 `CancelBuildResponse`，不是流式
 * `completed` 事件。Stop 成功后若不把这份响应对应的终态喂回 reducer，`overall` 会永远卡在
 * IN_PROGRESS。这里就是那个「响应 → 终态事件」的桥（ADR-07：调 cancel 后再 inspect 到远端
 * 终态——cancel 同步取消成功时 cancel 响应本身就是终态确认，无需 inspect）。
 */

/** `forge cancel --output json` 的响应状态（对齐 schema/CancelBuildResponse.json 枚举）。 */
enum class CancelStatus {
    /** 同步取消成功：远端 job 已经 canceled。 */
    CANCELED,

    /** 取消已受理但容器仍在停止中（异步）——需再 inspect 到终态。 */
    CANCEL_REQUESTED,
}

data class CancelResponse(
    val jobId: String,
    val status: CancelStatus,
    /** 仅 --force 路径有；true = force-release 已 fencing。 */
    val fenced: Boolean?,
)

/**
 * 解析 `forge cancel --output json` 的单文档响应。
 *
 * 返回 null 表示 JSON 形状不符合预期（非对象 / 缺 jobId / 缺 status / 未知 status）——
 * 调用方应按「无法确认」处理，而不是当作取消成功。
 */
fun parseCancelResponse(json: String): CancelResponse? {
    val root = try {
        JsonParser.parseString(json.trim())
    } catch (_: Exception) {
        return null
    }
    if (!root.isJsonObject) return null
    val obj = root.asJsonObject
    // ⚠️ 字段抽取也要包进 try：jobId/status/fenced 若是嵌套对象/数组，Gson 的 asString/asBoolean
    // 会抛 UnsupportedOperationException——注释承诺「形状不符一律返回 null」，实现必须兑现，
    // 不能对某一种病态形状直接抛异常（抛出去会中断 pooled thread 的事件喂送，reducer 卡 IN_PROGRESS）。
    return try {
        val jobId = obj.get("jobId")?.takeIf { !it.isJsonNull }?.asString ?: return null
        val status = obj.get("status")?.takeIf { !it.isJsonNull }?.asString ?: return null
        val fenced = obj.get("fenced")?.takeIf { !it.isJsonNull }?.asBoolean
        when (status) {
            "canceled" -> CancelResponse(jobId, CancelStatus.CANCELED, fenced)
            "cancel_requested" -> CancelResponse(jobId, CancelStatus.CANCEL_REQUESTED, fenced)
            else -> null
        }
    } catch (_: Exception) {
        null
    }
}

/**
 * 把 `forge inspect --output json` 的 BuildSnapshot.status（字符串）映射成终态。
 * 非终态（waiting/leased/syncing/ready/queued/assigned/running）返回 null，调用方继续轮询。
 */
fun inspectStatusToTerminal(status: String): TerminalJobStatus? = when (status) {
    "canceled" -> TerminalJobStatus.CANCELED
    "failed" -> TerminalJobStatus.FAILED
    "expired" -> TerminalJobStatus.EXPIRED
    "succeeded" -> TerminalJobStatus.SUCCEEDED
    else -> null
}

/**
 * 由远端终态构造 [CompletedEvent]（Stop 成功后的桥接事件）。
 *
 * exitCode 对齐 run.rs：canceled/failed/expired → 1；succeeded → 0（inspect 只看远端快照，
 * 不含 pull 结果，Stop 语境下 succeeded 只出现在「取消太晚、job 已成功」的边缘情况）。
 * durationMs=0（Stop 路径拿不到真实耗时，字段仅展示）。
 */
fun completedEventFor(jobId: String, terminal: TerminalJobStatus): CompletedEvent =
    CompletedEvent(
        jobId = jobId,
        jobStatus = terminal,
        exitCode = if (terminal == TerminalJobStatus.SUCCEEDED) 0L else 1L,
        durationMs = 0L,
    )
