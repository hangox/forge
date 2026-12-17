package com.hangox.intellij.forge.context

import com.android.tools.idea.gradle.project.model.GradleAndroidModel
import com.android.tools.idea.gradle.project.model.gradleModuleModel
import com.android.tools.idea.gradle.run.MakeBeforeRunTask
import com.android.tools.idea.run.AndroidRunConfiguration
import com.android.tools.idea.run.ApkInfo
import com.android.tools.idea.run.ApkProvider
import com.android.tools.idea.run.activity.launch.ActivityLaunchOptionState
import com.android.tools.manifest.parser.ManifestInfo
import com.hangox.intellij.forge.deploy.OnlineLaunch
import com.hangox.intellij.forge.deploy.OnlineLaunchResolution
import java.io.File
import java.nio.file.Path
import java.util.concurrent.ConcurrentHashMap
import java.util.zip.ZipFile
import com.intellij.execution.BeforeRunTask
import com.intellij.execution.ExecutionException
import com.intellij.execution.RunnerAndConfigurationSettings
import com.intellij.execution.configurations.RunConfiguration
import com.intellij.execution.impl.RunConfigurationBeforeRunProvider
import com.intellij.openapi.externalSystem.service.execution.ExternalSystemBeforeRunTask
import com.intellij.openapi.externalSystem.service.execution.ExternalSystemRunConfiguration
import com.intellij.openapi.module.Module
import com.intellij.openapi.project.Project

/**
 * AS 261 适配层（ADR-01）：Android 内部 API 的唯一收口点。
 *
 * 职责是把真实的 [RunConfiguration] / [BeforeRunTask] / [GradleAndroidModel] 归约成
 * [BeforeRunModel] 里的纯类型，供纯解析器（[BeforeRunTaskResolver]）消费。纯解析器与命令
 * 规划器都不 import 任何 `com.android.*` / `com.intellij.*` 类型；这个类是本模块唯一可以
 * 引用它们的边界，运行时正确性由 T10/T17 的 Platform Test 与 sandbox 验证。
 */
internal const val FORGE_SINGLE_APK_APPLICATION_ID = "com.hangox.intellij.forge.singleapk"

internal fun apkLocatorApplicationId(providerPackageName: String?): String =
    providerPackageName?.takeIf(String::isNotBlank) ?: FORGE_SINGLE_APK_APPLICATION_ID

internal fun readApkManifest(apkPath: String): ManifestInfo = ZipFile(File(apkPath)).use { apk ->
    val manifest = apk.getEntry("AndroidManifest.xml")
        ?: error("APK 缺少 AndroidManifest.xml：$apkPath")
    apk.getInputStream(manifest).use(ManifestInfo::parseBinaryFromStream)
}

internal fun readApkApplicationId(apkPath: String): String =
    readApkManifest(apkPath).applicationId?.takeIf(String::isNotBlank)
        ?: error("APK manifest 缺少 applicationId：$apkPath")

internal fun androidComponentName(applicationId: String, activityFqcn: String): String {
    require(applicationId.isNotBlank()) { "applicationId 不能为空" }
    require(activityFqcn.isNotBlank() && '/' !in activityFqcn) {
        "Activity 必须是未带 component 分隔符的 FQCN：$activityFqcn"
    }
    return "$applicationId/$activityFqcn"
}

class AndroidStudio261Adapter(private val project: Project) {

    data class ResolvedSource(
        val facts: SourceConfigFacts,
        val apkSelector: String?,
        val expectedApp: String?,
        val useLocalDebugIdentity: Boolean,
    )

    /** 顶层源按绑定的类型和名称精确解析，避免同名 Gradle 配置覆盖 Android App 的构建任务。 */
    fun lookupSource(
        source: com.hangox.intellij.forge.run.SourceConfigRef,
        options: ForgeRunOptions,
        projectRoot: Path,
    ): ResolvedSource? {
        val settings = com.intellij.execution.RunManager.getInstance(project)
            .findConfigurationByTypeAndName(source.typeId, source.name)
            ?: return null
        val build = GradleConfigurationResolver().resolveGradleTasks(
            settings.configuration, projectRoot.takeIf { options.shouldInferApkSelector() },
        )
        return ResolvedSource(
            toSourceConfigFacts(settings, build), build.apkSelector, build.expectedApp, build.useLocalDebugIdentity,
        )
    }

    /** 按名取源配置事实（RunAnotherConfig 的引用解析入口，喂给 [BeforeRunTaskResolver.lookup]）。 */
    fun lookupConfig(name: String): SourceConfigFacts? =
        com.intellij.execution.RunManager.getInstance(project)
            .findConfigurationByName(name)
            ?.let { toSourceConfigFacts(it, GradleConfigurationResolver().resolveGradleTasks(it.configuration)) }

    /**
     * 只接受 Android App 的 Default / Specific launch；不支持的 mode 必须带原因返回，不能压成 null
     * 后与「用户不要求部署」共用空 plan 并真空 SUCCEEDED。
     *
     * 这里自建 [ApkProvider]，只返回远程拉回的单 APK，再交给 Android Studio 的
     * [ActivityLaunchOptionState.getQualifiedActivityName]。javap 已确认 Default locator 的 applicationId
     * 只用于过滤 ApkInfo；过滤后直接解析 APK 内 AndroidManifest.xml。因此 Gradle provider 为 null 时，
     * locator 与唯一 ApkInfo 使用同一个合成 ID 即可，不能把 provider 缺失当成静默跳过部署的 gate。
     */
    fun resolveOnlineLaunch(
        source: com.hangox.intellij.forge.run.SourceConfigRef,
        launchApp: Boolean,
    ): OnlineLaunchResolution {
        if (!launchApp) return OnlineLaunchResolution.Ready(OnlineLaunch.Skip)
        val configuration = com.intellij.execution.RunManager.getInstance(project)
            .findConfigurationByTypeAndName(source.typeId, source.name)
            ?.configuration as? AndroidRunConfiguration
            ?: return OnlineLaunchResolution.Unsupported(
                "找不到绑定的 Android Run Configuration：${source.typeId} / ${source.name}",
            )
        val mode = configuration.MODE
        if (mode != AndroidRunConfiguration.LAUNCH_DEFAULT_ACTIVITY &&
            mode != AndroidRunConfiguration.LAUNCH_SPECIFIC_ACTIVITY
        ) {
            return OnlineLaunchResolution.Unsupported(
                "源配置启动模式 $mode 暂不支持在线部署；请改用 Default Activity 或 Specific Activity",
            )
        }
        val rawState = configuration.getLaunchOptionState(mode)
        val state = rawState as? ActivityLaunchOptionState
            ?: return OnlineLaunchResolution.Unsupported(
                "Android Studio 启动状态类型不兼容：${rawState?.javaClass?.name ?: "null"}",
            )
        val locatorApplicationId = apkLocatorApplicationId(configuration.applicationIdProvider?.packageName)
        val realApplicationIds = ConcurrentHashMap<String, String>()
        return OnlineLaunchResolution.Ready(
            OnlineLaunch.ResolveComponent { device, apkPath ->
                // sentinel/Gradle appId 只作 locator 内部 join key，绝不能进入 am start 等系统字符串。
                val apkProvider = ApkProvider { listOf(ApkInfo(File(apkPath), locatorApplicationId)) }
                val activityFqcn = state.getQualifiedActivityName(device, apkProvider, locatorApplicationId)
                val realApplicationId = realApplicationIds.computeIfAbsent(apkPath, ::readApkApplicationId)
                androidComponentName(realApplicationId, activityFqcn)
            },
        )
    }

    /** 把真实 Run Configuration 归约成纯事实。 */
    private fun toSourceConfigFacts(
        settings: RunnerAndConfigurationSettings,
        build: GradleConfigurationResolver.Build,
    ): SourceConfigFacts {
        val configuration = settings.configuration
        return SourceConfigFacts(
            name = settings.name,
            typeId = configuration.type.id,
            gradleTasks = build.tasks,
            gradleArgs = build.args,
            beforeRunSteps = configuration.beforeRunTasks
                .asSequence()
                .filter { it.isEnabled }
                .map(::toBeforeRunStep)
                .toList(),
        )
    }

    /** 真实 [BeforeRunTask] → 纯 [BeforeRunStep]，按具体类型归约（比 ProviderId 字符串更稳）。 */
    fun toBeforeRunStep(task: BeforeRunTask<*>): BeforeRunStep = when (task) {
        is MakeBeforeRunTask -> BeforeRunStep.AndroidGradleBuild(providerId = task.providerId.toString())
        is ExternalSystemBeforeRunTask -> {
            val settings = task.taskExecutionSettings
            BeforeRunStep.ExternalSystem(
                providerId = task.providerId.toString(),
                taskNames = settings.taskNames,
                scriptParameters = settings.scriptParameters ?: "",
            )
        }
        is RunConfigurationBeforeRunProvider.RunConfigurableBeforeRunTask -> {
            val referenced = task.settings?.name
            if (referenced != null) {
                BeforeRunStep.RunAnotherConfig(providerId = task.providerId.toString(), configName = referenced)
            } else {
                BeforeRunStep.Unsupported(
                    providerId = task.providerId.toString(),
                    description = "运行另一个配置（无法定位被引用配置）",
                )
            }
        }
        else -> BeforeRunStep.Unsupported(
            providerId = task.providerId.toString(),
            description = task.javaClass.simpleName,
        )
    }
}

/**
 * Gradle task / 参数 / debuggable 解析（11-实施任务清单 §1.2）。
 *
 * - Android App 配置：assemble 任务名由模块 gradle 路径 + 选中变体名推导（[GradleTaskNames]）。
 * - Gradle 配置：直接读 `ExternalSystemTaskExecutionSettings` 的 taskNames + scriptParameters。
 */
class GradleConfigurationResolver {
    data class Build(
        val tasks: List<String> = emptyList(),
        val args: List<String> = emptyList(),
        val apkSelector: String? = null,
        val expectedApp: String? = null,
        val useLocalDebugIdentity: Boolean = false,
    )

    /** 源配置自身的远程任务：Android App → 单个 assemble；Gradle → 其 task 列表 + 参数。 */
    fun resolveGradleTasks(configuration: RunConfiguration, inferApkUnder: Path? = null): Build =
        when (configuration) {
            is AndroidRunConfiguration -> resolveAndroidAppTasks(configuration, inferApkUnder)
            is ExternalSystemRunConfiguration -> {
                val settings = configuration.settings
                val args = splitScriptParameters(settings.scriptParameters ?: "")
                Build(settings.taskNames, args)
            }
            else -> Build()
        }

    private fun resolveAndroidAppTasks(configuration: AndroidRunConfiguration, inferApkUnder: Path?): Build {
        val module = configuration.modules.firstOrNull() ?: return Build()
        val model = GradleAndroidModel.get(module) ?: return Build()
        val variant = model.selectedVariant
        // IDE 模块名可能含工程名或 source set 后缀，不能用它拼接 Gradle 任务。
        val gradlePath = module.gradleModuleModel?.gradlePath
            ?.takeIf { it.startsWith(":") }
            ?: com.intellij.openapi.externalSystem.util.ExternalSystemApiUtil.getExternalProjectId(module)
            ?.takeIf { it.startsWith(":") }
            ?: return Build()
        // 同一份变体快照派生任务和产物，切换变体后不会沿用上轮的产物路径。
        val apkSelector = inferApkUnder?.let { root ->
            try {
                GradleTaskNames.apkSelector(
                    projectRoot = root,
                    buildFolder = model.androidProject.buildFolder.toPath(),
                    productFlavors = variant.productFlavors,
                    buildType = variant.buildType,
                    outputListing = variant.mainArtifact.buildInformation?.assembleTaskOutputListingFile,
                )
            } catch (error: IllegalArgumentException) {
                throw ExecutionException("无法定位 $gradlePath 的 APK：${error.message}", error)
            }
        }
        return Build(
            listOf(GradleTaskNames.assembleTask(gradlePath, variant.name)),
            apkSelector = apkSelector,
            expectedApp = if (apkSelector == null) null else model.selectedBasicVariant.applicationId?.takeIf(String::isNotBlank),
            useLocalDebugIdentity = apkSelector != null && usesSdkDebugStore(model),
        )
    }

    /** 只比较 SDK 默认目录和模型路径，不读取用户的密钥。项目显式指定的签名始终保留。 */
    private fun usesSdkDebugStore(model: GradleAndroidModel): Boolean {
        val basic = model.selectedBasicVariant
        // AS 261 的 IdeSigningConfig 尚无 isSigningReady，两版均提供当前产物的签名事实。
        val artifact = model.selectedVariant.mainArtifact
        if (model.getBuildType(basic)?.buildType?.isDebuggable != true ||
            !artifact.isSigned || artifact.signingConfigName != "debug"
        ) return false
        val signing = model.androidProject.signingConfigs.singleOrNull { it.name == "debug" } ?: return false
        if (!signing.keyAlias.equals("AndroidDebugKey", ignoreCase = true)) return false
        val store = signing.storeFile ?: return false
        val sdkDefault = com.android.ide.common.signing.KeystoreHelper.defaultDebugKeystoreLocation(
            com.android.prefs.AndroidLocationsSingleton,
        )
        return store.normalize() == sdkDefault.normalize()
    }

    /** 选中变体是否 debuggable（Debug 硬门禁的前置事实；Sync 未就绪返回 null）。 */
    fun isDebuggable(module: Module): Boolean? {
        val model = GradleAndroidModel.get(module) ?: return null
        val variant = model.selectedBasicVariant ?: return null
        val buildType = model.getBuildType(variant)?.buildType ?: return null
        return buildType.isDebuggable
    }
}
