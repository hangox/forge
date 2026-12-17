package com.hangox.intellij.forge.ui

import com.hangox.intellij.forge.recovery.RecoveryDecision
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertIs

/**
 * T17 恢复横幅纯模型的 JVM 单测：决策 → 视图模型的映射（None 隐藏、Recoverable/DeployPending
 * 带 jobId）。UI 横幅组件只做「视图模型 → Swing」，映射逻辑在这里钉住。
 */
class ForgeRecoveryBannerModelTest {

    @Test
    fun `None → Hidden 不显示横幅`() {
        assertIs<RecoveryBannerViewModel.Hidden>(renderRecoveryBanner(RecoveryDecision.None))
    }

    @Test
    fun `Recoverable → 带 jobId 的 Recoverable 视图`() {
        val vm = renderRecoveryBanner(RecoveryDecision.Recoverable("job_1"))
        assertIs<RecoveryBannerViewModel.Recoverable>(vm)
        assertEquals("job_1", (vm as RecoveryBannerViewModel.Recoverable).jobId)
    }

    @Test
    fun `DeployPending → 带 jobId 的 DeployPending 视图`() {
        val vm = renderRecoveryBanner(RecoveryDecision.DeployPending("job_9"))
        assertIs<RecoveryBannerViewModel.DeployPending>(vm)
        assertEquals("job_9", (vm as RecoveryBannerViewModel.DeployPending).jobId)
    }
}
