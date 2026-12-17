package com.hangox.intellij.forge.context

import java.nio.file.Path

/**
 * 从 Gradle 变体名/模块路径推导远程 gradle 任务名（纯函数，可单测）。
 *
 * 约定与 04 篇「真实样本」一致：模块 `main` + 变体 `commonDebug` → `:main:assembleCommonDebug`；
 * 变体名首字母大写后拼在 `assemble` 后面是 AGP 的任务命名规则。
 */
object GradleTaskNames {
    /**
     * @param gradlePath 模块的 Gradle 路径（`:` / `:main` / `:feature:foo`）。
     * @param variantName 选中变体名（`commonDebug` / `debug`），来自 `GradleAndroidModel.getSelectedVariantName()`。
     */
    fun assembleTask(gradlePath: String, variantName: String): String =
        "${gradlePath.removeSuffix(":")}:assemble${variantName.replaceFirstChar { it.uppercase() }}"

    /**
     * AGP 的 APK 目录来自模块实际的 buildFolder，不由 Gradle 路径猜测 projectDir。
     * IDE 模型可能只提供 intermediates 里的 redirect.txt，远端普通 assemble 不带 IDE 的设备参数，
     * 此时遵循 AGP VariantPathHelper 的规则：多维 flavor 合成一个驼峰目录，再追加 buildType。
     * 不读开发机旧的重定向文件，也不假定 APK 文件名与模块同名。
     */
    fun apkSelector(
        projectRoot: Path,
        buildFolder: Path,
        productFlavors: List<String>,
        buildType: String?,
        outputListing: String?,
    ): String {
        val root = projectRoot.toAbsolutePath().normalize()
        val build = buildFolder.normalize()
        require(build.isAbsolute && build.startsWith(root)) { "模块构建目录不在 Forge 工程内：$build" }
        val listedDirectory = outputListing?.takeIf { it.isNotBlank() }
            ?.let { Path.of(it).normalize() }
            ?.takeIf { it.fileName.toString() in setOf("output-metadata.json", "output.json") }
            ?.parent
            ?.takeIf { it.startsWith(build) && it != build && !it.startsWith(build.resolve("intermediates")) }
        val directory = listedDirectory ?: run {
            require(!buildType.isNullOrBlank()) { "缺少当前变体的构建类型，请重新同步 Gradle" }
            for (segment in productFlavors + buildType) {
                require(segment.isNotBlank() && segment !in setOf(".", "..") && '/' !in segment && '\\' !in segment) {
                    "无法识别的变体目录：$segment"
                }
            }
            val flavor = productFlavors.foldIndexed("") { index, result, name ->
                result + if (index == 0) name else name.replaceFirstChar { it.uppercase() }
            }
            build.resolve("outputs/apk").resolve(flavor).resolve(buildType)
        }
        val relative = root.relativize(directory).joinToString("/")
        require(relative.none { it in "*?[]{}\\" }) { "APK 目录含有通配字符，无法精确定位：$relative" }
        return "$relative/*.apk"
    }
}

/** 只有部署 Android App 且未指定产物时才覆盖 [run].artifacts。下载和 Gradle-only 保持原有规则。 */
internal fun ForgeRunOptions.shouldInferApkSelector(): Boolean =
    sourceTypeId == SourceConfigKind.ANDROID_APP.typeId && installApk && artifactSelector.isNullOrBlank()
