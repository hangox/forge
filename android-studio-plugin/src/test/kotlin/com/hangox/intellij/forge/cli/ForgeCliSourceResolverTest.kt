package com.hangox.intellij.forge.cli

import java.nio.file.Path
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertIs
import kotlin.test.assertTrue

class ForgeCliSourceResolverTest {

    private val managedMac = Path.of("/ide/system/forge-cli/0.8.0/forge")
    private val managedPrevious = Path.of("/ide/system/forge-cli/0.7.9/forge")
    private val explicit = Path.of("/opt/forge-debug")
    private val pathForge = Path.of("/usr/local/bin/forge")
    private val userLocalForge = Path.of("/Users/test/.local/bin/forge")

    @Test
    fun `反证——PATH 有 forge 但未选择系统来源时仍使用托管 CLI`() {
        val probe = Probe(
            executablePaths = setOf(managedMac, pathForge),
            pathResult = pathForge,
        )

        val result = resolveForgeCliSource(
            request = ForgeCliSourceRequest(managedState = ManagedCliState(currentVersion = "0.8.0")),
            environment = probe.environment(),
        )

        assertEquals(
            ForgeCliSourceResolution.Resolved(managedMac, ForgeCliSource.MANAGED, managedVersion = "0.8.0"),
            result,
        )
        assertEquals(0, probe.pathLookups, "默认档不得读取 PATH，更不能让 PATH 静默覆盖托管 CLI")
        assertEquals(0, probe.userLocalLookups, "有已验证托管版本时不得读取 ~/.local/bin/forge")
    }

    @Test
    fun `反证——托管和官方固定路径均不可用时明确阻断且不 fallback 到 PATH`() {
        val probe = Probe(
            managedResourcesAvailable = false,
            executablePaths = setOf(pathForge),
            pathResult = pathForge,
        )

        val result = resolveForgeCliSource(
            request = ForgeCliSourceRequest(),
            environment = probe.environment(),
        )

        val blocked = assertIs<ForgeCliSourceResolution.Blocked>(result)
        assertTrue(blocked.reason.contains("托管 CLI 尚未随插件分发"), blocked.reason)
        assertTrue(blocked.reason.contains("Settings 中配置显式 CLI 绝对路径"), blocked.reason)
        assertTrue(blocked.reason.contains("系统 PATH / ~/.local/bin/forge"), blocked.reason)
        assertEquals(0, probe.pathLookups, "托管失败不是系统来源的隐式授权")
        assertEquals(1, probe.userLocalLookups)
    }

    @Test
    fun `未分发托管资源时只查官方固定路径并完成握手，忽略 PATH 上的同名命令`() {
        val probe = Probe(
            managedResourcesAvailable = false,
            executablePaths = setOf(pathForge, userLocalForge),
            pathResult = pathForge,
        )
        val checked = mutableListOf<Path>()
        val resolution = resolveForgeCliRuntime(ForgeCliSourceRequest(), probe.environment(), Path.of("/project")) { exe, _ ->
            checked.add(exe)
            CapabilityHandshake("v0.29.0", IDE_PROTOCOL_VERSION, REQUIRED_RUN_FEATURES)
        }
        val ready = assertIs<ForgeCliRuntimeResolution.Ready>(resolution)
        assertEquals(ForgeCliSource.USER_LOCAL, ready.source)
        assertEquals(userLocalForge, ready.executable)
        assertEquals(listOf(userLocalForge), checked)
        assertEquals(0, probe.pathLookups)
    }

    @Test
    fun `官方固定路径握手失败时不得静默改用 PATH`() {
        val probe = Probe(
            managedResourcesAvailable = false,
            executablePaths = setOf(pathForge, userLocalForge),
            pathResult = pathForge,
        )
        val resolution = resolveForgeCliRuntime(ForgeCliSourceRequest(), probe.environment(), Path.of("/project")) { _, _ ->
            null
        }
        val blocked = assertIs<ForgeCliRuntimeResolution.Blocked>(resolution)
        assertTrue(blocked.reason.contains(userLocalForge.toString()))
        assertEquals(0, probe.pathLookups)
    }

    @Test
    fun `已验证托管版本丢失时不得切换到官方固定路径或 PATH`() {
        val probe = Probe(
            managedResourcesAvailable = false,
            executablePaths = setOf(pathForge, userLocalForge),
            pathResult = pathForge,
        )
        val resolution = resolveForgeCliSource(
            ForgeCliSourceRequest(managedState = ManagedCliState(currentVersion = "0.8.0")),
            probe.environment(),
        )
        val blocked = assertIs<ForgeCliSourceResolution.Blocked>(resolution)
        assertTrue(blocked.reason.contains(managedMac.toString()))
        assertEquals(0, probe.userLocalLookups)
        assertEquals(0, probe.pathLookups)
    }

    @Test
    fun `反证——Windows 即使显式指定可执行 CLI 仍然硬阻断`() {
        val probe = Probe(
            platform = CliPlatform.WINDOWS,
            executablePaths = setOf(explicit),
        )

        val result = resolveForgeCliSource(
            request = ForgeCliSourceRequest(explicitPath = explicit),
            environment = probe.environment(),
        )

        val blocked = assertIs<ForgeCliSourceResolution.Blocked>(result)
        assertTrue(blocked.reason.contains("Windows"), blocked.reason)
        assertEquals(0, probe.executableChecks, "平台硬边界必须先于显式路径旁路")
    }

    @Test
    fun `反证——macOS x86_64 硬阻断`() {
        val probe = Probe(platform = CliPlatform.MACOS_X86_64)

        val result = resolveForgeCliSource(
            request = ForgeCliSourceRequest(managedState = ManagedCliState(currentVersion = "0.8.0")),
            environment = probe.environment(),
        )

        val blocked = assertIs<ForgeCliSourceResolution.Blocked>(result)
        assertTrue(blocked.reason.contains("macOS x86_64"), blocked.reason)
        assertEquals(0, probe.executableChecks)
    }

    @Test
    fun `显式指定优先于可用托管 CLI`() {
        val probe = Probe(executablePaths = setOf(explicit, managedMac))

        val result = resolveForgeCliSource(
            request = ForgeCliSourceRequest(
                explicitPath = explicit,
                managedState = ManagedCliState(currentVersion = "0.8.0"),
            ),
            environment = probe.environment(),
        )

        assertEquals(
            ForgeCliSourceResolution.Resolved(explicit, ForgeCliSource.EXPLICIT),
            result,
        )
        assertEquals(0, probe.managedPathLookups, "显式来源命中后不应再解析托管路径")
    }

    @Test
    fun `托管 current 缺失时复用 resolveCliVersion 回落 previousVersion`() {
        val probe = Probe(executablePaths = setOf(managedPrevious))

        val result = resolveForgeCliSource(
            request = ForgeCliSourceRequest(
                managedState = ManagedCliState(currentVersion = null, previousVersion = "0.7.9"),
            ),
            environment = probe.environment(),
        )

        assertEquals(
            ForgeCliSourceResolution.Resolved(
                managedPrevious,
                ForgeCliSource.MANAGED,
                managedVersion = "0.7.9",
            ),
            result,
        )
        assertEquals(listOf("0.7.9"), probe.managedVersions)
    }

    @Test
    fun `用户主动选择系统来源后才查 PATH`() {
        val probe = Probe(
            executablePaths = setOf(managedMac, pathForge),
            pathResult = pathForge,
        )

        val result = resolveForgeCliSource(
            request = ForgeCliSourceRequest(
                useSystemCli = true,
                managedState = ManagedCliState(currentVersion = "0.8.0"),
            ),
            environment = probe.environment(),
        )

        assertEquals(
            ForgeCliSourceResolution.Resolved(pathForge, ForgeCliSource.SYSTEM),
            result,
        )
        assertEquals(1, probe.pathLookups)
        assertEquals(0, probe.managedPathLookups, "主动选择系统来源后不应被默认托管来源覆盖")
    }

    @Test
    fun `系统来源 PATH 未命中时只读用户 local forge`() {
        val probe = Probe(
            executablePaths = setOf(userLocalForge),
            pathResult = null,
        )

        val result = resolveForgeCliSource(
            request = ForgeCliSourceRequest(useSystemCli = true),
            environment = probe.environment(),
        )

        assertEquals(
            ForgeCliSourceResolution.Resolved(userLocalForge, ForgeCliSource.SYSTEM),
            result,
        )
        assertEquals(1, probe.pathLookups)
        assertEquals(1, probe.userLocalLookups)
    }

    @Test
    fun `用户主动选择系统来源但两处都查不到时给出明确原因`() {
        val probe = Probe(pathResult = null)

        val result = resolveForgeCliSource(
            request = ForgeCliSourceRequest(useSystemCli = true),
            environment = probe.environment(),
        )

        val blocked = assertIs<ForgeCliSourceResolution.Blocked>(result)
        assertTrue(blocked.reason.contains("系统 CLI 不可用"), blocked.reason)
        assertTrue(blocked.reason.contains("PATH"), blocked.reason)
        assertTrue(blocked.reason.contains(userLocalForge.toString()), blocked.reason)
        assertEquals(1, probe.pathLookups)
        assertEquals(1, probe.userLocalLookups)
    }

    @Test
    fun `显式路径不可执行时明确阻断而不静默回退托管`() {
        val probe = Probe(executablePaths = setOf(managedMac))

        val result = resolveForgeCliSource(
            request = ForgeCliSourceRequest(
                explicitPath = explicit,
                managedState = ManagedCliState(currentVersion = "0.8.0"),
            ),
            environment = probe.environment(),
        )

        val blocked = assertIs<ForgeCliSourceResolution.Blocked>(result)
        assertTrue(blocked.reason.contains("显式指定的 CLI 不可用"), blocked.reason)
        assertEquals(0, probe.managedPathLookups, "显式配置错误必须暴露，不能静默改用另一来源")
    }

    @Test
    fun `统一握手通过后才返回 Ready 并保留来源路径`() {
        val probe = Probe(executablePaths = setOf(explicit))
        val cwd = Path.of("/workspace/project")
        val handshake = CapabilityHandshake("0.9.0", IDE_PROTOCOL_VERSION, REQUIRED_RUN_FEATURES)
        var observedExecutable: Path? = null
        var observedCwd: Path? = null

        val result = resolveForgeCliRuntime(
            request = ForgeCliSourceRequest(explicitPath = explicit),
            environment = probe.environment(),
            cwd = cwd,
            capabilities = { executable, workingDirectory ->
                observedExecutable = executable
                observedCwd = workingDirectory
                handshake
            },
        )

        assertEquals(
            ForgeCliRuntimeResolution.Ready(
                platform = CliPlatform.MACOS_ARM64,
                executable = explicit,
                source = ForgeCliSource.EXPLICIT,
                handshake = handshake,
            ),
            result,
        )
        assertEquals(explicit, observedExecutable)
        assertEquals(cwd, observedCwd)
    }

    @Test
    fun `来源解析已阻断时不执行 capability 握手`() {
        val probe = Probe(managedResourcesAvailable = false, pathResult = pathForge, executablePaths = setOf(pathForge))
        var handshakeCalls = 0

        val result = resolveForgeCliRuntime(
            request = ForgeCliSourceRequest(),
            environment = probe.environment(),
            cwd = Path.of("/workspace/project"),
            capabilities = { _, _ ->
                handshakeCalls += 1
                error("来源阻断后不应握手")
            },
        )

        val blocked = assertIs<ForgeCliRuntimeResolution.Blocked>(result)
        assertTrue(blocked.reason.contains("尚未随插件分发"), blocked.reason)
        assertEquals(0, handshakeCalls)
        assertEquals(0, probe.pathLookups, "默认托管档失败后仍不得 fallback PATH")
    }

    @Test
    fun `握手缺必需 feature 时保留来源类别与具体缺失项`() {
        val probe = Probe(executablePaths = setOf(explicit))
        val handshake = CapabilityHandshake("0.9.0", IDE_PROTOCOL_VERSION, REQUIRED_RUN_FEATURES - "attach.ndjson")

        val result = resolveForgeCliRuntime(
            request = ForgeCliSourceRequest(explicitPath = explicit),
            environment = probe.environment(),
            cwd = Path.of("/workspace/project"),
            capabilities = { _, _ -> handshake },
        )

        val blocked = assertIs<ForgeCliRuntimeResolution.Blocked>(result)
        assertTrue(blocked.reason.contains("显式 CLI 不兼容"), blocked.reason)
        assertTrue(blocked.reason.contains("attach.ndjson"), blocked.reason)
    }

    private inner class Probe(
        private val platform: CliPlatform = CliPlatform.MACOS_ARM64,
        private val managedResourcesAvailable: Boolean = true,
        private val executablePaths: Set<Path> = emptySet(),
        private val pathResult: Path? = null,
    ) {
        var pathLookups: Int = 0
        var userLocalLookups: Int = 0
        var executableChecks: Int = 0
        var managedPathLookups: Int = 0
        val managedVersions = mutableListOf<String>()

        fun environment(): ForgeCliResolverEnvironment = ForgeCliResolverEnvironment(
            platform = platform,
            managedResourcesAvailable = managedResourcesAvailable,
            managedExecutablePath = { version, _ ->
                managedPathLookups += 1
                managedVersions += version
                when (version) {
                    "0.7.9" -> managedPrevious
                    else -> managedMac
                }
            },
            isExecutable = { path ->
                executableChecks += 1
                path in executablePaths
            },
            findOnPath = { command ->
                assertEquals("forge", command)
                pathLookups += 1
                pathResult
            },
            userLocalCliPath = {
                userLocalLookups += 1
                userLocalForge
            },
        )
    }
}
