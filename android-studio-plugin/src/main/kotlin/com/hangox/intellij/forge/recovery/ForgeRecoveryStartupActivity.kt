package com.hangox.intellij.forge.recovery

import com.intellij.openapi.application.ApplicationManager
import com.intellij.openapi.diagnostic.Logger
import com.intellij.openapi.project.Project
import com.hangox.intellij.forge.cli.ForgeCliRuntimeResolution
import com.hangox.intellij.forge.cli.ForgeCliGateway
import com.hangox.intellij.forge.cli.ForgeCliSettingsService
import com.intellij.openapi.startup.ProjectActivity
import java.nio.file.Path

/**
 * T15 恢复入口：项目打开时读取上次持久化的会话记录 → `forge inspect` 查真实状态 → 纯函数
 * [decideRecovery] 决定恢复横幅显示什么（08 §2.2）。
 *
 * 运行时正确性由 T17 sandbox 验证（真实 IDE 重开恢复链路）；这里只做「读记录 → inspect → 决策」
 * 的接线，决策逻辑是纯函数（可单测）。inspect 子进程失败时按 [RecoveryDecision.Recoverable]
 * 处理（宁可显示恢复横幅让用户决定，也不把「拿不到状态」当成「远端已结束」）。
 *
 * 恢复横幅 UI 与「重新订阅/取消/忽略」三个动作由 T17 Tool Window 呈现，本类只产出决策并记录日志。
 */
class ForgeRecoveryStartupActivity : ProjectActivity {

    private val log = Logger.getInstance(ForgeRecoveryStartupActivity::class.java)

    override suspend fun execute(project: Project) {
        val root = project.basePath ?: return
        // inspect 是子进程调用，不阻塞 EDT：整段（读记录 + inspect + 决策）都放 pooled thread。
        ApplicationManager.getApplication().executeOnPooledThread {
            runCatching {
                val service = ForgeSessionRecoveryService.getInstance(project)
                val record = service.record() ?: return@executeOnPooledThread
                val cli = when (
                    val resolution = project.getService(ForgeCliSettingsService::class.java).resolve(Path.of(root))
                ) {
                    is ForgeCliRuntimeResolution.Ready -> resolution
                    is ForgeCliRuntimeResolution.Blocked -> {
                        log.warn("Forge 会话恢复检查被 CLI 来源阻断：${resolution.reason}")
                        service.setDecision(RecoveryDecision.Recoverable(record.jobId))
                        return@executeOnPooledThread
                    }
                }
                val inspectStatus = inspectRemote(root, record.jobId, cli.executable)
                when (val decision = decideRecovery(record, inspectStatus)) {
                    is RecoveryDecision.None ->
                        service.clear()
                    is RecoveryDecision.Recoverable -> {
                        log.warn("检测到未完成的 Forge 构建 ${decision.jobId}（inspect=$inspectStatus），等待用户选择重新订阅/取消/忽略")
                        // T17：决策写进 service，Tool Window 恢复横幅据此渲染（三个动作按钮）。
                        service.setDecision(decision)
                    }
                    is RecoveryDecision.DeployPending -> {
                        log.warn("检测到已完成未部署的 Forge 构建 ${decision.jobId}，等待用户选择下载并部署/仅下载/忽略")
                        service.setDecision(decision)
                    }
                }
            }.onFailure { error ->
                log.warn("Forge 会话恢复检查失败（不阻塞项目打开）", error)
            }
        }
    }

    /** 跑 `forge inspect <jobId> --output json`，返回 status 字符串；子进程失败/形状不符返回 null。 */
    private fun inspectRemote(root: String, jobId: String, forgeExecutable: Path): String? = runCatching {
        val result = ForgeCliGateway(forgeExecutable.toString(), Path.of(root))
            .run(inspectCommand(forgeExecutable, jobId).drop(1), timeoutMillis = 30_000)
        if (result.exitCode != 0) return null
        extractStatus(result.stdout)
    }.getOrNull()

    private fun extractStatus(json: String): String? = runCatching {
        val root = com.google.gson.JsonParser.parseString(json.trim())
        if (root.isJsonObject) root.asJsonObject.get("status")?.takeIf { !it.isJsonNull }?.asString else null
    }.getOrNull()
}
