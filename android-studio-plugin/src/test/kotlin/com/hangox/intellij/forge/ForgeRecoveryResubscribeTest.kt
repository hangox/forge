package com.hangox.intellij.forge

import com.hangox.intellij.forge.recovery.RecoveryDecision
import kotlin.test.Test
import kotlin.test.assertEquals

/** 重订阅横幅只在 attach 成功后清除；失败反馈与显式 retry 状态留 ④b。 */
class ForgeRecoveryResubscribeTest {

    @Test
    fun `重订阅失败保留 Recoverable 入口`() {
        val current = RecoveryDecision.Recoverable("job_example")
        val failed = ForgeCliProcessManager.RunResult(exitCode = 3, protocolViolation = null)
        val protocolFailed = ForgeCliProcessManager.RunResult(exitCode = 2, protocolViolation = "bad line")

        assertEquals(current, recoveryDecisionAfterResubscribe(current, failed))
        assertEquals(current, recoveryDecisionAfterResubscribe(current, protocolFailed))
    }

    @Test
    fun `重订阅成功清除横幅`() {
        val current = RecoveryDecision.Recoverable("job_example")
        val succeeded = ForgeCliProcessManager.RunResult(exitCode = 0, protocolViolation = null)

        assertEquals(RecoveryDecision.None, recoveryDecisionAfterResubscribe(current, succeeded))
    }
}
