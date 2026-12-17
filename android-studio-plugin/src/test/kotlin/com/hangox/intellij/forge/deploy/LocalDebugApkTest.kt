package com.hangox.intellij.forge.deploy

import com.hangox.intellij.forge.model.ArtifactRef
import java.nio.file.Files
import java.nio.file.Path
import java.security.MessageDigest
import java.util.HexFormat
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFailsWith
import kotlin.test.assertFalse
import kotlin.test.assertNotEquals
import kotlin.test.assertSame
import kotlin.test.assertTrue

class LocalDebugApkTest {
    @Test
    fun `非默认签名保持原字节且不读密钥，后续覆盖下载位置不能改变第二台设备的安装内容`() =
        withArtifact { artifact, keys ->
            val apk = LocalDebugApk(null, false, keys) { error(it) }
            val copy = apk.use {
                val path = Path.of(it.prepare(artifact))
                assertNotEquals(artifact.localPath, path.toString())
                Files.writeString(Path.of(artifact.localPath), "第二轮的产物")
                assertEquals(path.toString(), it.prepare(artifact))
                assertEquals("第一轮的产物", Files.readString(path))
                assertFalse(Files.exists(keys))
                path
            }
            assertFalse(Files.exists(copy))
            assertTrue(Files.exists(Path.of(artifact.localPath)))
            assertFailsWith<IllegalStateException> { apk.prepare(artifact) }
        }

    @Test
    fun `校验失败阻断整轮，即使文件换回正确内容也不能给另一台设备安装`() =
        withArtifact { artifact, keys ->
            val input = Path.of(artifact.localPath)
            Files.writeString(input, "不匹配")
            LocalDebugApk("example.app", true, keys) { error(it) }.use {
                val first = assertFailsWith<IllegalStateException> { it.prepare(artifact) }
                assertTrue(first.message.orEmpty().contains("SHA-256"))
                Files.writeString(input, "第一轮的产物")
                assertSame(first, assertFailsWith<IllegalStateException> { it.prepare(artifact) })
                assertFalse(Files.exists(keys))
            }
        }

    private fun withArtifact(body: (ArtifactRef, Path) -> Unit) {
        val root = Files.createTempDirectory("forge-install-test-")
        val path = root.resolve("app.apk")
        try {
            Files.writeString(path, "第一轮的产物")
            val sha = HexFormat.of().formatHex(MessageDigest.getInstance("SHA-256").digest(Files.readAllBytes(path)))
            body(ArtifactRef(0, "app.apk", "app.apk", path.toString(), sha), root.resolve("keys"))
        } finally {
            Files.deleteIfExists(path)
            Files.deleteIfExists(root)
        }
    }
}
