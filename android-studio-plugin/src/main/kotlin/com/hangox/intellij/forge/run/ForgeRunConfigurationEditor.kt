package com.hangox.intellij.forge.run

import com.hangox.intellij.forge.context.DuplicatePolicy
import com.hangox.intellij.forge.context.ForgeConfigurationOrigin
import com.hangox.intellij.forge.context.ForgeRunOptions
import com.hangox.intellij.forge.context.SourceConfigKind
import com.intellij.execution.RunManager
import com.intellij.openapi.options.ConfigurationException
import com.intellij.openapi.options.SettingsEditor
import com.intellij.util.ui.FormBuilder
import javax.swing.JComboBox
import javax.swing.JComponent
import javax.swing.JLabel
import javax.swing.JPanel
import javax.swing.JTextField

internal enum class AfterBuild(private val label: String) {
    LAUNCH("安装并启动应用"),
    INSTALL("只安装 APK"),
    DOWNLOAD("只下载产物"),
    BUILD("只构建");

    override fun toString() = label

    companion object {
        fun from(options: ForgeRunOptions): AfterBuild = when {
            !options.pullArtifacts -> BUILD
            !options.installApk -> DOWNLOAD
            options.launchApp -> LAUNCH
            else -> INSTALL
        }
    }
}

/** 仅在用户明确选择有效来源时更新绑定，失效的自动配置不能因打开编辑器而复活。 */
internal fun ForgeRunState.edited(
    source: SourceConfigRef,
    action: AfterBuild,
    artifact: String,
    policy: DuplicatePolicy,
): ForgeRunState {
    val install = action == AfterBuild.INSTALL || action == AfterBuild.LAUNCH
    require(!install || source.typeId == SourceConfigKind.ANDROID_APP.typeId) { "安装需要 Android App 源配置" }
    val rebound = invalid || options.sourceTypeId != source.typeId || options.sourceName != source.name
    return ForgeRunState(
        options = options.copy(
            origin = if (rebound) ForgeConfigurationOrigin.MANUAL else options.origin,
            sourceTypeId = source.typeId,
            sourceName = source.name,
            duplicatePolicy = policy,
            pullArtifacts = action != AfterBuild.BUILD,
            installApk = install,
            launchApp = action == AfterBuild.LAUNCH,
            artifactSelector = artifact.trim().ifEmpty { null },
        ),
        invalid = false,
    )
}

class ForgeRunConfigurationEditor : SettingsEditor<ForgeRunConfiguration>() {
    private data class Source(val ref: SourceConfigRef) {
        override fun toString(): String {
            val type = if (ref.typeId == SourceConfigKind.ANDROID_APP.typeId) "Android App" else "Gradle"
            return "${ref.name}  ·  $type"
        }
    }

    private val sources = JComboBox<Source>()
    private val actions = JComboBox<AfterBuild>()
    private val artifact = JTextField()
    private val policy = JComboBox(arrayOf("等待上一轮完成", "替换上一轮构建"))
    private val panel = FormBuilder.createFormBuilder()
        .addLabeledComponent("源配置", sources)
        .addLabeledComponent("构建完成后", actions)
        .addLabeledComponent("产物路径（可选）", artifact)
        .addComponentToRightColumn(JLabel("默认自动匹配当前变体的 APK。只下载时默认使用工程配置。"))
        .addLabeledComponent("重复运行", policy)
        .addComponent(JLabel("在工具栏选择在线设备。Debug 需要安装并启动可调试的 Android 应用。"))
        .addComponentFillVertically(JPanel(), 0)
        .panel

    init {
        sources.addActionListener {
            val android = selectedSource()?.typeId == SourceConfigKind.ANDROID_APP.typeId
            actions.removeAllItems()
            AfterBuild.entries.filter { android || it == AfterBuild.DOWNLOAD || it == AfterBuild.BUILD }
                .forEach(actions::addItem)
        }
        actions.addActionListener { artifact.isEnabled = actions.selectedItem != AfterBuild.BUILD }
    }

    private fun selectedSource(): SourceConfigRef? = (sources.selectedItem as? Source)?.ref

    override fun resetEditorFrom(s: ForgeRunConfiguration) {
        val state = s.state
        val options = state.options
        sources.removeAllItems()
        RunManager.getInstance(s.project).allSettings
            .filter { SourceConfigKind.fromTypeId(it.type.id) != SourceConfigKind.OTHER }
            .map { Source(SourceConfigRef(it.type.id, it.name)) }
            .sortedBy { it.toString() }
            .forEach(sources::addItem)
        val current = s.sourceRef()
        sources.selectedIndex = (0 until sources.itemCount).firstOrNull {
            !state.invalid && sources.getItemAt(it).ref == current
        } ?: -1
        actions.selectedItem = AfterBuild.from(options)
        artifact.text = options.artifactSelector.orEmpty()
        policy.selectedIndex = if (options.duplicatePolicy == DuplicatePolicy.QUEUE) 0 else 1
    }

    override fun applyEditorTo(s: ForgeRunConfiguration) {
        val source = selectedSource() ?: throw ConfigurationException("请选择源配置。若列表为空，请先完成 Gradle Sync 并创建 Android App 配置。")
        val action = actions.selectedItem as? AfterBuild ?: throw ConfigurationException("请选择构建后的操作")
        s.state = s.state.edited(
            source, action, artifact.text,
            if (policy.selectedIndex == 0) DuplicatePolicy.QUEUE else DuplicatePolicy.REPLACE,
        )
    }

    override fun createEditor(): JComponent = panel
}
