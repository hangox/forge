package com.hangox.intellij.forge.run

import com.android.tools.idea.execution.common.DeployableToDevice
import com.google.gson.Gson
import com.hangox.intellij.forge.context.ForgeConfigurationOrigin
import com.hangox.intellij.forge.context.ForgeRunOptions
import com.hangox.intellij.forge.context.SourceConfigKind
import com.intellij.execution.Executor
import com.intellij.execution.configurations.ConfigurationFactory
import com.intellij.execution.configurations.LocatableConfigurationBase
import com.intellij.execution.configurations.LocatableRunConfigurationOptions
import com.intellij.execution.configurations.RunProfileState
import com.intellij.execution.configurations.RuntimeConfigurationException
import com.intellij.execution.runners.ExecutionEnvironment
import com.intellij.openapi.options.SettingsEditor
import com.intellij.openapi.project.Project
import org.jdom.Element

/**
 * Forge Run Configuration（11-实施任务清单 §1.2）。
 *
 * 持有：origin（自动/手动）、绑定的源配置引用（typeId + name）、Forge 行为（[ForgeRunOptions]）
 * 和 invalid 标记。提交前校验走纯函数 [validateForgeRun]，源配置的真实类型经 RunManager 按
 * (typeId, name) 精确查得——同名但 typeId 不同的配置不会被误认为存在。
 *
 * 持久化：整个状态序列化成一段 Gson JSON 存进 options bean 的单个字符串字段（平台自带 Gson，
 * 与 ForgeCliEventParser 同一来源），避免为一堆字段手写 readExternal/writeExternal。
 */
class ForgeRunConfiguration(
    project: Project,
    factory: ConfigurationFactory,
    name: String,
) : LocatableConfigurationBase<ForgeRunConfigurationOptions>(project, factory, name) {

    private val gson = Gson()

    /** 当前状态；读时把 JSON 反序列化（纯函数 [parseForgeRunState]，缺字段 null 兜底），写时序列化回 options bean。 */
    var state: ForgeRunState
        get() = parseForgeRunState(options.stateJson, gson, fallbackState())
        set(value) {
            options.stateJson = gson.toJson(value)
            updateDeviceSelector(value.options)
        }

    // AS 的设备下拉框检查同一个 Key 实例。模板克隆会丢失普通 UserData，
    // 反序列化也不走 state 的 setter，因此三条路径都要同步。
    private fun updateDeviceSelector(options: ForgeRunOptions) {
        val deploy = options.installApk && options.sourceTypeId == SourceConfigKind.ANDROID_APP.typeId
        putUserData(DeployableToDevice.KEY, true.takeIf { deploy })
    }

    override fun clone(): ForgeRunConfiguration =
        (super.clone() as ForgeRunConfiguration).apply { updateDeviceSelector(forgeOptions()) }

    override fun readExternal(element: Element) {
        super.readExternal(element)
        updateDeviceSelector(forgeOptions())
    }

    /** 纯字段便捷访问（写进 options bean 前先落到 state）。 */
    fun forgeOptions(): ForgeRunOptions = state.options

    /** 源配置引用；自动配置 invalid 或手动未绑定时可能为 null（typeId+name 双匹配）。 */
    fun sourceRef(): SourceConfigRef? {
        val o = forgeOptions()
        return if (o.sourceTypeId.isBlank() || o.sourceName.isBlank()) null
        else SourceConfigRef(o.sourceTypeId, o.sourceName)
    }

    override fun getOptions(): ForgeRunConfigurationOptions = super.getOptions() as ForgeRunConfigurationOptions

    /**
     * 平台决定实例化哪个 options 类的唯一入口（T17 遗留 MAJOR 修复）。
     *
     * ⚠️ 没有这个 override 时，[LocatableConfigurationBase] 用默认的
     * [LocatableRunConfigurationOptions] 实例化 options，[getOptions] 里的强转必然
     * ClassCastException——`state` / `forgeOptions()` / Sync 自动创建（`config.state = ...`）
     * 全部撞上同一个 CCE，真机里任何一次真实读写 ForgeRunConfiguration 都会崩溃（qa 实锤，
     * 也是「自动配置 Sync 从没成功创建过」的机制性根因）。显式返回自定义 options 类。
     */
    override fun getDefaultOptionsClass(): Class<ForgeRunConfigurationOptions> = ForgeRunConfigurationOptions::class.java

    override fun getConfigurationEditor(): SettingsEditor<ForgeRunConfiguration> = ForgeRunConfigurationEditor()

    /**
     * Run Widget 提交前校验（Run 语义）。Debug 语义由 [ForgeDebugProgramRunner] 校验。
     * 校验错误抛 [RuntimeConfigurationException]，Run Widget 会在配置项上标红并显示原因。
     */
    override fun checkConfiguration() {
        val currentState = state
        val source = sourceRef()
        val errors = validateForgeRun(
            source = source,
            resolvedSourceKind = resolveSourceKindFor(source),
            isDebug = false,
            options = currentState.options,
            invalid = currentState.invalid,
            invalidReason = currentState.invalidReason,
        )
        if (errors.isNotEmpty()) {
            throw RuntimeConfigurationException(errors.joinToString("；"))
        }
    }

    /** 按 (typeId, name) 精确查源配置类型；不存在返回 null（同名不同 typeId 不会误判存在）。 */
    fun resolveSourceKindFor(source: SourceConfigRef?): SourceConfigKind? {
        if (source == null) return null
        val settings = com.intellij.execution.RunManager.getInstance(project)
            .findConfigurationByTypeAndName(source.typeId, source.name)
            ?: return null
        return SourceConfigKind.fromTypeId(settings.type.id)
    }

    override fun getState(executor: Executor, environment: ExecutionEnvironment): RunProfileState =
        ForgeRunProfileState(this, executor, environment)

    /** 缺字段 / 空白 / 非法 JSON 时的兜底状态（未绑定源配置的手动配置）。 */
    private fun fallbackState() = ForgeRunState(
        options = ForgeRunOptions.androidAppDefaults(ForgeConfigurationOrigin.MANUAL, "").copy(sourceTypeId = ""),
        invalid = false,
    )

    companion object {
        /** 从 RunManager 取 ForgeRunConfiguration 实例（不重查则可能拿到 clone 前的模板）。 */
        fun of(profile: com.intellij.execution.configurations.RunProfile): ForgeRunConfiguration? =
            profile as? ForgeRunConfiguration
    }
}

/**
 * options bean：只存一个 JSON 字符串字段，把持久化复杂度收敛到 [ForgeRunConfiguration] 一处。
 */
class ForgeRunConfigurationOptions : LocatableRunConfigurationOptions() {
    var stateJson by string("")
}
