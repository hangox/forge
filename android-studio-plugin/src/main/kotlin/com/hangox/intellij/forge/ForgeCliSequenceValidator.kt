package com.hangox.intellij.forge

import com.hangox.intellij.forge.model.ForgeCliEvent
import com.hangox.intellij.forge.model.JobStatus
import com.hangox.intellij.forge.model.LogEvent
import com.hangox.intellij.forge.model.LogSource
import com.hangox.intellij.forge.model.LogTransport
import com.hangox.intellij.forge.model.StatusEvent

/**
 * 校验单个 CLI NDJSON stream 内、无法由逐行 schema 表达的三条跨事件不变量。
 *
 * 本类有意持有会话状态，因此调用方必须为每次 run / attach / recovery 新建实例；共享实例会让
 * 不同 CLI stream 的 status 与 seq 相互污染。逐行字段合法性由 [ForgeCliEventParser] 负责，这里
 * 只实现 `ideEventSequence` 的 status 单调、log seq 递增、活跃 runner transport 三条约束。
 */
class ForgeCliSequenceValidator {

    enum class Invariant {
        STATUS_MONOTONICITY,
        LOG_SEQUENCE,
        RUNNER_LOG_TRANSPORT,
    }

    sealed interface ValidationResult {
        data object Ok : ValidationResult

        data class Violated(
            val invariant: Invariant,
            val reason: String,
        ) : ValidationResult
    }

    /**
     * value 用于判断 runner 日志当前是否属于活跃状态；ranked 保留最近一次可排序状态。
     * `uncertain` 只替换 value，不清空 ranked，既允许后续恢复到原进度，也不会掩盖真正的状态倒退。
     */
    private data class StatusState(
        val value: JobStatus,
        val ranked: RankedStatus?,
    )

    private data class RankedStatus(
        val value: JobStatus,
        val rank: Int,
    )

    private data class LogKey(val source: LogSource, val jobId: String?) {
        override fun toString(): String = "${source.name.lowercase()}:${jobId ?: "<local>"}"
    }

    private val lastStatus = mutableMapOf<String, StatusState>()
    private val lastSeq = mutableMapOf<LogKey, Long>()

    fun validate(event: ForgeCliEvent): ValidationResult = when (event) {
        is StatusEvent -> validateStatus(event)
        is LogEvent -> validateLog(event)
        else -> ValidationResult.Ok
    }

    private fun validateStatus(event: StatusEvent): ValidationResult {
        val previous = lastStatus[event.jobId]
        val previousRanked = previous?.ranked
        val currentRank = STATUS_RANK[event.jobStatus]

        if (currentRank != null && previousRanked != null && currentRank < previousRanked.rank) {
            return ValidationResult.Violated(
                invariant = Invariant.STATUS_MONOTONICITY,
                reason = "规则① status 状态单调：job ${event.jobId} 状态倒退：" +
                    "${previousRanked.value.wireValue()}(${previousRanked.rank}) → " +
                    "${event.jobStatus.wireValue()}($currentRank)",
            )
        }

        lastStatus[event.jobId] = StatusState(
            value = event.jobStatus,
            ranked = if (currentRank == null) previousRanked else RankedStatus(event.jobStatus, currentRank),
        )
        return ValidationResult.Ok
    }

    private fun validateLog(event: LogEvent): ValidationResult {
        val key = LogKey(event.source, event.jobId)
        val previousSeq = lastSeq[key]
        if (previousSeq != null && event.seq <= previousSeq) {
            return ValidationResult.Violated(
                invariant = Invariant.LOG_SEQUENCE,
                reason = "规则② log seq 严格递增：$key 的 seq 倒退或重复：$previousSeq → ${event.seq}",
            )
        }

        if (event.source == LogSource.RUNNER) {
            val jobId = event.jobId
            val status = jobId?.let(lastStatus::get)?.value
            if (status == JobStatus.QUEUED || status == JobStatus.RUNNING) {
                if (event.transport != LogTransport.JOB_TRANSPORT) {
                    return ValidationResult.Violated(
                        invariant = Invariant.RUNNER_LOG_TRANSPORT,
                        reason = "规则③ runner log transport：活跃 job $jobId（${status.wireValue()}）" +
                            "要求 ${LogTransport.JOB_TRANSPORT.wireValue()}，实际 ${event.transport.wireValue()}",
                    )
                }
            }
        }

        // 只有整行通过全部不变量后才推进状态，避免调用方记录并展示一条已经被拒绝的事实。
        lastSeq[key] = event.seq
        return ValidationResult.Ok
    }

    private fun JobStatus.wireValue(): String = name.lowercase()

    private fun LogTransport?.wireValue(): String = when (this) {
        LogTransport.JOB_TRANSPORT -> "job-transport"
        LogTransport.MANAGER_PROXY -> "manager-proxy"
        null -> "null"
    }

    private companion object {
        /** `uncertain` 刻意不在表内：它是展示状态，不推进或重置远程状态进度。 */
        val STATUS_RANK = mapOf(
            JobStatus.WAITING to 0,
            JobStatus.LEASED to 1,
            JobStatus.SYNCING to 2,
            JobStatus.READY to 3,
            JobStatus.QUEUED to 4,
            JobStatus.ASSIGNED to 5,
            JobStatus.RUNNING to 6,
            JobStatus.SUCCEEDED to 7,
            JobStatus.FAILED to 7,
            JobStatus.EXPIRED to 7,
            JobStatus.CANCELED to 7,
        )
    }
}
