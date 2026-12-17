package com.hangox.intellij.forge

import com.android.ddmlib.AndroidDebugBridge
import com.android.tools.idea.execution.common.debug.AndroidDebugger
import com.android.tools.idea.gradle.project.model.GradleAndroidModel
import com.android.tools.idea.run.AndroidRunConfigurationBase
import com.android.tools.idea.run.editor.AndroidDebuggerInfoProvider
import com.android.tools.idea.run.editor.DeployTargetProvider
import com.intellij.execution.RunManager
import com.intellij.execution.configurations.RunConfiguration
import com.intellij.openapi.components.Service
import com.intellij.openapi.module.Module
import com.intellij.openapi.project.Project
import com.intellij.xdebugger.XDebuggerManager

/**
 * T3 Phase 0：从真实 AS 261 读取配置/目标/variant/debugger 关键事实。
 *
 * 意图：Spike 阶段证明 AS 261 API 链路可用，并把"关键事实"以事件标记形式写入单向审计文件。
 * 富细节（配置列表、variant 名、debugger id）由 agent-probe 的原始输出独立归档；
 * 这里只负责 (1) 用产品同源 API 完成读取 (2) 写事件标记，二者互不替代。
 */
@Service(Service.Level.PROJECT)
class ForgePhase0Probe(val project: Project) {

    /** 四类 Run Configuration 源：Android App / Gradle / 其它（含组合 Before-Run 与不支持类型）。 */
    fun recordConfigSources(writer: PluginAuditWriter) {
        val settings = RunManager.getInstance(project).allSettings
        for (setting in settings) {
            val typeId = setting.type.id
            val name = setting.name
            when (typeId) {
                ANDROID_APP_CONFIG_TYPE -> writer.emit(PluginAuditEvent.PHASE0_CONFIGS_RESOLVED, serial = "android_app:$name")
                GRADLE_CONFIG_TYPE -> writer.emit(PluginAuditEvent.PHASE0_CONFIGS_RESOLVED, serial = "gradle:$name")
                else -> writer.emit(PluginAuditEvent.PHASE0_CONFIGS_RESOLVED, serial = "other:$typeId:$name")
            }
        }
    }

    /** 读取用户在该 Android Run Configuration 上选择的所有部署目标（多设备）。 */
    fun recordTargets(writer: PluginAuditWriter, configuration: AndroidRunConfigurationBase) {
        val serials = configuration.applicableDeployTargetProviders
            .flatMap { provider: DeployTargetProvider ->
                runCatching { provider.getDeployTarget(project).getAndroidDevices(project) }.getOrDefault(emptyList())
            }
            .map { it.serial }
            .distinct()
            .sorted()
        for (serial in serials) {
            writer.emit(PluginAuditEvent.PHASE0_TARGETS_RESOLVED, serial = serial)
        }
    }

    fun recordVariantDebuggable(writer: PluginAuditWriter, module: Module) {
        val model = GradleAndroidModel.get(module) ?: return
        val variant = model.selectedBasicVariant ?: return
        val buildType = model.getBuildType(variant)?.buildType ?: return
        writer.emit(
            PluginAuditEvent.PHASE0_VARIANT_DEBBUGABLE,
            serial = "${module.name}:${variant.name}:debuggable=${buildType.isDebuggable}",
        )
    }

    /** 上一次写入的事实签名；避免重试轮询把同一条事实反复写进审计文件。 */
    @Volatile
    private var lastSignature: String? = null

    /**
     * 读取四类事实；只有与上次签名不同才落盘。sync 前 variant/debugger 不可读时静默跳过，
     * 等 GradleAndroidModel 就绪后重试会因签名变化而补写，不会重复刷同一条。
     */
    fun recordAllFacts(writer: PluginAuditWriter) {
        val signature = factsSignature()
        if (signature == lastSignature) return
        lastSignature = signature

        runCatching { recordConfigSources(writer) }
        val androidConfig = RunManager.getInstance(project).allConfigurationsList
            .filterIsInstance<AndroidRunConfigurationBase>()
            .firstOrNull()
        if (androidConfig != null) {
            runCatching { recordTargets(writer, androidConfig) }
            (androidConfig as? com.android.tools.idea.run.AndroidRunConfiguration)
                ?.modules?.firstOrNull()
                ?.let { runCatching { recordVariantDebuggable(writer, it) } }
            runCatching { recordDebuggerProvider(writer, androidConfig) }
        }
    }

    /** 事实签名：配置/目标/variant/debugger 四类的当前读取值拼接。 */
    private fun factsSignature(): String {
        val configs = RunManager.getInstance(project).allSettings.map { "${it.type.id}:${it.name}" }.sorted()
        val androidConfig = RunManager.getInstance(project).allConfigurationsList
            .filterIsInstance<AndroidRunConfigurationBase>()
            .firstOrNull() as? com.android.tools.idea.run.AndroidRunConfiguration
        val targets = androidConfig?.let {
            it.applicableDeployTargetProviders.flatMap { p ->
                runCatching { p.getDeployTarget(project).getAndroidDevices(project) }.getOrDefault(emptyList())
            }.map { d -> d.serial }.distinct().sorted()
        } ?: emptyList()
        val variant = androidConfig?.modules?.firstOrNull()?.let { m ->
            GradleAndroidModel.get(m)?.let { model ->
                val v = model.selectedBasicVariant
                if (v == null) "" else "${m.name}:${v.name}:debuggable=${model.getBuildType(v)?.buildType?.isDebuggable}"
            }
        } ?: ""
        val debugger = androidConfig?.let { cfg ->
            AndroidDebuggerInfoProvider.EP_NAME.extensionList.firstOrNull { it.supportsProject(project) }
                ?.let { p -> runCatching { p.getSelectedAndroidDebugger(cfg)?.id }.getOrNull() }
        } ?: ""
        return "configs=$configs|targets=$targets|variant=$variant|debugger=$debugger"
    }

    /** 依赖 GradleAndroidModel 的事实是否已经可读。 */
    fun modelReady(): Boolean {
        val androidConfig = RunManager.getInstance(project).allConfigurationsList
            .filterIsInstance<AndroidRunConfigurationBase>()
            .firstOrNull() as? com.android.tools.idea.run.AndroidRunConfiguration
            ?: return false
        val module = androidConfig.modules.firstOrNull() ?: return false
        return com.android.tools.idea.gradle.project.model.GradleAndroidModel.get(module) != null
    }

    fun recordDebuggerProvider(writer: PluginAuditWriter, configuration: RunConfiguration) {
        val provider = AndroidDebuggerInfoProvider.EP_NAME.extensionList
            .firstOrNull { it.supportsProject(project) }
            ?: return
        val debugger: AndroidDebugger<*>? =
            runCatching { provider.getSelectedAndroidDebugger(configuration) }.getOrNull()
        writer.emit(
            PluginAuditEvent.PHASE0_DEBUGGER_PROVIDER,
            serial = "debugger=${debugger?.id ?: "unresolved"}:display=${debugger?.displayName ?: "unresolved"}",
        )
    }

    /**
     * 离线 AVD boot → ddmlib online（补齐 T3 复核发现的缺口）：通过产品同源的 ddmlib
     * `AndroidDebugBridge` 读取真实设备在线状态，而不是只信任外部 `adb devices` 的文字输出。
     * 只有 `IDevice.isOnline` 为真才落盘，调用方应在启动 AVD 后轮询本方法直到返回 true 或超时。
     */
    fun recordAvdOnlineIfReady(writer: PluginAuditWriter, serial: String): Boolean {
        val bridge = AndroidDebugBridge.getBridge() ?: return false
        val device = bridge.devices.firstOrNull { it.serialNumber == serial } ?: return false
        if (!device.isOnline) return false
        writer.emit(PluginAuditEvent.PHASE0_AVD_ONLINE, serial = serial)
        return true
    }

    /**
     * 真实断点命中（P0 硬门）：读取 `XDebuggerManager` 里真正处于 suspended 状态的 session，
     * 把 top frame 的文件名+行号写入事件。只有真实 suspend 才落盘——调用方不得在断点触发前
     * 提前调用本方法把"已启动 debug"误判成"已命中断点"。
     */
    fun recordBreakpointSuspendedIfHit(writer: PluginAuditWriter): Boolean {
        val session = XDebuggerManager.getInstance(project).debugSessions
            .firstOrNull { it.isSuspended } ?: return false
        val position = session.currentPosition
        writer.emit(
            PluginAuditEvent.PHASE0_BREAKPOINT_SUSPENDED,
            serial = "session=${session.sessionName}:file=${position?.file?.name}:line=${position?.line}",
        )
        return true
    }

    companion object {
        const val ANDROID_APP_CONFIG_TYPE = "AndroidRunConfigurationType"
        const val GRADLE_CONFIG_TYPE = "GradleRunConfigurationType"
    }
}
