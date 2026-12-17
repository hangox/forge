package com.hangox.intellij.forge.run

import com.android.tools.idea.execution.common.DeployableToDevice
import com.hangox.intellij.forge.context.DuplicatePolicy
import com.hangox.intellij.forge.context.ForgeConfigurationOrigin
import com.hangox.intellij.forge.context.ForgeRunOptions
import com.hangox.intellij.forge.context.SourceConfigKind
import com.hangox.intellij.forge.withPlatformFixture
import com.intellij.execution.RunManager
import com.intellij.execution.configurations.ConfigurationType
import com.intellij.execution.runners.ProgramRunner
import com.intellij.openapi.vfs.LocalFileSystem
import com.intellij.testFramework.fixtures.IdeaTestFixtureFactory
import org.jdom.Element
import java.nio.file.Files
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFailsWith
import kotlin.test.assertFalse
import kotlin.test.assertTrue

class ForgeAndroidProgramRunnerTest {
    private val app = SourceConfigRef(SourceConfigKind.ANDROID_APP.typeId, "app")

    @Test
    fun `原生配置只在已接入工程接管 Run 和 Debug，且切回本地即时生效`() {
        val fixture = IdeaTestFixtureFactory.getFixtureFactory().createFixtureBuilder("ForgeRouting").fixture
        fixture.setUp()
        try {
            val project = fixture.project
            val root = java.nio.file.Path.of(checkNotNull(project.basePath))
            val factory = ConfigurationType.CONFIGURATION_TYPE_EP.extensionList
                .single { it.id == app.typeId }.configurationFactories.first()
            val profile = factory.createTemplateConfiguration(project)
            val runner = ForgeAndroidProgramRunner()
            assertFalse(runner.canRun("Run", profile))
            assertFalse(runner.canRun("Debug", profile))
            val marker = Files.createDirectories(root.resolve(".forge")).resolve("config.toml")
            Files.createFile(marker)
            LocalFileSystem.getInstance().refreshAndFindFileByNioFile(marker)
            assertFalse(runner.canRun("Profile", profile))
            for (executor in listOf("Run", "Debug")) {
                assertTrue(runner.canRun(executor, profile))
                assertEquals(runner.runnerId, ProgramRunner.getRunner(executor, profile)?.runnerId)
            }
            ForgeAndroidRouting.setEnabled(project, false)
            assertFalse(runner.canRun("Run", profile))
            assertFalse(runner.canRun("Debug", profile))
        } finally {
            com.intellij.testFramework.EdtTestUtil.runInEdtAndWait<Throwable> { fixture.tearDown() }
        }
    }

    @Test
    fun `内存配置不修改 IDE 当前选择和配置列表，安装与调试默认启用`() = withPlatformFixture {
        val manager = RunManager.getInstance(project)
        val before = manager.allSettings.toList()
        val selected = manager.selectedConfiguration
        val runner = ForgeAndroidProgramRunner()
        val profile = runner.temporaryProfile(project, "app")
        assertEquals(before, manager.allSettings.toList())
        assertEquals(selected, manager.selectedConfiguration)
        assertTrue(profile.beforeRunTasks.isEmpty())
        assertEquals(app, profile.sourceRef())
        val options = profile.forgeOptions()
        assertTrue(options.installApk && options.pullArtifacts && options.launchApp)
        assertEquals(null, options.artifactSelector)
        assertEquals(DuplicatePolicy.QUEUE, options.duplicatePolicy)
        assertTrue(DeployableToDevice.deploysToLocalDevice(profile))
        assertTrue(DeployableToDevice.deploysToLocalDevice(profile.clone()))
        assertFalse(runner.canRun("Run", profile))
        assertFalse(runner.canRun("Debug", profile))

        val xml = Element("configuration")
        profile.writeExternal(xml)
        val loaded = ForgeRunConfiguration(project, checkNotNull(profile.factory), "restored")
        loaded.readExternal(xml)
        assertEquals(profile.state, loaded.state)
        assertTrue(DeployableToDevice.deploysToLocalDevice(loaded))
        loaded.state = loaded.state.edited(app, AfterBuild.DOWNLOAD, "", DuplicatePolicy.QUEUE)
        assertFalse(DeployableToDevice.deploysToLocalDevice(loaded))
    }

    @Test
    fun `编辑安装动作互斥，显式改绑解除歧义且保留高级参数`() {
        val state = ForgeRunState(ForgeRunOptions.androidAppDefaults(ForgeConfigurationOrigin.AUTOMATIC, "app")
            .copy(installParallelism = 2), false)
        for (action in AfterBuild.entries) {
            val result = state.edited(app, action, "  build/*.apk ", DuplicatePolicy.QUEUE)
            assertEquals(action, AfterBuild.from(result.options))
            assertEquals(2, result.options.installParallelism)
            assertEquals("build/*.apk", result.options.artifactSelector)
            assertEquals(ForgeConfigurationOrigin.AUTOMATIC, result.options.origin)
            assertTrue(result.options.contradictions().isEmpty())
        }
        val fixed = state.copy(invalid = true, invalidReason = InvalidateReason.SOURCE_AMBIGUOUS)
            .edited(app, AfterBuild.LAUNCH, " ", DuplicatePolicy.QUEUE)
        assertFalse(fixed.invalid)
        assertEquals(ForgeConfigurationOrigin.MANUAL, fixed.options.origin)
        assertEquals(null, fixed.options.artifactSelector)
        assertFailsWith<IllegalArgumentException> {
            state.edited(SourceConfigRef(SourceConfigKind.GRADLE.typeId, "app"), AfterBuild.INSTALL, "", DuplicatePolicy.QUEUE)
        }
    }
}
