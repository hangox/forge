package com.hangox.intellij.forge.cli

import kotlin.test.Test
import kotlin.test.assertTrue

/**
 * T17 CLI 健康纯模型的 JVM 单测：渲染层把 [CapabilityVerdict] 的不同分支画成可读文本——
 * 兼容 / 协议版本不兼容（给具体原因）/ 缺必需 feature（列缺失项）/ CLI 不可达（不误判兼容）。
 */
class ForgeCliHealthModelTest {

    private val compatibleHandshake = CapabilityHandshake(
        clientVersion = "0.8.0",
        ideProtocolVersion = IDE_PROTOCOL_VERSION,
        features = REQUIRED_RUN_FEATURES,
    )

    @Test
    fun `兼容握手 → 显示版本 + 兼容`() {
        val lines = renderCliHealth(
            CliHealth(
                platform = CliPlatform.MACOS_ARM64,
                handshake = compatibleHandshake,
                verdict = capabilityVerdict(compatibleHandshake),
                source = ForgeCliSource.EXPLICIT,
                executable = "/opt/forge/bin/forge",
            ),
        )
        assertTrue(lines.any { it.contains("0.8.0") }, "应显示 CLI 版本：$lines")
        assertTrue(lines.any { it.contains("显式 CLI") && it.contains("/opt/forge/bin/forge") }, "应显示实际来源与路径：$lines")
        assertTrue(lines.any { it.contains("兼容性：兼容") }, "应判兼容：$lines")
    }

    @Test
    fun `协议版本不兼容 → 显示具体版本与升级建议`() {
        val handshake = CapabilityHandshake("9.9.9", ideProtocolVersion = 3, features = REQUIRED_RUN_FEATURES)
        val lines = renderCliHealth(
            CliHealth(CliPlatform.MACOS_ARM64, handshake, capabilityVerdict(handshake)),
        )
        val reason = lines.first { it.contains("兼容性") }
        assertTrue(reason.contains("协议版本 3"), "必须点出 CLI 报的协议版本：$reason")
        assertTrue(reason.contains("升级或回滚"), "必须给出下一步动作：$reason")
    }

    @Test
    fun `缺必需 feature → 列出缺失项而非笼统不可用`() {
        val handshake = CapabilityHandshake("0.8.0", ideProtocolVersion = IDE_PROTOCOL_VERSION, features = setOf("inspect.json"))
        val lines = renderCliHealth(
            CliHealth(CliPlatform.LINUX_X86_64, handshake, capabilityVerdict(handshake)),
        )
        val reason = lines.first { it.contains("兼容性") }
        assertTrue(reason.contains("build.ndjson"), "缺失项必须列出 build.ndjson：$reason")
        assertTrue(reason.contains("attach.ndjson"), "缺失项必须列出 attach.ndjson：$reason")
    }

    @Test
    fun `来源解析阻断 → 原样显示原因而不伪装成 capabilities 无响应`() {
        val reason = "托管 CLI 尚未随插件分发：当前构建没有 CLI 二进制打包链路。" +
            "请在 Settings 中配置显式 CLI 绝对路径，或主动选择使用系统 PATH / ~/.local/bin/forge。"
        val lines = renderCliHealth(
            CliHealth(
                platform = CliPlatform.MACOS_ARM64,
                handshake = null,
                verdict = capabilityVerdict(null),
                blockedReason = reason,
            ),
        )
        assertTrue(lines.any { reason in it }, "必须保留来源阻断原文：$lines")
        assertTrue(lines.none { it.contains("capabilities 无响应") }, "不能把资源缺失说成 CLI 无响应：$lines")
    }

    @Test
    fun `CLI 不可达 → 明示不可达，不误判兼容`() {
        val lines = renderCliHealth(
            CliHealth(CliPlatform.MACOS_ARM64, handshake = null, verdict = capabilityVerdict(null)),
        )
        assertTrue(lines.any { it.contains("不可达") }, "必须明示 CLI 不可达：$lines")
        assertTrue(lines.none { it.contains("兼容性：兼容") }, "不可达不得判兼容：$lines")
    }
}
