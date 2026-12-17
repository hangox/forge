package com.hangox.intellij.forge.run

import com.intellij.execution.configurations.ConfigurationFactory
import com.intellij.execution.configurations.ConfigurationType
import com.intellij.execution.configurations.RunConfiguration
import com.intellij.openapi.project.Project
import com.intellij.openapi.util.IconLoader
import javax.swing.Icon

/**
 * Forge Run Configuration 类型（11-实施任务清单 §1.2）。
 *
 * 注册进 IntelliJ `configurationType` 扩展点后，Run/Debug Configurations 对话框和 Run Widget
 * 就能列出 Forge 配置；自动创建（T10-4）和手动创建都经 [ForgeConfigurationFactory] 产出
 * [ForgeRunConfiguration]。
 */
class ForgeRunConfigurationType : ConfigurationType {

    override fun getDisplayName(): String = "Forge Remote Build"

    override fun getConfigurationTypeDescription(): String =
        "在远程 runner 上执行 Android/Gradle 构建，并拉取、安装、启动产物"

    // 自有品牌图标：IconLoader 会按 IDE 主题自动挑 forge.svg / forge_dark.svg。
    override fun getIcon(): Icon = IconLoader.getIcon("/icons/forge.svg", ForgeRunConfigurationType::class.java)

    override fun getId(): String = ID

    override fun getConfigurationFactories(): Array<ConfigurationFactory> =
        arrayOf(ForgeConfigurationFactory(this))

    companion object {
        const val ID = "ForgeRunConfigurationType"
    }
}

class ForgeConfigurationFactory(
    type: ConfigurationType,
) : ConfigurationFactory(type) {

    override fun createTemplateConfiguration(project: Project): RunConfiguration =
        ForgeRunConfiguration(project, this, "Forge")

    override fun getName(): String = "Forge"

    override fun getId(): String = "Forge"
}
