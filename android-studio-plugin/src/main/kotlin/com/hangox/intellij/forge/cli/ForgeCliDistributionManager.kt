package com.hangox.intellij.forge.cli

import com.intellij.openapi.application.PathManager
import com.intellij.openapi.diagnostic.Logger
import java.nio.file.Files
import java.nio.file.Path
import java.nio.file.StandardCopyOption
import java.nio.file.StandardCopyOption.ATOMIC_MOVE
import java.security.MessageDigest
import java.util.zip.GZIPInputStream

/**
 * T16 托管 CLI 文件系统实现（09 §1.1/§1.3）。
 *
 * [install] 保留 sha 校验、解压和 current 指针切换能力，但当前生产没有资源包、状态持有者或 previous
 * 持久化指针，安装/升级/回滚整条链仍未接线。步骤③只复用 [packagedResourcesAvailable] 和
 * [managedExecutablePath] 暴露真实资源事实：资源缺失时默认托管档明确阻断，不能把 PATH 健康误报成
 * 托管 CLI 可用。后续接安装链时仍必须遵守校验失败二进制从未执行、失败升级不覆盖上一版等纯模型不变量。
 */
class ForgeCliDistributionManager(
    /** 插件资源里托管 CLI 的目录（`forge-macos-arm64.gz` / `forge-linux-x86_64.gz` / `SHA256SUMS` / `VERSION`）。 */
    private val resourceDir: Path,
) {

    private val log = Logger.getInstance(ForgeCliDistributionManager::class.java)

    /** IDE system 目录下的插件专属版本根（09 §1.1：解压到 IDE system 目录，与 `~/.local/bin/forge` 互不干扰）。 */
    val installRoot: Path = defaultInstallRoot()

    /** 当前版本指针（软链）；previous 指针的生产持久化尚未实现，不能据此宣称已具备自动回滚。 */
    private val currentLink: Path = installRoot.resolve("current")

    /** 读 SHA256SUMS 并归约成 filename → hex。文件缺失返回空表（后续 expectedSha256 查不到 → 校验失败）。 */
    fun readSha256Sums(): Map<String, String> = runCatching {
        parseSha256Sums(Files.readString(resourceDir.resolve("SHA256SUMS")))
    }.getOrElse { error ->
        log.warn("SHA256SUMS 读取失败，托管 CLI 将被禁用", error)
        emptyMap()
    }

    /** 读 VERSION（托管 CLI 期望版本；缺失返回 null）。 */
    fun readExpectedVersion(): String? = runCatching {
        Files.readString(resourceDir.resolve("VERSION")).trim().takeIf { it.isNotBlank() }
    }.getOrNull()

    /**
     * 安装/升级托管 CLI 到 [installRoot]/<version>/forge，返回归一化到纯状态机的安装结果。
     *
     * @param platform 目标平台（unsupported 时不装）。
     * @param version 版本目录名（用 VERSION 文件内容）。
     * @param archiveName 该平台的托管包文件名（[CliPlatform.managedArchive]）。
     * @param handshake 解压后对二进制跑 capability 握手的结果（由 [ForgeCliGateway] 提供）；
     *   null = 握手失败/未执行。
     */
    fun install(
        platform: CliPlatform,
        version: String,
        archiveName: String,
        handshake: CapabilityHandshake?,
    ): CliInstallEvent {
        val archive = resourceDir.resolve(archiveName)
        if (!Files.isRegularFile(archive)) return CliInstallEvent.UnpackFailed(version)

        val expectedSha = readSha256Sums()[archiveName]
        val actualSha = sha256Of(archive)
        if (!verifySha256(actualSha, expectedSha)) {
            log.error("托管 CLI 校验失败：$archiveName（期望 ${expectedSha ?: "<缺清单>"}，实际 $actualSha）")
            return CliInstallEvent.ChecksumMismatch(version)
        }

        val targetDir = installRoot.resolve(version)
        return try {
            unpack(archive, targetDir)
            if (handshake == null || capabilityVerdict(handshake) != CapabilityVerdict.Compatible) {
                log.warn("托管 CLI $version 握手失败，回滚到上一版")
                CliInstallEvent.HandshakeFailed(version)
            } else {
                switchCurrentPointer(version)
                CliInstallEvent.Verified(version)
            }
        } catch (error: Throwable) {
            log.warn("托管 CLI $version 解压失败", error)
            CliInstallEvent.UnpackFailed(version)
        }
    }

    /** 原子切换「current」软链指向 <version>（09：切换指针一条命令、原子）。 */
    private fun switchCurrentPointer(version: String) {
        val target = installRoot.resolve(version)
        Files.createDirectories(installRoot)
        val tempLink = installRoot.resolve("current.tmp.${ProcessHandle.current().pid()}")
        Files.deleteIfExists(tempLink)
        Files.createSymbolicLink(tempLink, installRoot.relativize(target))
        try {
            Files.move(tempLink, currentLink, ATOMIC_MOVE)
        } catch (_: java.nio.file.AtomicMoveNotSupportedException) {
            Files.move(tempLink, currentLink, StandardCopyOption.REPLACE_EXISTING)
        }
    }

    /** gzip 解压到 <targetDir>/forge。 */
    private fun unpack(archive: Path, targetDir: Path) {
        Files.createDirectories(targetDir)
        val binary = targetDir.resolve("forge")
        GZIPInputStream(Files.newInputStream(archive)).use { gzip ->
            Files.copy(gzip, binary, StandardCopyOption.REPLACE_EXISTING)
        }
        binary.toFile().setExecutable(true)
    }

    /** 文件 sha256（hex）。 */
    private fun sha256Of(path: Path): String {
        val digest = MessageDigest.getInstance("SHA-256")
        Files.newInputStream(path).use { input ->
            val buffer = ByteArray(8192)
            while (true) {
                val read = input.read(buffer)
                if (read < 0) break
                digest.update(buffer, 0, read)
            }
        }
        return digest.digest().joinToString("") { "%02x".format(it) }
    }

    companion object {
        private const val SHA256_SUMS = "SHA256SUMS"
        private const val VERSION = "VERSION"

        fun defaultInstallRoot(): Path = PathManager.getSystemDir().resolve("forge-cli")

        fun managedExecutablePath(version: String): Path =
            defaultInstallRoot().resolve(version).resolve("forge").toAbsolutePath().normalize()

        /** 当前只探测资源事实；安装/切换/回滚尚未接生产，资源缺失时默认档必须明确阻断。 */
        fun packagedResourcesAvailable(platform: CliPlatform, classLoader: ClassLoader): Boolean {
            val archive = platform.managedArchive ?: return false
            return listOf(archive, SHA256_SUMS, VERSION).all { classLoader.getResource(it) != null }
        }
    }
}
