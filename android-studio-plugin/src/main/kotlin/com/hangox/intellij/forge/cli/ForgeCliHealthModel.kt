package com.hangox.intellij.forge.cli

/**
 * T17 纯模型：CLI 健康事实 + 纯渲染（09-CLI分发升级与回滚.md / ADR-06）。
 *
 * [capabilityVerdict] 的判定与 [ForgeCliDistributionManager.install] 的阻断逻辑都已就绪，
 * 本文件补「呈现层」：把一次 capability 握手的结果归约成用户能读懂的几行文本。
 * 只依赖纯 Kotlin（[CliPlatform]/[CapabilityHandshake]/[CapabilityVerdict] 均无 AS 依赖），
 * 可 JVM 单测——UI 组件（ForgeCliHealthPanel）只做「文本 → 组件」。
 */

/** CLI 健康事实（运行时由 [ForgeCliHealthService] 求值）。 */
data class CliHealth(
    val platform: CliPlatform,
    /** null = capabilities 无响应（CLI 不可达 / 握手解析失败），或来源解析在握手前已阻断。 */
    val handshake: CapabilityHandshake?,
    /** 判定结果；[handshake] 为 null 时按缺全部必需 feature 处理（与 [capabilityVerdict] 一致）。 */
    val verdict: CapabilityVerdict,
    val source: ForgeCliSource? = null,
    val executable: String? = null,
    /** 来源解析/统一握手的准确阻断原因；非 null 时不能再渲染成笼统的“capabilities 无响应”。 */
    val blockedReason: String? = null,
)

/**
 * CLI 健康 → 展示行（纯）。
 *
 * 不兼容时给出具体原因，而不是一句「不可用」：IncompatibleVersion 显示 CLI 报的协议版本与
 * 兼容集合；MissingRequiredFeatures 列出缺失的必需 feature（
 * §㊽：错误要「会响」——列出来用户才知道该升级还是回滚）。
 */
fun renderCliHealth(health: CliHealth): List<String> = buildList {
    val support = if (health.platform.supported) "受支持" else "不支持（硬阻断）"
    add("平台：${health.platform.name}（$support）")

    health.blockedReason?.let { reason ->
        add("CLI：不可用——$reason")
        return@buildList
    }
    if (health.source != null && health.executable != null) {
        add("来源：${forgeCliSourceLabel(health.source)}（${health.executable}）")
    }

    if (health.handshake == null) {
        add("CLI：不可达（capabilities 无响应，按缺全部必需 feature 处理）")
    } else {
        add("CLI 版本：${health.handshake.clientVersion}")
        add("协议版本：${health.handshake.ideProtocolVersion}")
    }

    when (val verdict = health.verdict) {
        is CapabilityVerdict.Compatible -> add("兼容性：兼容")
        is CapabilityVerdict.IncompatibleVersion -> add(
            "兼容性：不兼容——CLI 协议版本 ${health.handshake?.ideProtocolVersion} 不在兼容集合 {${IDE_PROTOCOL_VERSION}}，需升级或回滚",
        )
        is CapabilityVerdict.MissingRequiredFeatures -> add(
            "兼容性：不兼容——缺必需 feature：${verdict.missing.sorted().joinToString(", ")}",
        )
    }
}
