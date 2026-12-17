package com.hangox.intellij.forge.ui

import com.hangox.intellij.forge.recovery.RecoveryDecision

/**
 * T17 纯模型：恢复横幅的呈现视图模型（08-取消与会话恢复.md §2.2 的三个动作）。
 *
 * [ForgeRecoveryStartupActivity] 已经用纯函数 [com.hangox.intellij.forge.recovery.decideRecovery]
 * 算出决策，本文件只把决策映射成「UI 该画什么」——纯函数可 JVM 单测；Swing 横幅组件
 * （RecoveryBannerPanel）只做「视图模型 → 组件」，不再算一遍显示逻辑。
 */
sealed interface RecoveryBannerViewModel {
    /** 无恢复会话 / 远端已终态：不显示横幅。 */
    data object Hidden : RecoveryBannerViewModel

    /** 远端仍非终态（或 inspect 拿不到状态）：重新订阅 / 取消远端 / 忽略并保留运行。 */
    data class Recoverable(val jobId: String) : RecoveryBannerViewModel

    /** 远端 succeeded 但未部署：下载并部署 / 仅下载 / 忽略。 */
    data class DeployPending(val jobId: String) : RecoveryBannerViewModel
}

/** [RecoveryDecision] → 横幅视图模型（纯）。None 映射为 [RecoveryBannerViewModel.Hidden]。 */
fun renderRecoveryBanner(decision: RecoveryDecision): RecoveryBannerViewModel = when (decision) {
    is RecoveryDecision.None -> RecoveryBannerViewModel.Hidden
    is RecoveryDecision.Recoverable -> RecoveryBannerViewModel.Recoverable(decision.jobId)
    is RecoveryDecision.DeployPending -> RecoveryBannerViewModel.DeployPending(decision.jobId)
}
