package com.hangox.intellij.forge

import com.hangox.intellij.forge.model.CompletedEvent
import com.hangox.intellij.forge.model.ForgeCliEvent
import com.hangox.intellij.forge.model.TerminalJobStatus

/** Run 与恢复 attach 共用的流完成约束；每个 CLI 进程独占一个实例。 */
class ForgeCliCompletionValidator {
    private var completed: CompletedEvent? = null

    /** 逐行 schema/sequence 已通过后调用；拒绝重复终态，避免首末两条各自驱动不同成功判定。 */
    fun accept(event: ForgeCliEvent): String? {
        if (event !is CompletedEvent) return null
        if (completed != null) return "同一 CLI 流重复发送 completed 终态事件"
        completed = event
        return null
    }

    /** 仅在 OS 退出码为 0 且 streams 已耗尽时调用；非零退出可以是尚未提交 job 的前置失败。 */
    fun successfulExitViolation(): String? {
        val terminal = completed
            ?: return "forge CLI 退出码为 0，但 NDJSON 缺少 completed 终态事件"
        if (terminal.jobStatus != TerminalJobStatus.SUCCEEDED || terminal.exitCode != 0L) {
            return "forge CLI 退出码为 0，但 completed 声明 " +
                "jobStatus=${terminal.jobStatus}、exitCode=${terminal.exitCode}"
        }
        return null
    }
}
