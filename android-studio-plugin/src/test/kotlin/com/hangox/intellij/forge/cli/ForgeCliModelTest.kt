package com.hangox.intellij.forge.cli

import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertNull
import kotlin.test.assertTrue

/**
 * T16 平台矩阵 / sha 校验 / capability 握手 / 升级回滚的正反对照（09 篇 + ADR-06 + 05 §三）。
 *
 * 三条反证：
 * 1. 校验失败的二进制从未执行——ChecksumMismatch 不切指针（current 不变）。
 * 2. 失败升级不覆盖上一版二进制和指针——HandshakeFailed/UnpackFailed 不动 current/previous。
 * 3. clientVersion 不当兼容判据——version 变但协议+feature 不变仍 Compatible。
 */
class ForgeCliPlatformTest {

    @Test
    fun `macOS arm64 → MACOS_ARM64 支持`() {
        assertEquals(CliPlatform.MACOS_ARM64, detectPlatform("Mac OS X", "aarch64"))
        assertEquals(CliPlatform.MACOS_ARM64, detectPlatform("Mac OS X", "arm64"))
        assertTrue(CliPlatform.MACOS_ARM64.supported)
    }

    @Test
    fun `Linux x86_64 → LINUX_X86_64 支持（amd64 别名）`() {
        assertEquals(CliPlatform.LINUX_X86_64, detectPlatform("Linux", "x86_64"))
        assertEquals(CliPlatform.LINUX_X86_64, detectPlatform("Linux", "amd64"))
    }

    @Test
    fun `反证——macOS x86_64 与 Windows 硬阻断，即使显式指定系统 CLI 也不放行`() {
        assertFalse(detectPlatform("Mac OS X", "x86_64").supported, "ADR-06：macOS x86_64 不支持")
        assertFalse(detectPlatform("Windows 11", "amd64").supported, "ADR-06：Windows 不支持")
        assertNull(detectPlatform("Windows 11", "amd64").managedArchive)
    }

    @Test
    fun `未知平台归 UNKNOWN 不支持`() {
        assertFalse(detectPlatform("FreeBSD", "amd64").supported)
    }
}

class ForgeCliShaTest {

    private val sha = "a".repeat(64)

    @Test
    fun `SHA256SUMS 解析——标准格式与星号格式都认`() {
        val sums = parseSha256Sums(
            """
            ${"b".repeat(64)}  forge-macos-arm64.gz
            ${"c".repeat(64)} *forge-linux-x86_64.gz
            """.trimIndent(),
        )
        assertEquals("b".repeat(64), sums["forge-macos-arm64.gz"])
        assertEquals("c".repeat(64), sums["forge-linux-x86_64.gz"])
    }

    @Test
    fun `SHA256SUMS 解析——坏行跳过不整份失败`() {
        val sums = parseSha256Sums(
            """
            不是一行合法的校验和
            ${sha}  forge-macos-arm64.gz
            """.trimIndent(),
        )
        assertEquals(sha, sums["forge-macos-arm64.gz"])
    }

    @Test
    fun `verifySha256 大小写不敏感，期望缺失返回 false`() {
        assertTrue(verifySha256(sha.uppercase(), sha))
        assertFalse(verifySha256(sha, null))
        assertFalse(verifySha256(sha, "b".repeat(64)))
    }
}

class ForgeCliHandshakeTest {

    private fun handshake(clientVersion: String = "0.8.0", version: Long = IDE_PROTOCOL_VERSION, features: Set<String> = REQUIRED_RUN_FEATURES) =
        CapabilityHandshake(clientVersion = clientVersion, ideProtocolVersion = version, features = features)

    @Test
    fun `协议 v2 + 必需 feature 齐全 → Compatible`() {
        assertEquals(CapabilityVerdict.Compatible, capabilityVerdict(handshake(version = 2L)))
    }

    @Test
    fun `反证——clientVersion 变但协议+feature 不变仍 Compatible（version 不当判据）`() {
        val old = capabilityVerdict(handshake(clientVersion = "0.8.0"))
        val new = capabilityVerdict(handshake(clientVersion = "0.9.99"))
        assertEquals(CapabilityVerdict.Compatible, old)
        assertEquals(CapabilityVerdict.Compatible, new, "clientVersion 不能当兼容判据——笨实现会这里判不兼容")
    }

    @Test
    fun `协议版本不在兼容集合 → IncompatibleVersion`() {
        assertEquals(CapabilityVerdict.IncompatibleVersion, capabilityVerdict(handshake(version = 3L)))
        assertEquals(CapabilityVerdict.IncompatibleVersion, capabilityVerdict(handshake(version = 1L)))
        assertEquals(CapabilityVerdict.IncompatibleVersion, capabilityVerdict(handshake(version = 0L)))
    }

    @Test
    fun `缺必需 feature → MissingRequiredFeatures 列出具体缺失`() {
        val missing = REQUIRED_RUN_FEATURES - "build.ndjson"
        val verdict = capabilityVerdict(handshake(features = missing))
        assertEquals(CapabilityVerdict.MissingRequiredFeatures(setOf("build.ndjson")), verdict)
    }

    @Test
    fun `缺可选 feature 不整体禁用（jobs json 等只禁对应动作）`() {
        val verdict = capabilityVerdict(handshake(features = REQUIRED_RUN_FEATURES)) // 不含任何可选
        assertEquals(CapabilityVerdict.Compatible, verdict, "可选 feature 缺失不得整体禁用 Run/Debug")
    }

    @Test
    fun `握手解析——未知 feature 或坏 JSON 判协议破坏`() {
        assertNull(parseCapabilityHandshake("""{"clientVersion":"0.8.0","ideProtocolVersion":2,"features":["unknown.feature"]}"""))
        assertNull(parseCapabilityHandshake("not-json"))
    }

    @Test
    fun `协议不能以数字字符串或截断小数冒充 v2`() {
        for (invalid in listOf("2.1", "\"2\"")) {
            assertNull(parseCapabilityHandshake("""{"clientVersion":"test","ideProtocolVersion":$invalid,"features":[]}"""))
        }
    }

    @Test
    fun `反证——重复 feature 不得被 Set 静默去重后接受`() {
        val json = """{"clientVersion":"0.8.0","ideProtocolVersion":2,"features":["build.ndjson","build.ndjson"]}"""
        val parsed = parseCapabilityHandshake(json)

        println("反证原始输出：inputFeatures=[build.ndjson, build.ndjson], parseResult=$parsed")
        assertNull(parsed, "不做 duplicate guard 的实现会把两项折成 Set 后错误接受")
    }

    @Test
    fun `null 握手（CLI 无 capabilities 或解析失败）按缺全部必需 feature 阻断`() {
        assertEquals(
            CapabilityVerdict.MissingRequiredFeatures(REQUIRED_RUN_FEATURES),
            capabilityVerdict(null),
        )
    }
}

class ForgeCliInstallTest {

    @Test
    fun `反证——ChecksumMismatch 不切指针，校验失败二进制从未执行`() {
        val state = cliInstallSequence(
            listOf(CliInstallEvent.Verified("0.8.0"), CliInstallEvent.ChecksumMismatch("0.8.1")),
        )
        assertEquals("0.8.0", state.currentVersion, "sha 失败不得切换当前版本")
        assertEquals("0.8.1", state.failedVersion)
    }

    @Test
    fun `反证——HandshakeFailed 不覆盖上一版二进制和指针`() {
        val state = cliInstallSequence(
            listOf(CliInstallEvent.Verified("0.8.0"), CliInstallEvent.HandshakeFailed("0.8.1")),
        )
        assertEquals("0.8.0", state.currentVersion, "失败升级不得覆盖当前版本")
        assertEquals("0.8.1", state.failedVersion)
    }

    @Test
    fun `反证——UnpackFailed 同样不覆盖上一版`() {
        val state = cliInstallSequence(
            listOf(CliInstallEvent.Verified("0.8.0"), CliInstallEvent.UnpackFailed("0.8.1")),
        )
        assertEquals("0.8.0", state.currentVersion)
        assertEquals("0.8.1", state.failedVersion)
    }

    @Test
    fun `Verified 原子切换——旧版本变 previous，清 failedVersion`() {
        val state = cliInstallSequence(
            listOf(CliInstallEvent.Verified("0.8.0"), CliInstallEvent.HandshakeFailed("0.8.1"), CliInstallEvent.Verified("0.8.2")),
        )
        assertEquals("0.8.2", state.currentVersion)
        assertEquals("0.8.0", state.previousVersion)
        assertNull(state.failedVersion)
    }

    @Test
    fun `首次安装失败——current 仍 null，resolveCliVersion 落到 null`() {
        val state = cliInstallSequence(listOf(CliInstallEvent.HandshakeFailed("0.8.0")))
        assertNull(state.currentVersion)
        assertNull(resolveCliVersion(state))
    }

    @Test
    fun `resolveCliVersion——current 缺失时回落上一版`() {
        val state = cliInstallSequence(listOf(CliInstallEvent.Verified("0.8.0")))
        assertEquals("0.8.0", resolveCliVersion(state))
    }
}
