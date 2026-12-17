package com.hangox.intellij.forge.run

import com.google.gson.Gson
import com.hangox.intellij.forge.context.ForgeConfigurationOrigin
import com.hangox.intellij.forge.context.ForgeRunOptions
import com.hangox.intellij.forge.context.SourceConfigKind

/**
 * T10 纯模型：Forge Run Configuration 的身份、源引用与自动创建 reconcile。
 *
 * 只依赖 context 包的纯类型（ForgeConfigurationOrigin / ForgeRunOptions / SourceConfigKind），
 * 不 import 任何 AS 内部 API——reconciler 和校验可以在普通 JVM 单测里覆盖 04 §1.1 与 UC-04 的
 * 全部验收断言（幂等、新模块补齐、失效 invalid、手动不覆盖、同名不同 typeId 不误绑）。
 */

/** 自动配置名的前缀；自动配置名 = `Forge • <module>`，identity 即 module。 */
const val FORGE_AUTO_CONFIG_PREFIX = "Forge • "

fun forgeAutoConfigName(moduleIdentity: String): String = FORGE_AUTO_CONFIG_PREFIX + moduleIdentity

/**
 * 源配置引用：typeId + name 两者同时匹配才算「同一源配置」——同名但 typeId 不同不得误绑
 * （UC-04 验收断言）。
 */
data class SourceConfigRef(
    val typeId: String,
    val name: String,
)

/** 已存在的 Forge 配置事实（由适配层从 RunManager 归约）。 */
data class ForgeConfigFact(
    val name: String,
    val origin: ForgeConfigurationOrigin,
    val source: SourceConfigRef?,
    val invalid: Boolean,
)

/**
 * reconcile 动作。自动配置只有三种动作：创建 / 刷新源引用 / 标 invalid；手动配置永不出现
 * 在任何动作里（不覆盖、不重命名、不删除）。
 */
sealed interface ReconcileAction {
    /** 为该 module 创建 `Forge • <module>` 自动配置，绑定到唯一源配置。 */
    data class Create(val configName: String, val source: SourceConfigRef) : ReconcileAction

    /** 模块仍唯一可识别，但源配置被改名了——只刷新源引用，不复制会漂移字段。 */
    data class UpdateSource(val configName: String, val source: SourceConfigRef) : ReconcileAction

    /** 源配置删除 / 不再唯一 / 无法定位：保留配置并标 invalid，要求用户重新绑定。 */
    data class Invalidate(val configName: String, val reason: InvalidateReason) : ReconcileAction
}

enum class InvalidateReason {
    /** 模块下没有 Android App 源配置（源配置已删除）。 */
    SOURCE_MISSING,

    /** 模块下有多个 Android App 源配置，无法唯一确定默认源配置。 */
    SOURCE_AMBIGUOUS,
}

/**
 * 纯 reconciler：给定现有 Forge 配置 + 当前 Android App 源配置按 module identity 的分组，
 * 算出要达到稳态需要的动作。
 *
 * 稳态定义（04 §1.1）：
 * - 每个「恰好有一个 Android App 源配置」的模块，存在一个 `Forge • <module>` 自动配置并绑定到
 *   那个唯一源；重复 Sync 不产生副本（幂等）。
 * - 源配置删除 / 模块不再唯一 → 保留配置并标 invalid，不静默重绑；invalid 后不自动恢复
 *   （要求用户重新绑定）。
 * - 手动配置（origin=MANUAL）永不进入动作列表。
 * - 自动配置名被手动配置占用时不创建（不造成 identity 冲突）。
 */
class ForgeAutoConfigReconciler {

    /**
     * @param existing 现有 Forge 配置事实。
     * @param androidAppSourcesByModule module identity → 该模块下所有 Android App 源配置引用。
     *   模块没有源配置时不出现在 map 里（源配置被删的模块靠「自动配置名反推出 module」再查空）。
     */
    fun reconcile(
        existing: List<ForgeConfigFact>,
        androidAppSourcesByModule: Map<String, List<SourceConfigRef>>,
    ): List<ReconcileAction> {
        val actions = mutableListOf<ReconcileAction>()
        val autoConfigs = existing.filter { it.origin == ForgeConfigurationOrigin.AUTOMATIC }

        // ① 逐个自动配置：从名字反推 module identity，核对源引用。
        for (config in autoConfigs) {
            val module = moduleOf(config.name) ?: continue // 名字不是自动配置格式，跳过（不该发生）
            val sources = androidAppSourcesByModule[module]

            when {
                sources.isNullOrEmpty() -> {
                    if (!config.invalid) {
                        actions += ReconcileAction.Invalidate(config.name, InvalidateReason.SOURCE_MISSING)
                    }
                }
                sources.size > 1 -> {
                    if (!config.invalid) {
                        actions += ReconcileAction.Invalidate(config.name, InvalidateReason.SOURCE_AMBIGUOUS)
                    }
                }
                else -> {
                    // 模块唯一可识别：源引用若已漂移（源配置改名）则刷新；invalid 的不自动恢复。
                    val unique = sources.single()
                    if (!config.invalid && config.source != unique) {
                        actions += ReconcileAction.UpdateSource(config.name, unique)
                    }
                }
            }
        }

        // ② 每个唯一可识别模块若无自动配置则创建；名字被任何配置（含手动）占用则不创建。
        val occupiedNames = existing.map { it.name }.toSet()
        for ((module, sources) in androidAppSourcesByModule) {
            if (sources.size != 1) continue
            val name = forgeAutoConfigName(module)
            if (name in occupiedNames) continue
            actions += ReconcileAction.Create(name, sources.single())
        }

        return actions
    }

    companion object {
        /** 从自动配置名反推 module identity；非自动配置格式返回 null。 */
        fun moduleOf(configName: String): String? =
            if (configName.startsWith(FORGE_AUTO_CONFIG_PREFIX)) configName.removePrefix(FORGE_AUTO_CONFIG_PREFIX) else null
    }
}

/** 空任务不能提交远端；文案必须同时覆盖 Sync/model 未就绪和配置本身没有 task。 */
fun forgeMissingGradleTasksReason(orderedTasks: List<com.hangox.intellij.forge.context.RemoteTask>): String? =
    if (orderedTasks.none { remote -> remote.tasks.any(String::isNotBlank) }) {
        "没有可提交的 Gradle 任务：Android/Gradle 模型可能尚未完成同步，或源/Before-Run 配置没有配置任务。" +
            "请完成 Gradle Sync 后重试；若问题仍在，请在源 Run Configuration 中配置至少一个 Gradle task。"
    } else {
        null
    }

/**
 * Run/Debug 提交前校验（纯）。返回错误文案列表；空列表 = 通过。
 *
 * @param source 配置绑定的源引用；自动配置可能因 invalid 而为 null。
 * @param resolvedSourceKind 源配置在 RunManager 里的真实类型（经适配层按 typeId+name 精确查得）；
 *   null = 源配置不存在（同名不同 typeId 不会被误认为存在）。
 * @param isDebug 是否为 Debug 执行。
 */
fun validateForgeRun(
    source: SourceConfigRef?,
    resolvedSourceKind: SourceConfigKind?,
    isDebug: Boolean,
    options: ForgeRunOptions,
    invalid: Boolean = false,
    invalidReason: InvalidateReason? = null,
): List<String> {
    val errors = mutableListOf<String>()

    if (invalid) {
        errors += invalidForgeConfigurationReason(source, invalidReason)
        return errors
    }
    if (source == null) {
        errors += "未绑定源配置"
        return errors
    }
    if (resolvedSourceKind == null) {
        errors += "源配置不存在或已删除：${source.typeId} / ${source.name}，请重新绑定"
        return errors
    }
    if (resolvedSourceKind !in setOf(SourceConfigKind.ANDROID_APP, SourceConfigKind.GRADLE)) {
        errors += "不支持的源配置类型：${source.typeId}"
        return errors
    }
    if (isDebug && resolvedSourceKind != SourceConfigKind.ANDROID_APP) {
        errors += "Debug 仅支持 Android App 源配置（Gradle 配置没有可附加的 debugger）"
    } else if (isDebug && (!options.pullArtifacts || !options.installApk || !options.launchApp)) {
        errors += "Debug 需要下载、安装并启动 APK，请在 Forge 运行配置中启用这三项"
    }
    errors += options.contradictions()
    return errors
}

private fun invalidForgeConfigurationReason(
    source: SourceConfigRef?,
    reason: InvalidateReason?,
): String {
    val oldBinding = source?.let { "（旧绑定：${it.typeId} / ${it.name}）" }.orEmpty()
    val cause = when (reason) {
        InvalidateReason.SOURCE_MISSING -> "原 Android 源配置已不存在"
        InvalidateReason.SOURCE_AMBIGUOUS -> "同一模块出现多个 Android 源配置，无法再唯一定位原目标"
        null -> "Sync 后无法再唯一定位原 Android 源配置"
    }
    return "Forge 自动配置已失效：$cause$oldBinding。为避免构建旧目标，本次已阻断。" +
        "请先恢复缺失源或消除同模块的重复 Android 配置，然后删除当前 Forge 自动配置并重新 Sync，" +
        "让插件按当前唯一源重新创建。"
}

/**
 * Forge Run Configuration 的可持久化状态（纯；原嵌套在 ForgeRunConfiguration 里，抽出来供 JVM 单测）。
 */
data class ForgeRunState(
    val options: ForgeRunOptions,
    val invalid: Boolean,
    /** null 兼容旧 workspace JSON；新 Invalidate 动作会持久化具体原因供用户得到可执行指引。 */
    val invalidReason: InvalidateReason? = null,
)

/**
 * 纯函数：把 options bean 里的 JSON 反序列化成 [ForgeRunState]，带 Gson 缺字段 null 兜底。
 *
 * ⚠️ Gson 反序列化 Kotlin data class 用 Unsafe 绕过构造器——JSON 缺字段会让非空字段
 * （origin/sourceTypeId/sourceName/duplicatePolicy）变成 null、绕过 Kotlin 默认值。这里显式校验
 * 关键字段，任一为 null / 空白 JSON / 非法 JSON 一律返回 [fallback]，避免后续 NPE 崩配置面板。
 *
 * ① 落点：此前这套兜底零单测（ForgeRunConfiguration.parseState 私有、依赖 RunManager），现抽成纯
 * 函数可 JVM 单测。
 */
fun parseForgeRunState(json: String?, gson: Gson, fallback: ForgeRunState): ForgeRunState {
    if (json.isNullOrBlank()) return fallback
    val root = runCatching { com.google.gson.JsonParser.parseString(json) }.getOrNull() ?: return fallback
    if (!root.isJsonObject) return fallback
    val optionsNode = root.asJsonObject.get("options")?.takeIf { it.isJsonObject }?.asJsonObject ?: return fallback

    // ⚠️ Gson 反序列化 Kotlin data class 用 Unsafe 绕过构造器，JSON 缺字段会让非空字段变 null、
    // 绕过默认值。在映射前先按 JSON 层校验关键字段「存在且为基本类型」，任一缺失一律回退
    // fallback——避免映射出一个字段为 null 的 state 导致后续 NPE 崩配置面板。
    for (key in listOf("sourceTypeId", "sourceName", "origin", "duplicatePolicy")) {
        val value = optionsNode.get(key)
        if (value == null || value.isJsonNull || !value.isJsonPrimitive) return fallback
    }

    return runCatching { gson.fromJson(json, ForgeRunState::class.java) }.getOrNull() ?: fallback
}
