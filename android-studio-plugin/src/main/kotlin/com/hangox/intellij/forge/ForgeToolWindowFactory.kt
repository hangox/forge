package com.hangox.intellij.forge

import com.hangox.intellij.forge.cli.CapabilityVerdict
import com.hangox.intellij.forge.cli.CliHealth
import com.hangox.intellij.forge.model.ForgeSnapshot
import com.hangox.intellij.forge.run.ForgeAndroidRouting
import com.hangox.intellij.forge.cli.ForgeCliHealthService
import com.hangox.intellij.forge.cli.ForgeCliRuntimeResolution
import com.hangox.intellij.forge.cli.ForgeCliSettingsService
import com.hangox.intellij.forge.cli.renderCliHealth
import com.hangox.intellij.forge.recovery.ForgeSessionRecoveryService
import com.hangox.intellij.forge.recovery.RecoveryDecision
import com.hangox.intellij.forge.recovery.attachCommand
import com.hangox.intellij.forge.ui.overviewLines
import com.hangox.intellij.forge.ui.renderLogs
import com.hangox.intellij.forge.ui.renderRecoveryBanner
import com.hangox.intellij.forge.ui.RecoveryBannerViewModel
import com.intellij.openapi.Disposable
import com.intellij.openapi.application.ApplicationManager
import com.intellij.openapi.diagnostic.Logger
import com.intellij.openapi.project.DumbAware
import com.intellij.openapi.project.Project
import com.intellij.openapi.util.Disposer
import com.intellij.openapi.wm.ToolWindow
import com.intellij.openapi.wm.ToolWindowFactory
import com.intellij.ui.content.ContentFactory
import java.awt.BorderLayout
import java.awt.FlowLayout
import java.awt.event.HierarchyEvent
import java.nio.file.Path
import javax.swing.JButton
import javax.swing.JCheckBox
import javax.swing.JComponent
import javax.swing.JLabel
import javax.swing.JPanel
import javax.swing.JScrollPane
import javax.swing.JTabbedPane
import javax.swing.JTextArea
import javax.swing.JTextField
import javax.swing.SwingUtilities
import javax.swing.Timer
import javax.swing.text.DefaultCaret

/**
 * T17 Tool Window 主体：Overview / Logs / Settings 三个 Tab。
 *
 * 显示逻辑全部走纯函数 [renderOverview] / [renderLogs] / [renderRecoveryBanner] /
 * [renderCliHealth]（可 JVM 单测），这里只做「订阅服务 → 视图模型 → Swing 组件」的接线。
 *
 * Overview 顶部是恢复横幅（T17 补：Recoverable/DeployPending 显示 jobId + 动作按钮，None 隐藏），
 * 底部是 CLI 健康状态。Settings 支持切换原生运行入口及 CLI 来源。
 */
class ForgeToolWindowFactory : ToolWindowFactory, DumbAware {

    override fun createToolWindowContent(project: Project, toolWindow: ToolWindow) {
        val service = project.getService(ForgeProjectService::class.java)
        val recovery = ForgeSessionRecoveryService.getInstance(project)
        val cliHealth = ForgeCliHealthService.getInstance(project)
        val cliSettings = project.getService(ForgeCliSettingsService::class.java)
        val contentFactory = ContentFactory.getInstance()

        val overview = OverviewPanel(project, service, recovery, cliHealth)
        val logs = LogsPanel(service)
        val settings = SettingsPanel(project, cliSettings, cliHealth)

        val tabs = JTabbedPane()
        tabs.addTab("Overview", overview.component)
        tabs.addTab("Logs", logs.component)
        tabs.addTab("Settings", settings.component)

        val content = contentFactory.createContent(tabs, "", false)
        toolWindow.contentManager.addContent(content)

        Disposer.register(toolWindow.disposable, overview)
        Disposer.register(toolWindow.disposable, logs)
        Disposer.register(toolWindow.disposable, settings)
    }
}

/** Overview Tab：恢复横幅 + 总体结果 + jobId + 远端状态 + 设备行 + Debug + 产物 + CLI 健康。 */
private class OverviewPanel(
    private val project: Project,
    private val service: ForgeProjectService,
    recovery: ForgeSessionRecoveryService,
    cliHealth: ForgeCliHealthService,
) : Disposable {

    private val text = JTextArea().apply {
        isEditable = false
        lineWrap = true
        wrapStyleWord = true
        margin = java.awt.Insets(8, 10, 8, 10)
    }

    private val banner = RecoveryBannerPanel(project, service, recovery)
    private val cliPanel = CliHealthPanel(cliHealth)

    val component: JComponent = JPanel(BorderLayout()).apply {
        add(banner.component, BorderLayout.NORTH)
        add(JScrollPane(text), BorderLayout.CENTER)
        add(cliPanel.component, BorderLayout.SOUTH)
    }

    private val unsubscribe = service.addListener { snapshot -> updateText(overviewLines(snapshot)) }

    init {
        render(overviewLines(service.snapshot()))
    }

    private fun updateText(lines: List<String>) {
        ApplicationManager.getApplication().invokeLater { render(lines) }
    }

    private fun render(lines: List<String>) {
        val summary = lines.joinToString("\n")
        if (text.text != summary) {
            text.text = summary
            text.caretPosition = 0
        }
    }

    override fun dispose() {
        unsubscribe()
        banner.dispose()
        cliPanel.dispose()
    }
}

/** 只在面板可见时采样最新快照，避免密集的 Gradle 日志逐行排入 EDT。 */
internal class LogsPanel(private val snapshot: () -> ForgeSnapshot) : Disposable {
    constructor(service: ForgeProjectService) : this(service::snapshot)

    private val text = JTextArea().apply {
        isEditable = false
        lineWrap = true
        // 任务名和文件路径经常没有空格，允许在列边界折行。
        wrapStyleWord = false
        (caret as? DefaultCaret)?.updatePolicy = DefaultCaret.NEVER_UPDATE
    }

    val component = JScrollPane(text, JScrollPane.VERTICAL_SCROLLBAR_AS_NEEDED, JScrollPane.HORIZONTAL_SCROLLBAR_NEVER)
    private val bar = component.verticalScrollBar
    private val timer = Timer(120) { refresh() }
    private var previous: ForgeSnapshot? = null
    private var lines = emptyList<String>()
    private var disposed = false
    private var following = true
    private var scrollPending = false
    private val atEnd: Boolean get() = bar.value + bar.visibleAmount >= bar.maximum
    private val canFollow: Boolean
        get() = following && !disposed && !bar.valueIsAdjusting && text.selectionStart == text.selectionEnd

    init {
        var lastValue = bar.value
        var lastMaximum = bar.maximum
        var lastExtent = bar.visibleAmount
        bar.addAdjustmentListener {
            // 换行、切换标签和调整窗口会改变滚动范围，甚至把原来的末行推到视口下方。
            // 只有范围不变时的向上滚动才暂停跟随。拖拽、滚轮和键盘都经过同一个模型。
            val resized = bar.maximum != lastMaximum || bar.visibleAmount != lastExtent
            // 内容缩短时 Swing 可以先下调 value，再缩小 maximum。第二次事件的
            // value 不变，仍须按最终视口恢复跟随，否则面板已到底却永远停在旧日志。
            if (atEnd) following = true
            else if (!resized && bar.value < lastValue) following = false
            lastValue = bar.value
            lastMaximum = bar.maximum
            lastExtent = bar.visibleAmount
            if (resized && canFollow && !atEnd) scrollToEndLater()
        }
        component.addHierarchyListener { event ->
            if (event.changeFlags and HierarchyEvent.SHOWING_CHANGED.toLong() != 0L) {
                if (component.isShowing && !disposed) {
                    refresh()
                    timer.start()
                } else timer.stop()
            }
        }
    }

    internal fun refresh() {
        if (disposed) return
        if (atEnd) following = true
        if (!canFollow) return
        // 在最后一批日志后仍可能发生延迟布局，不能依赖下一条新日志来纠正滚动位置。
        if (!atEnd) scrollToEndLater()
        val current = snapshot()
        // 纯日志事件也会替换快照，但不会提升 version。
        if (current === previous) return
        previous = current
        val next = renderLogs(current).lines
        if (next == lines) return
        lines = next
        // 取消选区后，Swing 可能还在等待定位插入点。替换全文会把它重置到首行，
        // 延迟执行的定位就会被误认为用户向上滚动。仅在有插入点时将其放回末尾。
        val hadCaret = text.caretPosition != 0
        text.text = next.joinToString("\n")
        if (hadCaret) text.caretPosition = text.document.length
        scrollToEndLater()
    }

    private fun scrollToEndLater() {
        if (scrollPending) return
        scrollPending = true
        // 合并同一轮布局变化，执行前复查，不能覆盖排队期间用户刚做的上翻或选择。
        SwingUtilities.invokeLater {
            scrollPending = false
            if (canFollow && !atEnd) bar.value = bar.maximum
        }
    }

    override fun dispose() {
        disposed = true
        timer.stop()
    }
}

/**
 * Overview 顶部恢复横幅（T17）：订阅 [ForgeSessionRecoveryService.decision]，Recoverable 显示
 * 「重新订阅 / 取消远端 / 忽略」，DeployPending 显示「下载并部署 / 仅下载 / 忽略」，None 隐藏。
 *
 * 按钮动作：忽略 = clear 本地记录；重新订阅 = [ForgeProjectService.startSession] 跑
 * [attachCommand]（真实逻辑，与正常 Run 同一路径）；取消远端 / 下载并部署 / 仅下载 是 T17
 * 骨架——完整语义分别牵涉 cancel→inspect 轮询（ForgeProcessHandler 私有）与 pull+deploy 编排
 * （T13 路径，未接恢复入口），留给后续阶段。
 */
internal fun recoveryDecisionAfterResubscribe(
    current: RecoveryDecision,
    result: ForgeCliProcessManager.RunResult,
): RecoveryDecision = if (result.exitCode == 0 && result.protocolViolation == null) {
    RecoveryDecision.None
} else {
    current
}

private class RecoveryBannerPanel(
    private val project: Project,
    private val service: ForgeProjectService,
    private val recovery: ForgeSessionRecoveryService,
) : Disposable {

    private val log = Logger.getInstance(RecoveryBannerPanel::class.java)

    private val label = JLabel()
    private val buttons = JPanel(FlowLayout(FlowLayout.LEFT, 6, 0))
    private val root = JPanel(BorderLayout(0, 4)).apply {
        isVisible = false
        add(label, BorderLayout.WEST)
        add(buttons, BorderLayout.EAST)
    }

    val component: JComponent = root

    private val unsubscribe = recovery.addDecisionListener { decision ->
        ApplicationManager.getApplication().invokeLater { render(decision) }
    }

    init {
        render(recovery.decision())
    }

    private fun render(decision: RecoveryDecision) {
        when (val vm = renderRecoveryBanner(decision)) {
            is RecoveryBannerViewModel.Hidden -> {
                root.isVisible = false
            }
            is RecoveryBannerViewModel.Recoverable -> {
                root.isVisible = true
                label.text = "检测到未完成的远程构建 ${vm.jobId}"
                setButtons(
                    RecoveryButton("重新订阅", { resubscribe(vm.jobId) }),
                    RecoveryButton("取消远端", { cancelRemote(vm.jobId) }, enabled = false, tooltip = "取消远端尚未实现（需 cancel→inspect 闭环）"),
                    RecoveryButton("忽略", { ignore() }),
                )
            }
            is RecoveryBannerViewModel.DeployPending -> {
                root.isVisible = true
                label.text = "远程构建 ${vm.jobId} 已成功，尚未部署"
                setButtons(
                    RecoveryButton("下载并部署", { downloadAndDeploy(vm.jobId) }, enabled = false, tooltip = "下载与部署恢复尚未实现（④b）"),
                    RecoveryButton("仅下载", { downloadOnly(vm.jobId) }, enabled = false, tooltip = "下载恢复尚未实现（④b）"),
                    RecoveryButton("忽略", { ignore() }),
                )
            }
        }
    }

    private data class RecoveryButton(
        val title: String,
        val action: () -> Unit,
        val enabled: Boolean = true,
        val tooltip: String? = null,
    )

    private fun setButtons(vararg items: RecoveryButton) {
        buttons.removeAll()
        for (item in items) {
            buttons.add(JButton(item.title).apply {
                isEnabled = item.enabled
                toolTipText = item.tooltip
                if (item.enabled) addActionListener { item.action() }
            })
        }
        buttons.revalidate()
        buttons.repaint()
    }

    /** 忽略：只清本地恢复记录、保留远端运行（08 §2.2「忽略并保留运行」）。 */
    private fun ignore() {
        recovery.clear()
        recovery.setDecision(RecoveryDecision.None)
    }

    /** 重新订阅：跑 `forge attach <jobId> --output ndjson`，走正常 Run 的同一消费路径。 */
    private fun resubscribe(jobId: String) {
        val base = project.basePath ?: return
        ApplicationManager.getApplication().executeOnPooledThread {
            when (val cli = project.getService(ForgeCliSettingsService::class.java).resolve(Path.of(base))) {
                is ForgeCliRuntimeResolution.Blocked -> {
                    // 保留恢复横幅与记录；来源阻断不是“没有会话”，用户修正 Settings 后仍可重试。
                    log.warn("重新订阅被 CLI 来源阻断：${cli.reason}")
                }
                is ForgeCliRuntimeResolution.Ready -> {
                    val before = recovery.decision()
                    // attach 不会重发 JobSubmitted；startRecoverySession 先以持久化 jobId 建 generation-bound sink。
                    val result = service.startRecoverySession(jobId, attachCommand(cli.executable, jobId), Path.of(base))
                    val after = recoveryDecisionAfterResubscribe(before, result)
                    if (after != before) {
                        recovery.setDecision(after)
                    } else {
                        log.warn("重新订阅失败（exit=${result.exitCode} protocolViolation=${result.protocolViolation != null}），保留恢复入口")
                    }
                    // 只在成功后清横幅：若 attach 中途进程崩溃或 IDE 关闭，清除代码不会执行，重开后入口仍在。
                    // 当前仅保证“失败不丢入口”；用户可见失败原因与 retry 状态建模留 ④b。
                }
            }
        }
    }

    /** TODO(T17 后续)：取消远端需 cancel→inspect 轮询（现仅 ForgeProcessHandler 私有），骨架占位。 */
    private fun cancelRemote(jobId: String) {
        log.warn("恢复横幅「取消远端」尚未接线（jobId=$jobId），需抽 cancel→inspect 轮询为独立入口")
    }

    /** TODO(T17 后续)：下载并部署需 pull + 多设备部署编排（T13 路径未接恢复入口），骨架占位。 */
    private fun downloadAndDeploy(jobId: String) {
        log.warn("恢复横幅「下载并部署」尚未接线（jobId=$jobId）")
    }

    /** TODO(T17 后续)：仅下载需 pull 编排，骨架占位。 */
    private fun downloadOnly(jobId: String) {
        log.warn("恢复横幅「仅下载」尚未接线（jobId=$jobId）")
    }

    override fun dispose() {
        unsubscribe()
    }
}

/** Overview 底部 CLI 健康面板：协议兼容判定 + 不兼容原因，附手动刷新。 */
private class CliHealthPanel(cliHealth: ForgeCliHealthService) : Disposable {

    private val label = JLabel()
    private val refresh = JButton("刷新 CLI 状态").apply {
        addActionListener { cliHealth.refresh() }
    }

    val component: JComponent = JPanel(BorderLayout(6, 0)).apply {
        add(label, BorderLayout.CENTER)
        add(refresh, BorderLayout.EAST)
    }

    private val unsubscribe = cliHealth.addListener { health ->
        ApplicationManager.getApplication().invokeLater { render(health) }
    }

    init {
        render(cliHealth.health)
        cliHealth.refresh() // 首次打开自动探测一次
    }

    private fun render(health: CliHealth?) {
        label.toolTipText = health?.let { renderCliHealth(it).joinToString(" · ") }
        label.text = when {
            health == null -> "CLI 未检测"
            health.verdict == CapabilityVerdict.Compatible && health.handshake != null ->
                "Forge ${health.handshake.clientVersion}  ·  CLI 已就绪"
            else -> "CLI 不可用，请查看 Settings"
        }
    }

    override fun dispose() {
        unsubscribe()
    }
}

/** Settings Tab：项目级 CLI 来源的最小持久化闭环；Run Configuration 级覆盖不在本阶段。 */
private class SettingsPanel(
    project: Project,
    private val settings: ForgeCliSettingsService,
    private val cliHealth: ForgeCliHealthService,
) : Disposable {

    private val autoRun = JCheckBox("用 Forge 执行 Android App 的 Run 和 Debug", ForgeAndroidRouting.enabled(project))
    private val initial = settings.snapshot()
    private val explicitPath = JTextField(initial.explicitPath)
    private val useSystemCli = JCheckBox("主动使用系统 CLI", initial.useSystemCli)
    private val sourceDescription = "显式路径优先。默认使用已验证的托管 CLI，插件未随附时使用 ~/.local/bin/forge。只有勾选系统 CLI 才从 PATH 查找。"
    private val status = JTextArea(8, 0).apply {
        isEditable = false
        lineWrap = true
        wrapStyleWord = true
        font = JLabel().font
    }

    val component: JComponent = JPanel(BorderLayout(0, 6)).apply {
        // 每个控件独占一行，路径输入随 Tool Window 宽度缩放，不能把应用按钮挤到可视区之外。
        val editor = JPanel(java.awt.GridBagLayout()).apply {
            val constraints = java.awt.GridBagConstraints().apply {
                gridx = 0
                gridy = 0
                weightx = 1.0
                fill = java.awt.GridBagConstraints.HORIZONTAL
                anchor = java.awt.GridBagConstraints.WEST
                insets = java.awt.Insets(3, 6, 3, 6)
            }
            fun row(control: JComponent, stretch: Boolean = true) {
                constraints.fill = if (stretch) java.awt.GridBagConstraints.HORIZONTAL else java.awt.GridBagConstraints.NONE
                add(control, constraints)
                constraints.gridy++
            }
            row(autoRun)
            row(JLabel("显式 CLI 绝对路径：").apply { labelFor = explicitPath })
            row(explicitPath)
            row(useSystemCli)
            row(JButton("应用").apply {
                addActionListener {
                    ForgeAndroidRouting.setEnabled(project, autoRun.isSelected)
                    settings.update(explicitPath.text, useSystemCli.isSelected)
                    cliHealth.refresh()
                }
            }, stretch = false)
        }
        add(editor, BorderLayout.NORTH)
        // 说明和握手状态共享可换行的滚动区域，长路径及错误诊断不会撑宽整个表单。
        add(JScrollPane(status).apply {
            horizontalScrollBarPolicy = JScrollPane.HORIZONTAL_SCROLLBAR_NEVER
        }, BorderLayout.CENTER)
    }

    private val unsubscribe = cliHealth.addListener { health ->
        ApplicationManager.getApplication().invokeLater { render(health) }
    }

    init {
        render(cliHealth.health)
    }

    private fun render(health: CliHealth?) {
        val healthText = if (health == null) {
            "当前 CLI：未检测"
        } else {
            renderCliHealth(health).joinToString(" · ")
        }
        status.text = "$sourceDescription\n\n$healthText"
        status.caretPosition = 0
    }

    override fun dispose() {
        unsubscribe()
    }
}
