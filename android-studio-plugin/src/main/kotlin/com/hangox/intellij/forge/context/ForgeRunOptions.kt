package com.hangox.intellij.forge.context

/**
 * Forge Run Configuration 的行为选项（04-Run配置与上下文解析.md §一）。
 *
 * 纯数据类：不依赖 IntelliJ / AS 内部 API，命令规划器（ForgeCommandPlanner）和 T10 的
 * Run Configuration 持久化都消费它。`sourceTypeId` / `sourceName` 是被绑定的源 Run
 * Configuration 的身份（如 `AndroidRunConfigurationType` / `main`），不保存会漂移的副本
 * ——用户改源配置后，下次执行实时读取新值。
 */
enum class ForgeConfigurationOrigin {
    /** 每次 Gradle Sync 后自动创建的 `Forge • <module>`。 */
    AUTOMATIC,

    /** 用户在 Run/Debug Configurations 中手动创建。 */
    MANUAL,
}

/** 对同工程正在进行的构建的策略：`REPLACE` 传 `--replace`，`QUEUE` 用 CLI 默认（等待前序构建）。 */
enum class DuplicatePolicy {
    QUEUE,
    REPLACE,
}

data class ForgeRunOptions(
    val origin: ForgeConfigurationOrigin,
    /** 源 Run Configuration 的 type id（`AndroidRunConfigurationType` / `GradleRunConfigurationType`）。 */
    val sourceTypeId: String,
    /** 源 Run Configuration 的名称（如 `main`）。 */
    val sourceName: String,
    val duplicatePolicy: DuplicatePolicy,
    /** 排队等待前序构建的秒数上限；0 = 无限等待（不传 `--wait-timeout`）。 */
    val waitTimeoutSeconds: Int,
    val pullArtifacts: Boolean,
    val installApk: Boolean,
    val launchApp: Boolean,
    val autoBootSelectedAvds: Boolean,
    /** 产物 glob；空表示用工程 `[run].artifacts` 配置。 */
    val artifactSelector: String?,
    /** 安装并发上限（06-多设备与AVD.md §7：有界并发，默认 3）。 */
    val installParallelism: Int,
) {
    /**
     * 矛盾组合清单（04 §一：「不允许 `pull=false + install=true` 等矛盾组合」）。
     * 为空即合法；非空时提交前阻断，不能静默纠正。
     */
    fun contradictions(): List<String> {
        val out = mutableListOf<String>()
        if (!pullArtifacts && installApk) {
            out += "pull=false 与 install=true 矛盾：产物都没有下载，无法安装"
        }
        if (installParallelism < 1) {
            out += "installParallelism 必须 ≥ 1，实际为 $installParallelism"
        }
        return out
    }

    companion object {
        /** 默认排队等待上限：20 分钟 = 1200 秒（04 §1.1）。 */
        const val DEFAULT_WAIT_TIMEOUT_SECONDS = 1200

        /** 默认安装并发（06-多设备与AVD.md §7）。 */
        const val DEFAULT_INSTALL_PARALLELISM = 3

        /**
         * Android App 源配置默认行为（04 §一表）：pull、安装、启动、自动启动 AVD；重复运行 replace。
         */
        fun androidAppDefaults(
            origin: ForgeConfigurationOrigin,
            sourceName: String,
        ) = ForgeRunOptions(
            origin = origin,
            sourceTypeId = SourceConfigKind.ANDROID_APP.typeId,
            sourceName = sourceName,
            duplicatePolicy = DuplicatePolicy.REPLACE,
            waitTimeoutSeconds = DEFAULT_WAIT_TIMEOUT_SECONDS,
            pullArtifacts = true,
            installApk = true,
            launchApp = true,
            autoBootSelectedAvds = true,
            artifactSelector = null,
            installParallelism = DEFAULT_INSTALL_PARALLELISM,
        )

        /**
         * Gradle 源配置默认行为（04 §一表）：pull；不安装、不启动；重复运行 queue。
         */
        fun gradleDefaults(
            origin: ForgeConfigurationOrigin,
            sourceName: String,
        ) = ForgeRunOptions(
            origin = origin,
            sourceTypeId = SourceConfigKind.GRADLE.typeId,
            sourceName = sourceName,
            duplicatePolicy = DuplicatePolicy.QUEUE,
            waitTimeoutSeconds = DEFAULT_WAIT_TIMEOUT_SECONDS,
            pullArtifacts = true,
            installApk = false,
            launchApp = false,
            autoBootSelectedAvds = false,
            artifactSelector = null,
            installParallelism = DEFAULT_INSTALL_PARALLELISM,
        )
    }
}

/**
 * 源 Run Configuration 的类别。`typeId` 是 IntelliJ `ConfigurationType.id` 的字符串
 * （AS 261 实测值，见 ForgePhase0Probe 的同类常量）。
 */
enum class SourceConfigKind(val typeId: String) {
    ANDROID_APP("AndroidRunConfigurationType"),
    GRADLE("GradleRunConfigurationType"),
    OTHER(""),
    ;

    companion object {
        fun fromTypeId(typeId: String): SourceConfigKind =
            entries.firstOrNull { it.typeId == typeId } ?: OTHER
    }
}
