package com.hangox.intellij.forge.cli

import com.intellij.openapi.application.ApplicationManager
import com.intellij.openapi.components.Service
import com.intellij.openapi.project.Project
import java.nio.file.Path
import java.util.concurrent.CopyOnWriteArrayList

/**
 * T17 AS 适配层：当前 CLI 健康状态的运行时求值 + 变化通知（09 §三握手失败策略的 UI 落点）。
 *
 * 判定逻辑（[capabilityVerdict]）与安装阻断（[ForgeCliDistributionManager.install]）都在纯模型里，
 * 本服务只做「后台跑一次 `forge capabilities --output json` → 归约成 [CliHealth] → 通知 UI」。
 *
 * CLI 来源由 [ForgeCliSettingsService] 统一解析并完成 capability 握手。未主动选择系统 CLI 时
 * 不查询 PATH，始终展示本次实际使用的来源和路径。
 */
@Service(Service.Level.PROJECT)
class ForgeCliHealthService(private val project: Project) {

    /** 最近一次求值结果；null = 尚未求值（UI 显示「未检测」）。 */
    @Volatile
    var health: CliHealth? = null
        private set

    private val listeners = CopyOnWriteArrayList<(CliHealth) -> Unit>()

    /** 订阅健康状态变化。返回取消订阅的 runnable。 */
    fun addListener(listener: (CliHealth) -> Unit): () -> Unit {
        listeners.add(listener)
        return { listeners.remove(listener) }
    }

    /**
     * 后台求值一次 CLI 健康状态并通知订阅者。无 project basePath 时跳过（保持 health 不变）。
     * CLI 不可达 / capabilities 解析失败时 [ForgeCliGateway.capabilities] 返回 null，归约成
     * 「不可达 + 缺全部必需 feature」的 [CliHealth]，不抛异常、不崩 UI。
     */
    fun refresh() {
        val root = project.basePath ?: return
        ApplicationManager.getApplication().executeOnPooledThread {
            val resolution = ForgeCliSettingsService.getInstance(project).resolve(Path.of(root))
            val next = when (resolution) {
                is ForgeCliRuntimeResolution.Ready -> CliHealth(
                    platform = resolution.platform,
                    handshake = resolution.handshake,
                    verdict = capabilityVerdict(resolution.handshake),
                    source = resolution.source,
                    executable = resolution.executable.toString(),
                )
                is ForgeCliRuntimeResolution.Blocked -> CliHealth(
                    platform = resolution.platform,
                    handshake = null,
                    verdict = capabilityVerdict(null),
                    blockedReason = resolution.reason,
                )
            }
            health = next
            for (listener in listeners) listener(next)
        }
    }

    companion object {
        fun getInstance(project: Project): ForgeCliHealthService =
            project.getService(ForgeCliHealthService::class.java)
    }
}
