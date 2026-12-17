package com.hangox.intellij.forge.cli

import java.nio.file.Path

/** CLI 的实际来源档位，供 Settings 与运行界面明确展示。 */
enum class ForgeCliSource {
    EXPLICIT,
    MANAGED,
    USER_LOCAL,
    SYSTEM,
}

/**
 * 一次 CLI 来源解析请求。
 *
 * [useSystemCli] 是用户主动做出的来源选择；它不是“托管不可用时允许兜底”的开关。显式路径仍保持
 * ADR-06 的最高优先级，便于高级开发和排错。
 */
data class ForgeCliSourceRequest(
    val explicitPath: Path? = null,
    val useSystemCli: Boolean = false,
    val managedState: ManagedCliState = ManagedCliState(),
)

/**
 * resolver 需要的外部事实。平台探测、文件系统和 PATH 查询全部由适配层注入，纯单测无需接触真实环境。
 *
 * [managedResourcesAvailable] 表示当前插件包是否具备该平台的托管归档、SHA256SUMS 与 VERSION；已安装且
 * 仍可执行的上一版不依赖这些资源继续存在，因此 resolver 会优先尝试 [managedState] 指向的已验证版本。
 */
data class ForgeCliResolverEnvironment(
    val platform: CliPlatform,
    val managedResourcesAvailable: Boolean,
    val managedExecutablePath: (version: String, platform: CliPlatform) -> Path,
    val isExecutable: (Path) -> Boolean,
    val findOnPath: (command: String) -> Path?,
    val userLocalCliPath: () -> Path,
)

/** 来源解析结果。阻断必须携带可直接展示给用户的原因，禁止用 null 丢失诊断信息。 */
sealed interface ForgeCliSourceResolution {
    data class Resolved(
        val executable: Path,
        val source: ForgeCliSource,
        /** 仅托管来源有值，用于诊断 current → previous 的实际落点。 */
        val managedVersion: String? = null,
    ) : ForgeCliSourceResolution

    data class Blocked(val reason: String) : ForgeCliSourceResolution
}

/** 已完成来源解析与 capability 握手的运行时结果。 */
sealed interface ForgeCliRuntimeResolution {
    val platform: CliPlatform

    data class Ready(
        override val platform: CliPlatform,
        val executable: Path,
        val source: ForgeCliSource,
        val handshake: CapabilityHandshake,
        val managedVersion: String? = null,
    ) : ForgeCliRuntimeResolution

    data class Blocked(
        override val platform: CliPlatform,
        val reason: String,
    ) : ForgeCliRuntimeResolution
}

/**
 * 在纯来源解析之后统一执行 capability 握手。三种来源共用这一关，不能让 Health 验过而 Run/Recovery
 * 直接执行；Blocked 保留准确原因，调用方不得压扁成“capabilities 无响应”。
 */
fun resolveForgeCliRuntime(
    request: ForgeCliSourceRequest,
    environment: ForgeCliResolverEnvironment,
    cwd: Path,
    capabilities: (executable: Path, cwd: Path) -> CapabilityHandshake?,
): ForgeCliRuntimeResolution {
    return when (val source = resolveForgeCliSource(request, environment)) {
        is ForgeCliSourceResolution.Blocked -> ForgeCliRuntimeResolution.Blocked(environment.platform, source.reason)
        is ForgeCliSourceResolution.Resolved -> {
            val handshake = capabilities(source.executable, cwd)
                ?: return ForgeCliRuntimeResolution.Blocked(
                    environment.platform,
                    "${forgeCliSourceLabel(source.source)} 不可用：${source.executable} 无法完成 capability 握手",
                )
            when (val verdict = capabilityVerdict(handshake)) {
                CapabilityVerdict.Compatible -> ForgeCliRuntimeResolution.Ready(
                    platform = environment.platform,
                    executable = source.executable,
                    source = source.source,
                    handshake = handshake,
                    managedVersion = source.managedVersion,
                )
                CapabilityVerdict.IncompatibleVersion -> ForgeCliRuntimeResolution.Blocked(
                    environment.platform,
                    "${forgeCliSourceLabel(source.source)} 不兼容：CLI 协议版本 ${handshake.ideProtocolVersion} 不在兼容集合 {$IDE_PROTOCOL_VERSION}",
                )
                is CapabilityVerdict.MissingRequiredFeatures -> ForgeCliRuntimeResolution.Blocked(
                    environment.platform,
                    "${forgeCliSourceLabel(source.source)} 不兼容：缺必需 feature：${verdict.missing.sorted().joinToString(", ")}",
                )
            }
        }
    }
}

internal fun forgeCliSourceLabel(source: ForgeCliSource): String = when (source) {
    ForgeCliSource.EXPLICIT -> "显式 CLI"
    ForgeCliSource.MANAGED -> "托管 CLI"
    ForgeCliSource.USER_LOCAL -> "用户目录 CLI"
    ForgeCliSource.SYSTEM -> "系统 CLI"
}

/**
 * 显式配置优先，只有主动选用系统 CLI 才查询 PATH。默认复用托管版本，未分发托管资源的
 * 插件可直接使用官方安装脚本的固定路径；已配置版本丢失或握手失败时不切换来源。
 */
fun resolveForgeCliSource(
    request: ForgeCliSourceRequest,
    environment: ForgeCliResolverEnvironment,
): ForgeCliSourceResolution {
    unsupportedPlatformReason(environment.platform)?.let { reason ->
        return ForgeCliSourceResolution.Blocked(reason)
    }

    request.explicitPath?.let { explicitPath ->
        return if (environment.isExecutable(explicitPath)) {
            ForgeCliSourceResolution.Resolved(explicitPath, ForgeCliSource.EXPLICIT)
        } else {
            ForgeCliSourceResolution.Blocked("显式指定的 CLI 不可用：$explicitPath 不是可执行文件")
        }
    }

    if (request.useSystemCli) return resolveSystemCli(environment)
    val version = resolveCliVersion(request.managedState)
    if (version != null) {
        val executable = environment.managedExecutablePath(version, environment.platform)
        return if (environment.isExecutable(executable)) {
            ForgeCliSourceResolution.Resolved(
                executable = executable,
                source = ForgeCliSource.MANAGED,
                managedVersion = version,
            )
        } else {
            ForgeCliSourceResolution.Blocked("托管 CLI 不可用：已验证版本 $version 的可执行文件缺失（$executable）")
        }
    }

    if (environment.managedResourcesAvailable) {
        return ForgeCliSourceResolution.Blocked("托管 CLI 不可用：没有已验证的 current 或 previous 版本")
    }

    val userLocal = environment.userLocalCliPath()
    return if (environment.isExecutable(userLocal)) {
        ForgeCliSourceResolution.Resolved(userLocal, ForgeCliSource.USER_LOCAL)
    } else {
        ForgeCliSourceResolution.Blocked(
            "未找到可执行的 $userLocal，托管 CLI 尚未随插件分发。" +
                "请在 Forge → Settings 中配置显式 CLI 绝对路径，或主动选择使用系统 PATH / ~/.local/bin/forge。",
        )
    }
}

private fun resolveSystemCli(environment: ForgeCliResolverEnvironment): ForgeCliSourceResolution {
    val pathCandidate = environment.findOnPath("forge")
    if (pathCandidate != null && environment.isExecutable(pathCandidate)) {
        return ForgeCliSourceResolution.Resolved(pathCandidate, ForgeCliSource.SYSTEM)
    }

    val userLocalCandidate = environment.userLocalCliPath()
    if (environment.isExecutable(userLocalCandidate)) {
        return ForgeCliSourceResolution.Resolved(userLocalCandidate, ForgeCliSource.SYSTEM)
    }

    return ForgeCliSourceResolution.Blocked(
        "系统 CLI 不可用：PATH 与 $userLocalCandidate 均未找到可执行的 forge",
    )
}

private fun unsupportedPlatformReason(platform: CliPlatform): String? = when (platform) {
    CliPlatform.MACOS_ARM64,
    CliPlatform.LINUX_X86_64,
    -> null

    CliPlatform.MACOS_X86_64 -> "当前平台不支持 Forge Run/Debug：macOS x86_64 被 ADR-06 硬阻断"
    CliPlatform.WINDOWS -> "当前平台不支持 Forge Run/Debug：Windows 被 ADR-06 硬阻断，即使显式指定 CLI 也不放行"
    CliPlatform.UNKNOWN -> "当前平台不支持 Forge Run/Debug：无法识别受支持的操作系统与 CPU 架构"
}
