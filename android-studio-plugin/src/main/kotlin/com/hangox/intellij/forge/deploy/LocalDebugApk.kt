package com.hangox.intellij.forge.deploy

import com.android.apksig.ApkSigner
import com.android.apksig.ApkVerifier
import com.android.ide.common.signing.CertificateInfo
import com.android.ide.common.signing.KeystoreHelper
import com.android.utils.NullLogger
import com.hangox.intellij.forge.context.readApkManifest
import com.hangox.intellij.forge.model.ArtifactRef
import java.io.OutputStream
import java.nio.file.Files
import java.nio.file.Path
import java.nio.file.attribute.PosixFilePermissions
import java.security.DigestInputStream
import java.security.MessageDigest
import java.util.HexFormat
import javax.security.auth.x500.X500Principal

/**
 * 每轮部署只处理一个 APK。不同 runner 自动生成的 Android Debug 证书互不兼容，
 * 因此只对确认使用 SDK 默认签名的可调试包生成本机安装副本。自定义签名和远端原件保持原样。
 */
internal class LocalDebugApk(
    private val expectedApp: String?,
    private val useLocalDebugIdentity: Boolean,
    private val identityDirectory: Path,
    private val diagnostic: (String) -> Unit,
) : AutoCloseable {
    private val temporary = mutableListOf<Path>()
    private var prepared: Result<Path>? = null
    private var closed = false

    @Synchronized
    fun prepare(artifact: ArtifactRef): String {
        check(!closed) { "本次部署已结束" }
        // 各设备共享同一份不可变内容或同一个错误。即使另一个 CLI 覆盖下载路径，
        // 校验、读清单、签名、安装也始终针对本次捕获的字节。
        return (prepared ?: runCatching {
            val input = temporaryApk()
            val hash = Files.newOutputStream(input).use { sha256(Path.of(artifact.localPath), it) }
            check(hash.equals(artifact.sha256, ignoreCase = true)) {
                "下载的 APK 与本次构建的 SHA-256 不一致，已停止安装，请重新构建"
            }
            if (expectedApp == null) input else prepareVerified(input, expectedApp)
        }.also { prepared = it }).getOrThrow().toString()
    }

    private fun temporaryApk(): Path = Files.createTempFile("forge-install-", ".apk").also {
        temporary.add(it)
    }

    @Synchronized
    override fun close() {
        closed = true
        for (path in temporary) {
            try {
                Files.deleteIfExists(path)
            } catch (e: java.io.IOException) {
                diagnostic("清理临时调试 APK 失败：${e.message}")
            }
        }
        temporary.clear()
    }

    private fun prepareVerified(input: Path, packageName: String): Path {
        val manifest = readApkManifest(input.toString())
        check(manifest.applicationId == packageName) { "APK 包名与所选变体不一致，已停止安装" }
        if (!useLocalDebugIdentity || !manifest.debuggable) return input
        val verified = ApkVerifier.Builder(input.toFile()).build().verify()
        check(verified.isVerified) { "APK 的原始签名校验失败，已停止安装" }
        val original = verified.signerCertificates.singleOrNull() ?: return input
        if (verified.signingCertificateLineage != null || verified.sourceStampInfo != null ||
            original.subjectX500Principal !in defaultDebugNames ||
            original.issuerX500Principal != original.subjectX500Principal
        ) return input
        try {
            original.verify(original.publicKey)
        } catch (_: java.security.GeneralSecurityException) {
            return input
        }

        val identity = debugIdentity(identityDirectory, packageName)
        val signer = ApkSigner.SignerConfig.Builder("FORGE", identity.key, listOf(identity.certificate)).build()
        val output = temporaryApk()
        ApkSigner.Builder(listOf(signer))
            .setInputApk(input.toFile())
            .setOutputApk(output.toFile())
            .setV4SigningEnabled(false)
            .build().sign()
        val result = ApkVerifier.Builder(output.toFile()).build().verify()
        check(result.isVerified && result.signerCertificates.singleOrNull() == identity.certificate) {
            "本地调试副本签名校验失败，已停止安装"
        }
        diagnostic("使用工程专属的本地调试签名，远端 APK 保持不变。安装副本 SHA-256：${sha256(output)}")
        return output
    }

    private companion object {
        val defaultDebugNames = setOf(
            X500Principal("CN=Android Debug,O=Android,C=US"),
            X500Principal("C=US,O=Android,CN=Android Debug"),
        )

        fun sha256(path: Path, output: OutputStream = OutputStream.nullOutputStream()): String {
            val digest = MessageDigest.getInstance("SHA-256")
            DigestInputStream(Files.newInputStream(path), digest).use { it.transferTo(output) }
            return HexFormat.of().formatHex(digest.digest())
        }

        // 仅创建插件自己的调试身份，不打开项目签名文件或用户已有的 Android 密钥。
        // 调试库由本机账户权限保护，不设置口令；文件位于 IDE 本地配置区，不参与工程同步。
        @Synchronized
        fun debugIdentity(directory: Path, packageName: String): CertificateInfo {
            val name = HexFormat.of().formatHex(MessageDigest.getInstance("SHA-256").digest(packageName.toByteArray()))
            val store = directory.resolve("$name.p12")
            if (!Files.exists(store)) {
                Files.createDirectories(directory, PosixFilePermissions.asFileAttribute(PosixFilePermissions.fromString("rwx------")))
                val staging = Files.createTempDirectory(directory, "new-")
                val file = staging.resolve("debug.p12")
                try {
                    check(KeystoreHelper.createDebugStore("PKCS12", file.toFile(), "", "", "forge", NullLogger.getLogger())) {
                        "无法创建工程的本地调试身份"
                    }
                    Files.setPosixFilePermissions(file, PosixFilePermissions.fromString("rw-------"))
                    try {
                        // 同一文件系统内创建硬链接，不覆盖并发进程刚发布的身份。
                        Files.createLink(store, file)
                    } catch (_: java.nio.file.FileAlreadyExistsException) {
                        // 同一工程另一个 IDE 实例先完成了创建，统一使用它的身份。
                    }
                } finally {
                    Files.deleteIfExists(file)
                    Files.deleteIfExists(staging)
                }
            }
            return KeystoreHelper.getCertificateInfo("PKCS12", store.toFile(), "", "", "forge")
        }
    }
}
