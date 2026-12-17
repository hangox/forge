package com.hangox.intellij.forge.cli

import com.google.gson.JsonParser

/**
 * T16 纯模型：托管 CLI 的平台矩阵、sha 校验、capability 握手与升级/回滚状态机
 * （09-CLI分发升级与回滚.md / ADR-06 / 05 §三）。
 *
 * 只依赖纯 Kotlin（Gson 仅用于握手 JSON 解析，平台自带），可普通 JVM 单测。
 *
 * 关键反证（10 篇 3.2）：
 * 1. **校验失败的二进制从未被执行**——sha 校验必须先于「切指针/执行」，[cliInstallTransition]
 *    里 `ChecksumMismatch` 不切指针、不标记可用；一个「sha 不一致也照常切版本」的笨实现会被
 *    `ChecksumMismatch 后 current 不变` 这条断言拦住。
 * 2. **失败升级不覆盖上一版二进制和指针**——`HandshakeFailed`/`UnpackFailed` 都不动
 *    `currentVersion`，只记 `failedVersion`；[resolveCli] 在指针被破坏时仍能回落到上一版。
 * 3. **clientVersion 不当兼容判据**——[capabilityVerdict] 只看 [IDE_PROTOCOL_VERSION] +
 *    必需 features，不看 `clientVersion`；「clientVersion 变高就判不兼容」的笨实现会被
 *    `version 变但协议+feature 不变 → 仍 Compatible` 这条断言拦住。
 */

/** 与 ide-protocol/src/common.ts 及插件内的 session_started schema 同步。 */
const val IDE_PROTOCOL_VERSION = 2L

/** 必需 feature——缺任一整体禁用 Run/Debug（05 §三握手失败策略）。 */
val REQUIRED_RUN_FEATURES = setOf(
    "build.ndjson",
    "inspect.json",
    "attach.ndjson",
    "cancel.json",
    "pull.ndjson",
    "artifacts.local-path",
)

/** 动作可选 feature——缺则只禁用对应动作，不整体禁用 Run/Debug。 */
val OPTIONAL_ACTION_FEATURES = setOf("cancel.force.json", "jobs.json", "logs.ndjson")

/** 协议里所有合法 feature（解析时未知字符串按协议破坏拒绝）。 */
val ALL_KNOWN_FEATURES = REQUIRED_RUN_FEATURES + OPTIONAL_ACTION_FEATURES

/** CLI 目标平台（ADR-06 硬边界：mac arm64 / linux x86_64 支持，其余硬阻断）。 */
enum class CliPlatform(
    /** 托管包文件名；null = 不支持（硬阻断）。 */
    val managedArchive: String?,
) {
    MACOS_ARM64("forge-macos-arm64.gz"),
    LINUX_X86_64("forge-linux-x86_64.gz"),
    MACOS_X86_64(null),
    WINDOWS(null),
    UNKNOWN(null),
    ;

    val supported: Boolean get() = managedArchive != null
}

/**
 * 从 JVM 的 os.name / os.arch 归约出目标平台（纯函数，注入字符串便于单测）。
 *
 * macOS arm64 → MACOS_ARM64；Linux x86_64 → LINUX_X86_64；mac x86_64 / Windows / 其它 → 不支持
 * （ADR-06：macOS x86_64 与 Windows 硬阻断，即使用户显式指定系统 CLI 也不放行）。
 */
fun detectPlatform(osName: String, osArch: String): CliPlatform {
    val os = osName.lowercase()
    val arch = osArch.lowercase()
    val isArm64 = arch == "aarch64" || arch == "arm64"
    val isX86_64 = arch == "x86_64" || arch == "amd64"
    return when {
        os.contains("mac") && isArm64 -> CliPlatform.MACOS_ARM64
        os.contains("linux") && isX86_64 -> CliPlatform.LINUX_X86_64
        os.contains("mac") && isX86_64 -> CliPlatform.MACOS_X86_64
        os.contains("win") -> CliPlatform.WINDOWS
        else -> CliPlatform.UNKNOWN
    }
}

/**
 * 解析 CI 产物里的 SHA256SUMS（GNU coreutils 格式：`<hex>  <filename>`，也容忍 `*` 前缀）。
 * 返回 filename → hex 映射；坏行跳过（不整份失败——坏行由 [expectedSha256] 查不到时暴露）。
 */
fun parseSha256Sums(content: String): Map<String, String> {
    val result = mutableMapOf<String, String>()
    for (rawLine in content.lineSequence()) {
        val line = rawLine.trim()
        if (line.isEmpty()) continue
        // 形如 "abc…  forge-macos-arm64.gz" 或 "abc… *forge-linux-x86_64.gz"
        val parts = line.split(Regex("\\s+"), limit = 2)
        if (parts.size != 2) continue
        val hex = parts[0]
        if (!hex.matches(Regex("[0-9a-fA-F]{64}"))) continue
        val fileName = parts[1].trim().removePrefix("*")
        result[fileName] = hex.lowercase()
    }
    return result
}

/** 期望 sha256 与实际比对（大小写不敏感；期望缺失返回 false）。 */
fun verifySha256(actualHex: String, expectedHex: String?): Boolean =
    expectedHex != null && actualHex.lowercase() == expectedHex.lowercase()

/** capability 握手（`forge capabilities --output json` 的唯一结构，对齐 ide-protocol/common.ts）。 */
data class CapabilityHandshake(
    /** 仅展示/诊断；兼容性只以 protocol version + features 判定（ADR-06）。 */
    val clientVersion: String,
    val ideProtocolVersion: Long,
    val features: Set<String>,
)

/**
 * 解析 capability 握手 JSON。形状不符 / 协议版本非数字 / feature 未知或重复 → null（协议破坏）。
 */
fun parseCapabilityHandshake(json: String): CapabilityHandshake? = try {
    val root = JsonParser.parseString(json.trim())
    if (!root.isJsonObject) return null
    val obj = root.asJsonObject
    if (obj.keySet() != setOf("clientVersion", "ideProtocolVersion", "features")) return null
    val clientVersion = obj.get("clientVersion")?.takeIf { it.isJsonPrimitive && it.asJsonPrimitive.isString }?.asString
        ?.takeIf { it.isNotBlank() } ?: return null
    // Gson.asLong 会把 2.5 误截为 2，也会接受数字字符串。
    val version = obj.get("ideProtocolVersion")?.takeIf { it.isJsonPrimitive && it.asJsonPrimitive.isNumber }
        ?.asBigDecimal?.longValueExact()
        ?: return null
    val featuresArr = obj.get("features")?.takeIf { !it.isJsonNull && it.isJsonArray }?.asJsonArray
        ?: return null
    val features = mutableSetOf<String>()
    for (element in featuresArr) {
        val feature = element.takeIf { !it.isJsonNull && it.isJsonPrimitive }?.asString ?: return null
        if (feature !in ALL_KNOWN_FEATURES) return null   // 未知 feature = 协议破坏
        if (!features.add(feature)) return null           // 重复 feature = 协议破坏
    }
    CapabilityHandshake(clientVersion = clientVersion, ideProtocolVersion = version, features = features)
} catch (_: Exception) {
    null
}

/** 握手判定结果。 */
sealed interface CapabilityVerdict {
    /** 协议版本匹配且必需 feature 齐全：可 Run/Debug。 */
    data object Compatible : CapabilityVerdict

    /** 协议版本不匹配：阻断（不降级解析中文 stdout）。 */
    data object IncompatibleVersion : CapabilityVerdict

    /** 缺必需 feature（或握手解析失败）：整体禁用 Run/Debug。 */
    data class MissingRequiredFeatures(val missing: Set<String>) : CapabilityVerdict
}

/**
 * 握手判定：只看 [IDE_PROTOCOL_VERSION] + 必需 features，**不看 clientVersion**。
 * null 握手（解析失败 / CLI 无 capabilities）= 阻断，按缺全部必需 feature 处理。
 */
fun capabilityVerdict(handshake: CapabilityHandshake?): CapabilityVerdict {
    if (handshake == null) return CapabilityVerdict.MissingRequiredFeatures(REQUIRED_RUN_FEATURES)
    if (handshake.ideProtocolVersion != IDE_PROTOCOL_VERSION) return CapabilityVerdict.IncompatibleVersion
    val missing = REQUIRED_RUN_FEATURES - handshake.features
    return if (missing.isEmpty()) CapabilityVerdict.Compatible else CapabilityVerdict.MissingRequiredFeatures(missing)
}

/** 托管 CLI 版本指针状态（纯，无文件系统）。 */
data class ManagedCliState(
    /** 当前可用（已 sha 校验 + 握手通过）的版本；null = 尚无可用版本。 */
    val currentVersion: String? = null,
    /** 上一版已通过校验的版本（升级失败时回落目标）。 */
    val previousVersion: String? = null,
    /** 最近一次升级失败的版本（失败证据，供 UI「查看升级日志」）。 */
    val failedVersion: String? = null,
)

/** 托管 CLI 安装/升级事件（校验 → 解压 → 握手 三关的结果归约）。 */
sealed interface CliInstallEvent {
    /** 目标版本目录名（所有事件都带）。 */
    val version: String

    /** sha256 不一致——**二进制从未执行**，不得切指针。 */
    data class ChecksumMismatch(override val version: String) : CliInstallEvent

    /** 解压失败。 */
    data class UnpackFailed(override val version: String) : CliInstallEvent

    /** 握手失败（协议版本 / 缺必需 feature）。 */
    data class HandshakeFailed(override val version: String) : CliInstallEvent

    /** 三关全过：原子切换为当前版本，旧版本变 previous。 */
    data class Verified(override val version: String) : CliInstallEvent
}

/**
 * 单步状态转移（09 §1.3 升级与回滚语义）。
 *
 * - `Verified`：previous = 旧 current，current = 新版本，清 failedVersion。
 * - 三类失败：**不动 current/previous**，只记 failedVersion——「失败升级不覆盖上一版二进制和指针」。
 * - `ChecksumMismatch` 同样不切指针——「校验失败二进制从未执行」。
 */
fun cliInstallTransition(state: ManagedCliState, event: CliInstallEvent): ManagedCliState = when (event) {
    is CliInstallEvent.Verified -> ManagedCliState(
        currentVersion = event.version,
        previousVersion = state.currentVersion,
        failedVersion = null,
    )
    is CliInstallEvent.ChecksumMismatch,
    is CliInstallEvent.UnpackFailed,
    is CliInstallEvent.HandshakeFailed,
    -> state.copy(failedVersion = event.version)
}

/**
 * 解析「当前应执行哪个 CLI 版本」（纯）：当前版本缺失时回落上一版；都没有 → null（禁用 Run/Debug）。
 * 反证 2 落点：current 指针被破坏/回滚后，[resolveCliVersion] 仍能从 previousVersion 落到上一版。
 */
fun resolveCliVersion(state: ManagedCliState): String? = state.currentVersion ?: state.previousVersion

/** 依次喂一串事件，返回最终状态（测试辅助，也供适配层复用）。 */
fun cliInstallSequence(events: List<CliInstallEvent>, initial: ManagedCliState = ManagedCliState()): ManagedCliState =
    events.fold(initial) { state, event -> cliInstallTransition(state, event) }
