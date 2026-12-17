import java.util.jar.JarInputStream
import java.util.zip.ZipFile
import org.gradle.api.GradleException
import org.jetbrains.intellij.platform.gradle.IntelliJPlatformType
import org.jetbrains.intellij.platform.gradle.TestFrameworkType

plugins {
    kotlin("jvm") version "2.4.0"
    id("org.jetbrains.intellij.platform") version "2.20.1"
}

group = "com.hangox.intellij"
// 正式版使用语义化版本，发布到私有仓库 stable 通道，见 docs/as-plugin/13-私有插件仓库发布.md。
version = "1.0.0"

val androidStudio261Version = "2026.1.4.6"
// verifyPlugin 的"低端"目标：AS 253（=2025.3），since-build 降到 253 时 reviewer 用真机 javap/jadx
// 验的就是这个版本号（AI-253.29346.138...）；本机 Gradle 缓存已有该 dmg（上一轮 as25x-compat
// worktree 编译时拉过），这里复用同一坐标不会触发重新下载 IDE 本体，只会额外拉 Verifier CLI 工具。
val androidStudio253VerifierVersion = "2025.3.1.7"
val robotServerVersion = "0.11.23"
val mcpSteroidZip = providers.gradleProperty("mcpSteroidZip").map(::file)
val robotServerPort = providers.gradleProperty("robotServerPort").orElse("8580")
val e2eRunId = providers.systemProperty("forge.e2e.runId")
val e2eOutputDir = providers.systemProperty("forge.e2e.outputDir")

repositories {
    mavenCentral()
    google {
        content { includeModule("com.android.tools.build", "apksig") }
    }
    intellijPlatform {
        defaultRepositories()
    }
}

dependencies {
    intellijPlatform {
        // CI 固定编译基线，开发时可直接用待验版本的本机 Android Studio。
        val localStudio = providers.gradleProperty("androidStudioPath").orNull
        if (localStudio == null) androidStudio(androidStudio261Version) else local(localStudio)
        // 编译期需要访问 AS Android 插件内部 API（GradleAndroidModel、DeviceProvisionerAndroidDevice、
        // AndroidDebuggerInfoProvider 等，都位于 plugins/android/lib）。这些内部 API 收口到
        // AndroidStudio261Adapter 适配层，业务代码不直接依赖（ADR-01）。
        bundledPlugin("org.jetbrains.android")
        testFramework(TestFrameworkType.Platform)
        // IntelliJ Plugin Verifier CLI 工具本体，供下面 pluginVerification { ides { ... } } 配置的
        // verifyPlugin 任务使用。与 androidStudio(...) 走的是完全不同的 configuration
        // （INTELLIJ_PLUGIN_VERIFIER_IDES_DEPENDENCY），不影响主编译 SDK，也不影响 runIde 沙箱版本。
        pluginVerifier()
    }

    testImplementation(kotlin("test"))
    // AS 262 的 BasePlatformTestCase 仍继承 JUnit 3 TestCase，SDK 不再传递提供它。
    testImplementation("junit:junit:4.13.2")
    implementation("com.android.tools.build:apksig:8.5.2")

    // forge CLI machine-mode NDJSON 的反序列化库（T8）。IntelliJ 平台自带 Gson（lib/gson-*.jar），
    // 插件运行时直接用平台的、不打进插件 JAR——所以主源集用 compileOnly，避免打包进 plugin.zip 后
    // 与平台类加载器里的同名 Gson 冲突；测试需要显式依赖才能在普通 JVM 单测里反序列化。2.10.1 已在
    // 本地 gradle 缓存（jar+pom+sources 齐全），离线可解析。
    compileOnly("com.google.code.gson:gson:2.10.1")
    testImplementation("com.google.code.gson:gson:2.10.1")

    // 单事件 NDJSON 必须以 ide-protocol/schema 的真相源 fail-closed 校验，不能让 Gson Unsafe 绕过 Kotlin
    // data class 构造器后把缺字段/非法 enum 静默塞成 null/默认值。该库和 Jackson 依赖会随插件打包；其与
    // AS 261 平台自带 Jackson 的类加载兼容性仍须真实 IDE 验证，不能由 JVM test 代替。
    implementation("com.networknt:json-schema-validator:1.5.4") {
        // schema 全为 JSON；不带 YAML parser，减少 398KB 和一个不必要的类加载冲突面。
        exclude(group = "com.fasterxml.jackson.dataformat", module = "jackson-dataformat-yaml")
        exclude(group = "org.yaml", module = "snakeyaml")
        // 使用宿主同一份日志接口，否则 AS 自带的 JULServiceProvider 会因类加载器不同而无法加载。
        exclude(group = "org.slf4j", module = "slf4j-api")
    }
}

// schema 是 Kotlin parser 的运行时真相源，却位于插件工程外。复制进 generated resources，确保 ZIP 与
// ide-protocol 同步发布；新增事件无需在 parser 里再维护一份 schema 选择白名单。
val generatedIdeProtocolResources = layout.buildDirectory.dir("generated/ide-protocol-resources")
val copyIdeProtocolSchemas = tasks.register<org.gradle.api.tasks.Copy>("copyIdeProtocolSchemas") {
    from(layout.projectDirectory.dir("../ide-protocol/schema"))
    include("*.json")
    into(generatedIdeProtocolResources.map { it.dir("ide-protocol/schema") })
}
sourceSets.named("main") {
    resources.srcDir(generatedIdeProtocolResources)
}
tasks.named("processResources") {
    dependsOn(copyIdeProtocolSchemas)
}

// JVM 测试能读到 generated resources 仍不足以证明发布 ZIP 有它们；这个包级守卫直接检查 plugin JAR。
val verifyIdeProtocolSchemasInPluginZip = tasks.register("verifyIdeProtocolSchemasInPluginZip") {
    dependsOn(tasks.named("buildPlugin"))
    doLast {
        val archive = layout.buildDirectory.file("distributions/forge-android-studio-plugin-$version.zip").get().asFile
        require(archive.isFile) { "buildPlugin 未产生 ZIP：${archive.path}" }
        ZipFile(archive).use { zip ->
            val pluginJar = zip.entries().asSequence().firstOrNull {
                it.name.endsWith("/lib/forge-android-studio-plugin-$version.jar")
            } ?: error("ZIP 缺少插件主 JAR")
            JarInputStream(zip.getInputStream(pluginJar)).use { jar ->
                val entries = generateSequence { jar.nextJarEntry?.name }.toSet()
                require("ide-protocol/schema/ideEvent.json" in entries) {
                    "插件主 JAR 缺少 ideEvent.json；运行时不得降级跳过 schema 校验"
                }
            }
        }
    }
}
tasks.named("check") {
    dependsOn(verifyIdeProtocolSchemasInPluginZip)
}

kotlin {
    jvmToolchain(21)
}

intellijPlatform {
    // 当前骨架没有 Settings 页；禁用无产出的 IDE 启动任务，避免要求本机 Android SDK。
    buildSearchableOptions = false

    pluginConfiguration {
        ideaVersion {
            // 253、261 保留原有兼容窗口，新版设备选择与调试接线在 262 上验收。
            sinceBuild = "253"
            untilBuild = "262.*"
        }
        // 插件检查器要求首段以至少 40 个拉丁字符开头。
        description = """
            Forge Remote Build offloads Gradle builds from Android Studio to a remote
            runner, then installs and launches the resulting APK on your connected devices.

            <p>在已接入 Forge 的工程中保留原生 Android App 配置，选好在线设备，直接点击 Run 或 Debug。
            插件按当前变体远程构建、安装并启动应用。Debug 会在主设备上附加 Java 调试器。
            可在 Forge → Settings 中切回本地构建。</p>
            <p>SDK 默认调试签名的应用使用工程专属的本地调试签名安装副本，避免更换构建机后无法覆盖安装。
            原始下载文件和项目自定义签名保持不变。</p>
            <p>需要已接入 Forge 的工程、支持 IDE 协议 v2 的 CLI 和一个可独立安装的 APK。
            支持默认或指定 Activity。Debug 需要可调试变体，暂不支持 Native、Hybrid 和离线模拟器自动启动。</p>
            <p>适用 Android Studio 253.* – 262.*，依赖内置 Android 插件。实机验收环境为 262。</p>
        """.trimIndent()
    }

    // verifyPlugin：IntelliJ Plugin Verifier 对 253/261 两端做静态字节码兼容性扫描。
    // 手动/CI 触发（`./gradlew verifyPlugin`），故意不接进 check/test，避免拖慢日常开发循环。
    //
    // ⚠️ 读结果先看 "Scheduled verifications (N)" 这一行，不要只看有没有 compatibility problem：
    //    N=0 表示插件自身结构校验（plugin.xml/description 等）就先失败了，根本没进入兼容性扫描——
    //    这种情况下输出里"没有 compatibility problem"不代表通过，是工具压根没检查那个维度。
    //    本仓库第一次接这个任务时就在这条上摔过一次：首次跑 N=0（两条与 AS 版本无关的结构性
    //    问题——插件 ID 含 "intellij"、description 不以 40+ 个 Latin 字符开头），若不注意这一行，
    //    很容易把"零信号"误报成"通过"。
    //
    // 🔴 关键盲区（写在这里而不是只写在文档里，避免下一个人看到 verifyPlugin 全绿就以为兼容性已经
    // 被自动化完全保证了）：Verifier 只做静态字节码扫描，**看不见反射链**。
    // ForgeDeviceTargetResolver 对 `com.android.tools.idea.run.deployment.selector.*` 的反射调用
    // （Class.forName / getMethod / invoke）在字节码里就是普通的 java.lang.reflect.* 调用，Verifier
    // 无法知道背后实际访问的是哪个 AS 内部类/方法——**253 上就算那些反射目标类真的不存在，
    // Verifier 也只会报"兼容"，不会报错**。这次两条证据线覆盖的是两个不重叠的面：
    //   - Verifier 覆盖：本插件里静态字节码引用的 AS API（ManifestInfo / ActivityLaunchOptionState /
    //     ApkProvider / AndroidRunConfiguration / ddmlib 等，见 AndroidStudio261Adapter.kt 的 import）
    //   - reviewer 手工 javap/jadx 覆盖：反射链的 12 个 descriptor（DevicesSelectedService 等，见
    //     13-私有插件仓库发布.md「since-build="253" 的验证边界」一节）
    // 两者合起来才是这次 253 兼容性判断的完整证据，任何一个单独绿都不能代表"253 兼容"。
    pluginVerification {
        ides {
            create(IntelliJPlatformType.AndroidStudio, androidStudio253VerifierVersion) // = AS 253，本次要看的目标
            create(IntelliJPlatformType.AndroidStudio, androidStudio261Version) // = AS 261，真机端到端过的基线，预期全绿
        }
        // TemplateWordInPluginId：插件 ID `com.hangox.intellij.forge` 含 "intellij" 一词，是 2024-03-26
        // 起对新提交 JetBrains Marketplace 插件的命名规则。本插件只发私有仓库（plugins.example.com），
        // 从不提交 Marketplace，且插件 ID 是横跨所有已装用户/发布记录的主键，不能因为一条 lint 就改名——
        // 这正是 `-mute` 参数设计要覆盖的场景（错误信息里官方原话即建议这么做）。只 mute 这一条，不影响
        // 任何真正的字节码兼容性判定。
        freeArgs.add("-mute")
        freeArgs.add("TemplateWordInPluginId")
    }
}

fun org.gradle.api.tasks.JavaExec.forwardE2eAuditProperties() {
    val runId = e2eRunId.orNull
    val outputDir = e2eOutputDir.orNull
    require((runId == null) == (outputDir == null)) {
        "forge.e2e.runId 与 forge.e2e.outputDir 必须同时提供或同时省略"
    }
    if (runId != null) {
        systemProperty("forge.e2e.runId", runId)
        systemProperty("forge.e2e.outputDir", outputDir!!)
    }
}

intellijPlatformTesting {
    runIde {
        register("runIdeAgentProbe261") {
            task {
                // 三条 lane 都从当前项目同一 buildPlugin 产物构建 sandbox，不能指定另一份插件 ZIP。
                dependsOn(tasks.named("buildPlugin"))
                forwardE2eAuditProperties()
                doFirst {
                    val archive = mcpSteroidZip.orNull
                        ?: throw GradleException("runIdeAgentProbe261 需要 -PmcpSteroidZip=<带顶层目录的 mcp-steroid ZIP>")
                    require(archive.isFile) { "mcpSteroidZip 不存在或不是文件：${archive.path}" }
                    ZipFile(archive).use { zip ->
                        require(zip.entries().asSequence().any { it.name.startsWith("mcp-steroid/") }) {
                            "mcpSteroidZip 必须包含 mcp-steroid/ 顶层目录，不能传已展开目录"
                        }
                    }
                }
                systemProperty("mcp.steroid.server.port", "0")
            }
            plugins {
                // `localPlugin` 必须接收带顶层目录的 ZIP；传已展开目录会被 IPGP 摊平后静默不加载。
                localPlugin(mcpSteroidZip)
            }
        }

        register("runIdeBlackBox261") {
            task {
                // 与 agent/clean lane 相同：当前项目的正式 SUT 由 buildPlugin 统一产出。
                dependsOn(tasks.named("buildPlugin"))
                forwardE2eAuditProperties()
                systemProperty("robot-server.port", robotServerPort.get())
                systemProperty("robot-server.host.public", "false")
            }
            plugins {
                robotServerPlugin(robotServerVersion)
            }
        }

        register("runIdeClean261") {
            task {
                // 不装测试辅助插件；仍与其它 lane 使用同一个 buildPlugin SUT。
                dependsOn(tasks.named("buildPlugin"))
                forwardE2eAuditProperties()
            }
        }
    }
}

tasks {
    test {
        useJUnitPlatform()
    }
}
