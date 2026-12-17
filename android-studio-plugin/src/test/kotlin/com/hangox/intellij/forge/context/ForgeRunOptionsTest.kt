package com.hangox.intellij.forge.context

import java.nio.file.Path
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFailsWith
import kotlin.test.assertFalse
import kotlin.test.assertTrue

class ForgeRunOptionsTest {

    @Test
    fun `Android App 默认：pull 安装启动自动 AVD，REPLACE 策略`() {
        val options = ForgeRunOptions.androidAppDefaults(ForgeConfigurationOrigin.AUTOMATIC, "main")
        assertEquals(DuplicatePolicy.REPLACE, options.duplicatePolicy)
        assertTrue(options.pullArtifacts)
        assertTrue(options.installApk)
        assertTrue(options.launchApp)
        assertTrue(options.autoBootSelectedAvds)
        assertEquals(ForgeRunOptions.DEFAULT_WAIT_TIMEOUT_SECONDS, options.waitTimeoutSeconds)
        assertEquals(ForgeRunOptions.DEFAULT_INSTALL_PARALLELISM, options.installParallelism)
        assertEquals(SourceConfigKind.ANDROID_APP.typeId, options.sourceTypeId)
    }

    @Test
    fun `Gradle 默认：只 pull，不安装不启动，QUEUE 策略`() {
        val options = ForgeRunOptions.gradleDefaults(ForgeConfigurationOrigin.MANUAL, "acme-fix-databinding")
        assertEquals(DuplicatePolicy.QUEUE, options.duplicatePolicy)
        assertTrue(options.pullArtifacts)
        assertTrue(!options.installApk)
        assertTrue(!options.launchApp)
        assertTrue(!options.autoBootSelectedAvds)
        assertEquals(SourceConfigKind.GRADLE.typeId, options.sourceTypeId)
    }

    @Test
    fun `pull=false + install=true 是矛盾组合`() {
        val options = ForgeRunOptions.androidAppDefaults(ForgeConfigurationOrigin.AUTOMATIC, "main")
            .copy(pullArtifacts = false, installApk = true)
        assertTrue(options.contradictions().isNotEmpty())
    }

    @Test
    fun `installParallelism 小于 1 是矛盾组合`() {
        val options = ForgeRunOptions.androidAppDefaults(ForgeConfigurationOrigin.AUTOMATIC, "main")
            .copy(installParallelism = 0)
        assertTrue(options.contradictions().any { it.contains("installParallelism") })
    }

    @Test
    fun `默认组合无矛盾`() {
        assertEquals(
            emptyList(),
            ForgeRunOptions.androidAppDefaults(ForgeConfigurationOrigin.AUTOMATIC, "main").contradictions(),
        )
        assertEquals(
            emptyList(),
            ForgeRunOptions.gradleDefaults(ForgeConfigurationOrigin.AUTOMATIC, "acme-fix-databinding").contradictions(),
        )
    }
}

class GradleTaskNamesTest {

    private val root = Path.of("sample-project").toAbsolutePath()

    private fun apk(
        build: String = "app/build",
        flavors: List<String> = emptyList(),
        type: String? = "debug",
        listing: String? = null,
    ) = GradleTaskNames.apkSelector(root, root.resolve(build), flavors, type, listing?.let { root.resolve(it).toString() })

    @Test
    fun `常规 APK 和 IDE 重定向文件均定位远程 assemble 的对应目录`() {
        val redirect = "app/build/intermediates/apk_ide_redirect_file/debug/createDebugApkListingFileRedirect/redirect.txt"
        assertEquals("app/build/outputs/apk/debug/*.apk", apk(listing = redirect))
        assertEquals("app/build/outputs/apk/debug/*.apk", apk(listing = "app/build/intermediates/apk/debug/output-metadata.json"))
        assertEquals("main/build/outputs/apk/common/debug/*.apk", apk("main/build", listOf("common")))
    }

    @Test
    fun `多维 flavor 和自定义构建目录不依赖逻辑模块路径或 APK 文件名`() {
        assertEquals(
            "apps/sample phone/out/outputs/apk/demoMarket/qaDebug/*.apk",
            apk("apps/sample phone/out", listOf("demo", "market"), "qaDebug"),
        )
        assertEquals(
            "app/build/publish/demo/*.apk",
            apk(listing = "app/build/publish/demo/output-metadata.json"),
        )
        assertEquals(":assembleDebug", GradleTaskNames.assembleTask(":", "debug"))
    }

    @Test
    fun `别的模块的输出清单不可改写当前路径，越界和通配符目录不允许扩大范围`() {
        assertEquals(
            "app/build/outputs/apk/debug/*.apk",
            apk(listing = "app2/build/outputs/apk/debug/output-metadata.json"),
        )
        assertFailsWith<IllegalArgumentException> { apk("../another/build") }
        assertFailsWith<IllegalArgumentException> { apk("app*/build") }
        assertFailsWith<IllegalArgumentException> { apk(flavors = listOf("../demo")) }
        assertFailsWith<IllegalArgumentException> { apk(type = null) }
    }

    @Test
    fun `仅安装 Android 应用且没有显式覆盖才推导 APK，下载模式继续使用工程配置`() {
        val app = ForgeRunOptions.androidAppDefaults(ForgeConfigurationOrigin.AUTOMATIC, "app")
        assertTrue(app.shouldInferApkSelector())
        assertFalse(app.copy(artifactSelector = "custom/release.apk").shouldInferApkSelector())
        assertFalse(app.copy(installApk = false).shouldInferApkSelector())
        assertFalse(ForgeRunOptions.gradleDefaults(ForgeConfigurationOrigin.MANUAL, "assemble").shouldInferApkSelector())
    }

    @Test
    fun `main + commonDebug → assembleCommonDebug`() {
        assertEquals(":main:assembleCommonDebug", GradleTaskNames.assembleTask(":main", "commonDebug"))
    }

    @Test
    fun `子模块与纯 debug 变体`() {
        assertEquals(":feature:foo:assembleDebug", GradleTaskNames.assembleTask(":feature:foo", "debug"))
        assertEquals(":main:assembleQaDebug", GradleTaskNames.assembleTask(":main", "qaDebug"))
    }
}
