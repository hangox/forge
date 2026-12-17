package com.hangox.intellij.forge.cli

import com.intellij.openapi.components.PersistentStateComponent
import com.intellij.openapi.components.RoamingType
import com.intellij.openapi.components.Service
import com.intellij.openapi.components.State
import com.intellij.openapi.components.Storage
import com.intellij.openapi.components.StoragePathMacros
import com.intellij.openapi.project.Project
import java.io.File
import java.nio.file.Files
import java.nio.file.InvalidPathException
import java.nio.file.Path

/** 项目级 CLI 来源设置；绝对路径属于本机事实，禁止漫游到其它开发机。 */
data class ForgeCliSettingsSnapshot(
    val explicitPath: String = "",
    val useSystemCli: Boolean = false,
)

/** 显式路径字符串的纯归约结果，供持久化适配层与 JVM 单测共用。 */
sealed interface ExplicitCliPathResolution {
    data class Valid(val path: Path?) : ExplicitCliPathResolution
    data class Invalid(val reason: String) : ExplicitCliPathResolution
}

/**
 * 解析并规范化显式 CLI 路径。
 *
 * 必须要求绝对路径：build / health / recovery 的 cwd 不同，同一配置可能解析成三个文件。允许相对路径
 * 会让 UI 显示的是一个配置，实际执行的却取决于入口 cwd，最终破坏“同一来源”这个核心契约。
 */
fun normalizeExplicitCliPath(raw: String): ExplicitCliPathResolution {
    val value = raw.trim()
    if (value.isEmpty()) return ExplicitCliPathResolution.Valid(null)
    val path = try {
        Path.of(value)
    } catch (_: InvalidPathException) {
        return ExplicitCliPathResolution.Invalid("显式指定的 CLI 路径无效：$value")
    }
    if (!path.isAbsolute) {
        return ExplicitCliPathResolution.Invalid("显式指定的 CLI 必须使用绝对路径：$value")
    }
    return ExplicitCliPathResolution.Valid(path.normalize())
}

/**
 * 项目级 CLI 来源权威入口。
 *
 * 每个顶层动作只调用一次 [resolve]：Run 把返回的 executable 显式捕获到 Handler，Stop/inspect 不再读取
 * Settings 或 PATH；health/recovery 各自在自己的顶层解析一次。这样构建过程中修改设置或升级 CLI，也不会
 * 让 cancel 换一个版本操作同一 job。
 */
@Service(Service.Level.PROJECT)
@State(
    name = "ForgeCliSettings",
    storages = [Storage(StoragePathMacros.WORKSPACE_FILE, roamingType = RoamingType.DISABLED)],
)
class ForgeCliSettingsService(
    @Suppress("UNUSED_PARAMETER") project: Project,
) : PersistentStateComponent<ForgeCliSettingsService.State> {

    class State {
        var explicitPath: String = ""
        var useSystemCli: Boolean = false
    }

    private var state = State()

    @Synchronized
    override fun getState(): State = State().also { copy ->
        copy.explicitPath = state.explicitPath
        copy.useSystemCli = state.useSystemCli
    }

    @Synchronized
    override fun loadState(state: State) {
        this.state = State().also { copy ->
            copy.explicitPath = state.explicitPath.trim()
            copy.useSystemCli = state.useSystemCli
        }
    }

    @Synchronized
    fun snapshot(): ForgeCliSettingsSnapshot = ForgeCliSettingsSnapshot(
        explicitPath = state.explicitPath,
        useSystemCli = state.useSystemCli,
    )

    @Synchronized
    fun update(explicitPath: String, useSystemCli: Boolean) {
        state.explicitPath = explicitPath.trim()
        state.useSystemCli = useSystemCli
    }

    /**
     * 解析来源并完成 ADR-06 要求的统一 capability 握手。任何 Blocked 原因都可直接展示给用户；调用方
     * 不得把它压扁成“capabilities 无响应”，更不得继续尝试 PATH。
     */
    fun resolve(cwd: Path): ForgeCliRuntimeResolution {
        val platform = detectPlatform(System.getProperty("os.name"), System.getProperty("os.arch"))
        val environment = runtimeEnvironment(platform)

        // 平台硬边界必须先于显式路径解析；Windows 即使配置了非法/存在的路径也只报告平台不支持。
        if (!platform.supported) {
            return resolveForgeCliRuntime(
                request = ForgeCliSourceRequest(),
                environment = environment,
                cwd = cwd,
                capabilities = { _, _ -> null },
            )
        }

        val settings = snapshot()
        val explicitPath = when (val normalized = normalizeExplicitCliPath(settings.explicitPath)) {
            is ExplicitCliPathResolution.Valid -> normalized.path
            is ExplicitCliPathResolution.Invalid -> return ForgeCliRuntimeResolution.Blocked(platform, normalized.reason)
        }

        return resolveForgeCliRuntime(
            request = ForgeCliSourceRequest(
                explicitPath = explicitPath,
                useSystemCli = settings.useSystemCli,
                // 托管安装/回滚尚未接生产；不能伪造一个已验证版本让默认档看起来可用。
                managedState = ManagedCliState(),
            ),
            environment = environment,
            cwd = cwd,
            capabilities = { executable, workingDirectory ->
                ForgeCliGateway(executable.toString(), workingDirectory).capabilities()
            },
        )
    }

    private fun runtimeEnvironment(platform: CliPlatform): ForgeCliResolverEnvironment = ForgeCliResolverEnvironment(
        platform = platform,
        managedResourcesAvailable = ForgeCliDistributionManager.packagedResourcesAvailable(platform, javaClass.classLoader),
        managedExecutablePath = { version, _ -> ForgeCliDistributionManager.managedExecutablePath(version) },
        isExecutable = ::isExecutableFile,
        findOnPath = ::findOnPath,
        userLocalCliPath = {
            Path.of(System.getProperty("user.home"), ".local", "bin", "forge").toAbsolutePath().normalize()
        },
    )

    companion object {
        fun getInstance(project: Project): ForgeCliSettingsService =
            project.getService(ForgeCliSettingsService::class.java)
    }
}

private fun isExecutableFile(path: Path): Boolean = Files.isRegularFile(path) && Files.isExecutable(path)

private fun findOnPath(command: String): Path? {
    val pathValue = System.getenv("PATH") ?: return null
    return pathValue.split(File.pathSeparatorChar)
        .asSequence()
        .filter { it.isNotBlank() }
        .mapNotNull { directory ->
            runCatching { Path.of(directory).resolve(command).toAbsolutePath().normalize() }.getOrNull()
        }
        .firstOrNull(::isExecutableFile)
}
