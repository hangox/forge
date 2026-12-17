package com.hangox.intellij.forge.run

import com.android.tools.idea.gradle.project.sync.GradleSyncListener
import com.android.tools.idea.gradle.project.sync.GradleSyncState
import com.android.tools.idea.run.AndroidRunConfiguration
import com.hangox.intellij.forge.context.ForgeConfigurationOrigin
import com.hangox.intellij.forge.context.ForgeRunOptions
import com.intellij.execution.RunManager
import com.intellij.execution.configurations.ConfigurationType
import com.intellij.openapi.Disposable
import com.intellij.openapi.application.ApplicationManager
import com.intellij.openapi.components.Service
import com.intellij.openapi.diagnostic.Logger
import com.intellij.openapi.project.Project

/**
 * Sync 后自动创建 `Forge • <module>` 配置（04 §1.1 主路径，11-实施任务清单 §1.2）。
 *
 * 监听 Gradle Sync 成功事件，经纯 [ForgeAutoConfigReconciler] 算出动作后落到 RunManager：
 * 创建 / 刷新源引用 / 标 invalid。所有 AS 内部 API（RunManager、GradleSyncState）收口在这里，
 * 决策逻辑是纯函数（可单测）。
 *
 * 幂等由 reconciler 保证；手动配置（origin=MANUAL）永不进入动作列表。
 */
@Service(Service.Level.PROJECT)
class ForgeRunConfigSyncListener(
    private val project: Project,
) : Disposable {

    private val log = Logger.getInstance(ForgeRunConfigSyncListener::class.java)

    init {
        // subscribe 返回的连接由 Disposable 生命周期统一释放（项目关闭时 dispose）。
        GradleSyncState.subscribe(
            project,
            object : GradleSyncListener {
                override fun syncSucceeded(project: Project) {
                    // syncSucceeded 回调线程不保证是 EDT，而 RunManager 的 createConfiguration /
                    // addConfiguration 要求写意图上下文（EDT）——统一排到 EDT 任务队列，已经
                    // 在 EDT 上也安全（多排一次而已）。失败 log.error：自动创建是 V1 主路径，
                    // 静默失效（warn 没人看）等于「错了但什么都不响」。
                    ApplicationManager.getApplication().invokeLater({
                        if (!ForgeAndroidRouting.applies(project)) return@invokeLater
                        runCatching { reconcileAndApply() }
                            .onFailure { log.error("Forge 自动配置 reconcile 失败（Run 配置不会生成）", it) }
                    }, project.disposed)
                }
            },
            this,
        )
    }

    /** Sync 成功后：归约现有 Forge 配置 + Android App 源配置 → reconcile → 应用动作。 */
    fun reconcileAndApply() {
        val runManager = RunManager.getInstance(project)
        val reconciler = ForgeAutoConfigReconciler()

        val existing = existingForgeConfigs(runManager)
        val androidAppSources = androidAppSourcesByModule(runManager)
        val actions = reconciler.reconcile(existing, androidAppSources)

        for (action in actions) {
            when (action) {
                is ReconcileAction.Create -> {
                    val factory = forgeFactory() ?: continue
                    val settings = runManager.createConfiguration(action.configName, factory)
                    val config = settings.configuration as? ForgeRunConfiguration ?: continue
                    config.state = ForgeRunState(
                        options = ForgeRunOptions.androidAppDefaults(ForgeConfigurationOrigin.AUTOMATIC, action.source.name),
                        invalid = false,
                    )
                    runManager.addConfiguration(settings)
                }
                is ReconcileAction.UpdateSource -> {
                    val config = forgeConfigByName(runManager, action.configName) ?: continue
                    val old = config.state
                    config.state = old.copy(
                        options = old.options.copy(
                            sourceTypeId = action.source.typeId,
                            sourceName = action.source.name,
                        ),
                    )
                }
                is ReconcileAction.Invalidate -> {
                    val config = forgeConfigByName(runManager, action.configName) ?: continue
                    config.state = config.state.copy(invalid = true, invalidReason = action.reason)
                }
            }
        }
    }

    private fun existingForgeConfigs(runManager: RunManager): List<ForgeConfigFact> =
        runManager.allSettings
            .filter { it.type.id == ForgeRunConfigurationType.ID }
            .mapNotNull { settings ->
                val config = settings.configuration as? ForgeRunConfiguration ?: return@mapNotNull null
                ForgeConfigFact(
                    name = settings.name,
                    origin = config.forgeOptions().origin,
                    source = config.sourceRef(),
                    invalid = config.state.invalid,
                )
            }

    /** Android App 源配置按 module identity 分组（module → 源配置引用列表）。 */
    private fun androidAppSourcesByModule(runManager: RunManager): Map<String, List<SourceConfigRef>> {
        val result = linkedMapOf<String, MutableList<SourceConfigRef>>()
        for (settings in runManager.allSettings) {
            if (settings.type.id != com.hangox.intellij.forge.context.SourceConfigKind.ANDROID_APP.typeId) continue
            val config = settings.configuration as? AndroidRunConfiguration ?: continue
            val module = config.modules.firstOrNull()?.name ?: continue
            result.getOrPut(module) { mutableListOf() } += SourceConfigRef(settings.type.id, settings.name)
        }
        return result
    }

    private fun forgeFactory() =
        com.intellij.execution.configurations.ConfigurationType.CONFIGURATION_TYPE_EP.extensionList
            .firstOrNull { it.id == ForgeRunConfigurationType.ID }
            ?.configurationFactories
            ?.firstOrNull()

    private fun forgeConfigByName(runManager: RunManager, name: String): ForgeRunConfiguration? =
        runManager.findConfigurationByName(name)?.configuration as? ForgeRunConfiguration

    override fun dispose() = Unit
}
