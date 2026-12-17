package com.hangox.intellij.forge.run

import com.google.gson.Gson
import com.hangox.intellij.forge.context.DuplicatePolicy
import com.hangox.intellij.forge.context.ForgeConfigurationOrigin
import com.hangox.intellij.forge.context.ForgeRunOptions
import com.hangox.intellij.forge.context.RemoteTask
import com.hangox.intellij.forge.context.SourceConfigKind
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertTrue

/**
 * 04 §1.1 与 UC-04 验收断言的正反对照：幂等、新模块补齐、失效 invalid、手动不覆盖、
 * 同名不同 typeId 不误绑；以及 Run/Debug 提交前校验。
 */
class ForgeAutoConfigReconcilerTest {

    private val reconciler = ForgeAutoConfigReconciler()

    private val appType = SourceConfigKind.ANDROID_APP.typeId

    private fun app(name: String) = SourceConfigRef(appType, name)

    private fun autoConfig(
        module: String,
        sourceName: String = module,
        invalid: Boolean = false,
    ) = ForgeConfigFact(
        name = forgeAutoConfigName(module),
        origin = ForgeConfigurationOrigin.AUTOMATIC,
        source = app(sourceName),
        invalid = invalid,
    )

    // ── 幂等：连续 Sync 两次不产生重复副本 ──

    @Test
    fun `每个可唯一识别模块恰好一个自动配置`() {
        val actions = reconciler.reconcile(
            existing = emptyList(),
            androidAppSourcesByModule = mapOf(
                "main" to listOf(app("main")),
                "feature" to listOf(app("feature-config")),
            ),
        )
        val creates = actions.filterIsInstance<ReconcileAction.Create>()
        assertEquals(2, creates.size)
        assertEquals(setOf("Forge • main", "Forge • feature"), creates.map { it.configName }.toSet())
    }

    @Test
    fun `重复 Sync 幂等——稳态输入产生零动作`() {
        // 第一次 reconcile 后形成的稳态：两个自动配置、绑定到唯一源。
        val steady = listOf(autoConfig("main"), autoConfig("feature", sourceName = "feature-config"))
        val sources = mapOf(
            "main" to listOf(app("main")),
            "feature" to listOf(app("feature-config")),
        )
        assertEquals(emptyList(), reconciler.reconcile(steady, sources))
    }

    @Test
    fun `已有自动配置时不再创建副本`() {
        val actions = reconciler.reconcile(
            existing = listOf(autoConfig("main")),
            androidAppSourcesByModule = mapOf("main" to listOf(app("main"))),
        )
        assertTrue(actions.none { it is ReconcileAction.Create })
    }

    // ── 新模块补齐 ──

    @Test
    fun `新模块在下一次 Sync 被补齐`() {
        val actions = reconciler.reconcile(
            existing = listOf(autoConfig("main")),
            androidAppSourcesByModule = mapOf(
                "main" to listOf(app("main")),
                "new-feature" to listOf(app("new-feature-config")),
            ),
        )
        assertEquals(
            listOf(ReconcileAction.Create("Forge • new-feature", app("new-feature-config"))),
            actions,
        )
    }

    // ── 失效源 → invalid ──

    @Test
    fun `源配置删除后保留配置并标 invalid`() {
        val actions = reconciler.reconcile(
            existing = listOf(autoConfig("main")),
            androidAppSourcesByModule = emptyMap(), // main 的源配置没了
        )
        assertEquals(
            listOf(ReconcileAction.Invalidate("Forge • main", InvalidateReason.SOURCE_MISSING)),
            actions,
        )
    }

    @Test
    fun `模块下多个源配置时标 invalid（不再唯一）`() {
        val actions = reconciler.reconcile(
            existing = listOf(autoConfig("main")),
            androidAppSourcesByModule = mapOf(
                "main" to listOf(app("main"), app("main-release")),
            ),
        )
        assertEquals(
            listOf(ReconcileAction.Invalidate("Forge • main", InvalidateReason.SOURCE_AMBIGUOUS)),
            actions,
        )
    }

    @Test
    fun `invalid 后不自动恢复，不重复标 invalid`() {
        // 源配置又回来了，但配置已经 invalid——不静默重绑，也不重复标。
        val actions = reconciler.reconcile(
            existing = listOf(autoConfig("main", invalid = true)),
            androidAppSourcesByModule = mapOf("main" to listOf(app("main"))),
        )
        assertEquals(emptyList(), actions)
    }

    // ── 手动配置不被覆盖 ──

    @Test
    fun `手动配置永不进入动作列表`() {
        val manual = ForgeConfigFact(
            name = "Forge • main",
            origin = ForgeConfigurationOrigin.MANUAL,
            source = app("main"),
            invalid = false,
        )
        val actions = reconciler.reconcile(
            existing = listOf(manual),
            androidAppSourcesByModule = mapOf("main" to listOf(app("main")), "main-release" to listOf(app("x"))),
        )
        // 手动配置的精确名字不得被任何动作触碰（精确匹配，避免 "Forge • main-release" 前缀误伤）。
        assertTrue(actions.none { (it as? ReconcileAction.Invalidate)?.configName == "Forge • main" })
        assertTrue(actions.none { (it as? ReconcileAction.UpdateSource)?.configName == "Forge • main" })
        assertTrue(actions.none { (it as? ReconcileAction.Create)?.configName == "Forge • main" })
    }

    @Test
    fun `自动配置名被手动配置占用时不创建（不造成 identity 冲突）`() {
        val manual = ForgeConfigFact(
            name = "Forge • main",
            origin = ForgeConfigurationOrigin.MANUAL,
            source = app("main"),
            invalid = false,
        )
        val actions = reconciler.reconcile(
            existing = listOf(manual),
            androidAppSourcesByModule = mapOf("main" to listOf(app("main"))),
        )
        assertTrue(actions.isEmpty(), "名字被手动配置占用时不得创建同名自动配置")
    }

    // ── 源引用刷新 ──

    @Test
    fun `模块仍唯一但源配置改名——只刷新源引用`() {
        val actions = reconciler.reconcile(
            existing = listOf(autoConfig("main", sourceName = "old-name")),
            androidAppSourcesByModule = mapOf("main" to listOf(app("main"))),
        )
        assertEquals(
            listOf(ReconcileAction.UpdateSource("Forge • main", app("main"))),
            actions,
        )
    }
}

class ForgeRunValidationTest {

    private fun options(sourceTypeId: String, sourceName: String, origin: ForgeConfigurationOrigin) =
        ForgeRunOptions(
            origin = origin,
            sourceTypeId = sourceTypeId,
            sourceName = sourceName,
            duplicatePolicy = DuplicatePolicy.REPLACE,
            waitTimeoutSeconds = ForgeRunOptions.DEFAULT_WAIT_TIMEOUT_SECONDS,
            pullArtifacts = true,
            installApk = true,
            launchApp = true,
            autoBootSelectedAvds = true,
            artifactSelector = null,
            installParallelism = ForgeRunOptions.DEFAULT_INSTALL_PARALLELISM,
        )

    private val appRef = SourceConfigRef(SourceConfigKind.ANDROID_APP.typeId, "main")

    @Test
    fun `未绑定源配置被阻断`() {
        val errors = validateForgeRun(
            source = null,
            resolvedSourceKind = null,
            isDebug = false,
            options = options(SourceConfigKind.ANDROID_APP.typeId, "main", ForgeConfigurationOrigin.AUTOMATIC),
        )
        assertTrue(errors.isNotEmpty())
    }

    @Test
    fun `源配置不存在被阻断，同名不同 typeId 不误认为存在`() {
        // 绑定的是 Android App 类型的 main，但 RunManager 里只有 Gradle 类型的 main。
        val errors = validateForgeRun(
            source = appRef,
            resolvedSourceKind = null, // 精确查 (AndroidRunConfigurationType, main) 未命中
            isDebug = false,
            options = options(SourceConfigKind.ANDROID_APP.typeId, "main", ForgeConfigurationOrigin.AUTOMATIC),
        )
        assertTrue(errors.any { it.contains("不存在") })
    }

    @Test
    fun `不支持的源类型被阻断`() {
        val errors = validateForgeRun(
            source = appRef,
            resolvedSourceKind = SourceConfigKind.OTHER,
            isDebug = false,
            options = options(SourceConfigKind.ANDROID_APP.typeId, "main", ForgeConfigurationOrigin.AUTOMATIC),
        )
        assertTrue(errors.any { it.contains("不支持") })
    }

    @Test
    fun `Debug 仅允许 Android App 源`() {
        val gradleRef = SourceConfigRef(SourceConfigKind.GRADLE.typeId, "acme-fix-databinding")
        val errors = validateForgeRun(
            source = gradleRef,
            resolvedSourceKind = SourceConfigKind.GRADLE,
            isDebug = true,
            options = options(SourceConfigKind.GRADLE.typeId, "acme-fix-databinding", ForgeConfigurationOrigin.AUTOMATIC),
        )
        assertTrue(errors.any { it.contains("Debug") })
    }

    @Test
    fun `Android App Debug 必须下载安装启动，关闭任一项都在提交前阻断并给出设置指引`() {
        val defaults = ForgeRunOptions.androidAppDefaults(ForgeConfigurationOrigin.AUTOMATIC, "main")
        fun errors(options: ForgeRunOptions, debug: Boolean = true) =
            validateForgeRun(appRef, SourceConfigKind.ANDROID_APP, debug, options)
        assertEquals(emptyList(), errors(defaults))
        listOf(
            defaults.copy(pullArtifacts = false),
            defaults.copy(installApk = false),
            defaults.copy(launchApp = false),
        ).forEach { invalid ->
            assertTrue(errors(invalid).any { "Debug" in it && "下载、安装并启动" in it && "启用" in it })
        }
        assertEquals(emptyList(), errors(defaults.copy(launchApp = false), debug = false))
    }

    @Test
    fun `主调试设备在构建前选定，多选取消不能自动选择第一台`() {
        val multiple = listOf("phone-A", "phone-B")
        assertEquals(null, selectPrimaryDebugDevice(emptyList()) { error("无设备时不应弹窗") })
        assertEquals("phone-B", selectPrimaryDebugDevice(listOf("phone-B")) { error("单选不应弹窗") })
        assertEquals("phone-B", selectPrimaryDebugDevice(multiple) { 1 })
        assertEquals(null, selectPrimaryDebugDevice(multiple) { -1 })
        assertEquals(null, selectPrimaryDebugDevice(multiple) { 2 })
    }

    @Test
    fun `反证——invalid 即使旧 source 仍可精确解析也必须阻断`() {
        val errors = validateForgeRun(
            source = appRef,
            resolvedSourceKind = SourceConfigKind.ANDROID_APP,
            isDebug = false,
            options = options(SourceConfigKind.ANDROID_APP.typeId, "main", ForgeConfigurationOrigin.AUTOMATIC),
            invalid = true,
            invalidReason = InvalidateReason.SOURCE_AMBIGUOUS,
        )
        val reason = errors.single()
        assertTrue(reason.contains("多个 Android 源配置"), reason)
        assertTrue(reason.contains("旧绑定"), reason)
        assertTrue(reason.contains("避免构建旧目标"), reason)
        assertTrue(reason.contains("删除当前 Forge 自动配置并重新 Sync"), reason)
    }

    @Test
    fun `invalid 缺具体 reason 时仍给出通用且可执行的阻断指引`() {
        val errors = validateForgeRun(
            source = appRef,
            resolvedSourceKind = SourceConfigKind.ANDROID_APP,
            isDebug = false,
            options = options(SourceConfigKind.ANDROID_APP.typeId, "main", ForgeConfigurationOrigin.AUTOMATIC),
            invalid = true,
        )
        val reason = errors.single()
        assertTrue(reason.contains("无法再唯一定位"), reason)
        assertTrue(reason.contains("删除当前 Forge 自动配置并重新 Sync"), reason)
    }

    @Test
    fun `没有可提交 task 时同时说明模型未就绪和配置无任务两类原因`() {
        val reason = forgeMissingGradleTasksReason(emptyList())
        assertTrue(reason.orEmpty().contains("没有可提交的 Gradle 任务"), reason)
        assertTrue(reason.orEmpty().contains("模型可能尚未完成同步"), reason)
        assertTrue(reason.orEmpty().contains("源/Before-Run 配置没有配置任务"), reason)
        assertTrue(reason.orEmpty().contains("配置至少一个 Gradle task"), reason)
        assertTrue(
            forgeMissingGradleTasksReason(listOf(RemoteTask(tasks = emptyList(), args = listOf("--info")))) != null,
            "只有参数没有 task 仍是空构建，不能提交远端 job",
        )
        assertTrue(
            forgeMissingGradleTasksReason(listOf(RemoteTask(tasks = listOf(" "), args = emptyList()))) != null,
            "空白 task 不是可提交任务",
        )
        assertEquals(null, forgeMissingGradleTasksReason(listOf(RemoteTask(listOf(":app:assembleDebug"), emptyList()))))
    }

    @Test
    fun `只有完整成功部署才清理恢复记录`() {
        val clearCalls = java.util.concurrent.atomic.AtomicInteger(0)
        val success = com.hangox.intellij.forge.deploy.OnlineDeploymentOutcome.Installed(
            listOf(
                com.hangox.intellij.forge.deploy.DeviceDeployResult(
                    serial = "s1",
                    install = com.hangox.intellij.forge.model.StepStatus.SUCCEEDED,
                    installErrorCode = null,
                    launch = com.hangox.intellij.forge.model.StepStatus.SKIPPED,
                    launchErrorCode = null,
                ),
            ),
        )
        assertEquals(0, finalizeOnlineDeployment(success) { clearCalls.incrementAndGet() })
        assertEquals(1, clearCalls.get())

        val partial = com.hangox.intellij.forge.deploy.OnlineDeploymentOutcome.Installed(
            listOf(
                com.hangox.intellij.forge.deploy.DeviceDeployResult(
                    serial = "s1",
                    install = com.hangox.intellij.forge.model.StepStatus.FAILED,
                    installErrorCode = "INSTALL_UNKNOWN",
                    launch = com.hangox.intellij.forge.model.StepStatus.SKIPPED,
                    launchErrorCode = null,
                ),
            ),
        )
        assertEquals(1, finalizeOnlineDeployment(partial) { clearCalls.incrementAndGet() })
        assertEquals(0, finalizeOnlineDeployment(com.hangox.intellij.forge.deploy.OnlineDeploymentOutcome.Cancelled) {
            clearCalls.incrementAndGet()
        })
        assertEquals(1, clearCalls.get(), "部分失败与取消都必须保留恢复记录")
    }

    @Test
    fun `合法 Android App Run 通过校验`() {
        val errors = validateForgeRun(
            source = appRef,
            resolvedSourceKind = SourceConfigKind.ANDROID_APP,
            isDebug = false,
            options = options(SourceConfigKind.ANDROID_APP.typeId, "main", ForgeConfigurationOrigin.AUTOMATIC),
        )
        assertEquals(emptyList(), errors)
    }

    @Test
    fun `矛盾组合被阻断（pull=false + install=true）`() {
        val opts = options(SourceConfigKind.ANDROID_APP.typeId, "main", ForgeConfigurationOrigin.AUTOMATIC)
            .copy(pullArtifacts = false, installApk = true)
        val errors = validateForgeRun(
            source = appRef,
            resolvedSourceKind = SourceConfigKind.ANDROID_APP,
            isDebug = false,
            options = opts,
        )
        assertTrue(errors.any { it.contains("矛盾") })
    }

    @Test
    fun `moduleOf 解析自动配置名`() {
        assertEquals("main", ForgeAutoConfigReconciler.moduleOf("Forge • main"))
        assertEquals(null, ForgeAutoConfigReconciler.moduleOf("手动配置"))
        assertFalse(forgeAutoConfigName("main").isEmpty())
    }
}

/**
 * ① 遗留：ForgeRunConfiguration.parseState 的 Gson 缺字段 null 兜底（现抽成纯函数 parseForgeRunState）
 * 此前零单测。Gson 用 Unsafe 绕过 Kotlin 构造器，JSON 缺字段会让非空字段变 null、绕过默认值——
 * 显式校验关键字段，任一 null / 空白 / 非法 JSON 一律回退 fallback。
 */
class ForgeRunStateParseTest {

    private val gson = Gson()

    private val fallback = ForgeRunState(
        options = ForgeRunOptions(
            origin = ForgeConfigurationOrigin.MANUAL,
            sourceTypeId = "",
            sourceName = "",
            duplicatePolicy = DuplicatePolicy.REPLACE,
            waitTimeoutSeconds = ForgeRunOptions.DEFAULT_WAIT_TIMEOUT_SECONDS,
            pullArtifacts = true,
            installApk = true,
            launchApp = true,
            autoBootSelectedAvds = true,
            artifactSelector = null,
            installParallelism = ForgeRunOptions.DEFAULT_INSTALL_PARALLELISM,
        ),
        invalid = false,
    )

    private val validOptions = fallback.options.copy(
        origin = ForgeConfigurationOrigin.AUTOMATIC,
        sourceTypeId = SourceConfigKind.ANDROID_APP.typeId,
        sourceName = "main",
    )

    @Test
    fun `空白 JSON 回退 fallback`() {
        assertEquals(fallback, parseForgeRunState(null, gson, fallback))
        assertEquals(fallback, parseForgeRunState("   ", gson, fallback))
    }

    @Test
    fun `非法 JSON 回退 fallback`() {
        assertEquals(fallback, parseForgeRunState("not-json", gson, fallback))
        assertEquals(fallback, parseForgeRunState("""{"options": }""", gson, fallback))
    }

    @Test
    fun `合法完整 JSON 解析成功且 round-trip 保真`() {
        val state = ForgeRunState(
            options = validOptions,
            invalid = true,
            invalidReason = InvalidateReason.SOURCE_AMBIGUOUS,
        )
        val parsed = parseForgeRunState(gson.toJson(state), gson, fallback)
        assertEquals(state, parsed)
    }

    @Test
    fun `旧 workspace JSON 缺 invalidReason 时保持 invalid 并使用通用原因`() {
        val legacy = ForgeRunState(options = validOptions, invalid = true)
        val parsed = parseForgeRunState(gson.toJson(legacy), gson, fallback)
        assertTrue(parsed.invalid)
        assertEquals(null, parsed.invalidReason)
        val errors = validateForgeRun(
            source = SourceConfigRef(SourceConfigKind.ANDROID_APP.typeId, "main"),
            resolvedSourceKind = SourceConfigKind.ANDROID_APP,
            isDebug = false,
            options = parsed.options,
            invalid = parsed.invalid,
            invalidReason = parsed.invalidReason,
        )
        assertTrue(errors.single().contains("无法再唯一定位"))
    }

    @Test
    fun `反证——缺 sourceTypeId 的 JSON 必须回退，不得 NPE 或拿到 null 字段`() {
        // Gson Unsafe 会把缺的 sourceTypeId 置 null（绕过 Kotlin 非空默认值），
        // 兜底必须回退 fallback，而不是返回一个字段为 null 的 state。
        val missingField = """{"options":{"origin":"AUTOMATIC","sourceName":"main","duplicatePolicy":"REPLACE"},"invalid":false}"""
        assertEquals(fallback, parseForgeRunState(missingField, gson, fallback))
    }

    @Test
    fun `反证——缺 duplicatePolicy 的 JSON 同样回退`() {
        val missingField = """{"options":{"origin":"AUTOMATIC","sourceTypeId":"AndroidRunConfigurationType","sourceName":"main"},"invalid":false}"""
        assertEquals(fallback, parseForgeRunState(missingField, gson, fallback))
    }

    @Test
    fun `options 整体缺失也回退`() {
        assertEquals(fallback, parseForgeRunState("""{"invalid":false}""", gson, fallback))
    }
}
