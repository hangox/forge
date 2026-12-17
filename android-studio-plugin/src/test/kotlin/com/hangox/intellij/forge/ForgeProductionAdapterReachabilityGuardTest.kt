package com.hangox.intellij.forge

import java.io.File
import java.nio.file.Files
import java.nio.file.Path
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertTrue
import kotlin.test.fail

/**
 * 生产 adapter 可达性守卫。
 *
 * “类存在 + 单测全绿”不证明产品会执行它。本测试以 plugin.xml 真实注册入口为第一重 universe、Kotlin
 * adapter 命名发现为第二重 universe：关键实现必须有生产构造/调用点；有意未接线项必须留在 allowlist，
 * 并写明未来由什么事件首次触发。project/application service 的实例化由独立 service guard 负责。
 *
 * allowlist 不是豁免垃圾桶：稳定的 KNOWN_UNWIRED 一旦出现生产引用会反向失败，要求移出清单；共享
 * worktree 施工项可短期放 IN_PROGRESS，但提交完成后必须清零。
 */
class ForgeProductionAdapterReachabilityGuardTest {

    private data class SourceTree(val units: Map<String, String>) {
        fun text(path: String): String = units[path] ?: error("SourceTree 缺文件：$path")

        fun replaceExactlyOnce(path: String, old: String, new: String): SourceTree {
            val before = text(path)
            val occurrences = before.split(old).size - 1
            check(occurrences == 1) { "mutation anchor 必须恰好一次：$path / $old，实际 $occurrences" }
            return copy(units = units + (path to before.replace(old, new)))
        }

        companion object {
            fun fromPluginRoot(pluginDir: File): SourceTree {
                val root = pluginDir.toPath()
                val main = Files.walk(root.resolve("src/main/kotlin"))
                    .filter { Files.isRegularFile(it) && it.toString().endsWith(".kt") }
                    .toList()
                    .associate { path -> root.relativize(path).toString() to Files.readString(path) }
                val pluginXml = "src/main/resources/META-INF/plugin.xml"
                return SourceTree(main + (pluginXml to Files.readString(root.resolve(pluginXml))))
            }
        }
    }

    private data class Policy(
        val targets: List<Target>,
        val knownUnwired: Set<String>,
        val inProgressUnwired: Set<String>,
    )

    private data class Facts(
        val references: Map<String, List<String>>,
        val discoveredClasses: Set<String>,
        val pluginXmlEntrypoints: List<PluginXmlEntrypoint>,
    )

    private data class Report(
        val facts: Facts,
        val violations: Set<Violation>,
        val wiredCount: Int,
        val allowlistCount: Int,
    )

    private sealed interface Violation {
        data class MissingWiring(val id: String) : Violation
        data class StaleAllowlist(val id: String) : Violation
        data class UnclassifiedPluginEntry(val tag: String, val implementation: String) : Violation
        data class UnclassifiedAdapter(val id: String) : Violation
        data class MissingDefinition(val id: String) : Violation
        data class UnknownAllowlist(val id: String) : Violation
    }

    @Test
    fun `关键生产 adapter 必须可达或显式登记未接线`() {
        val pluginDir = locatePluginDir()
        val policy = productionPolicy()
        val report = analyze(SourceTree.fromPluginRoot(pluginDir), policy)

        // 正控：真实 corpus 必须看见跨域样本，防“扫描到 0 个”与“全部通过”同形。
        assertTrue("com.hangox.intellij.forge.context.AndroidStudio261Adapter" in report.facts.discoveredClasses)
        assertTrue("com.hangox.intellij.forge.deploy.ForgeOnlineDeploymentOrchestrator" in report.facts.discoveredClasses)
        assertTrue("com.hangox.intellij.forge.cli.ForgeCliDistributionManager" in report.facts.discoveredClasses)
        assertTrue(report.facts.pluginXmlEntrypoints.any { it.implementation == "com.hangox.intellij.forge.ForgeToolWindowFactory" })
        assertTrue(report.facts.pluginXmlEntrypoints.any { it.implementation == "com.hangox.intellij.forge.run.ForgeRunConfigurationType" })
        assertTrue(report.facts.pluginXmlEntrypoints.any {
            it == PluginXmlEntrypoint("programRunner", "com.hangox.intellij.forge.run.ForgeAndroidProgramRunner")
        })

        printReport(pluginDir, policy, report)
        if (report.violations.isNotEmpty()) fail(report.violations.joinToString("\n", transform = ::renderViolation))
    }

    @Test
    fun `production mutation——断开 Gateway 构造必须精确报 MissingWiring`() {
        val pluginDir = locatePluginDir()
        val tree = SourceTree.fromPluginRoot(pluginDir)
        val base = "src/main/kotlin/com/hangox/intellij/forge/"
        val anchors = listOf(
            "${base}cli/ForgeCliSettingsService.kt" to
                "ForgeCliGateway(executable.toString(), workingDirectory).capabilities()",
            "${base}recovery/ForgeRecoveryStartupActivity.kt" to
                "ForgeCliGateway(forgeExecutable.toString(), Path.of(root))",
            "${base}run/ForgeProcessHandler.kt" to
                "ForgeCliGateway(forgeExecutable.toString(), cwd)\n                    .run(cancelCommand",
            "${base}run/ForgeProcessHandler.kt" to
                "ForgeCliGateway(forgeExecutable.toString(), cwd).run(",
        )
        val points = anchors.map { (path, anchor) -> "$path:${lineOfExactlyOnce(tree, path, anchor)}" }
        assertEquals(points.sorted(), analyze(tree, productionPolicy()).facts.references.getValue(GATEWAY_ID))

        // 每次只断一处，验证残余调用确实仍可达；最后四处全部断开才必须精确报 MissingWiring。
        var mutated = tree
        anchors.forEachIndexed { index, (path, anchor) ->
            mutated = mutated.replaceExactlyOnce(path, anchor, anchor.replace("ForgeCliGateway", "DisconnectedGateway"))
            val report = analyze(mutated, productionPolicy())
            assertEquals(points.drop(index + 1).sorted(), report.facts.references.getValue(GATEWAY_ID))
            assertEquals(
                if (index == anchors.lastIndex) setOf(Violation.MissingWiring(GATEWAY_ID)) else emptySet(),
                report.violations,
            )
        }
    }

    @Test
    fun `production mutation——完成校验必须覆盖 Run 和恢复入口且全部断开时报缺失`() {
        val tree = SourceTree.fromPluginRoot(locatePluginDir())
        val base = "src/main/kotlin/com/hangox/intellij/forge/"
        val anchors = listOf(
            "${base}run/ForgeProcessHandler.kt" to "private val completionValidator = ForgeCliCompletionValidator()",
            "${base}ForgeCliProcessManager.kt" to
                "consumeValidatedLines(lines, onEvent, onBadLine, ForgeCliCompletionValidator())",
            "${base}ForgeCliProcessManager.kt" to "val completionValidator = ForgeCliCompletionValidator()",
        )
        val points = anchors.map { (path, anchor) -> "$path:${lineOfExactlyOnce(tree, path, anchor)}" }
        assertEquals(points.sorted(), analyze(tree, productionPolicy()).facts.references.getValue(COMPLETION_VALIDATOR_ID))
        var mutated = tree
        for ((path, anchor) in anchors) {
            mutated = mutated.replaceExactlyOnce(
                path,
                anchor,
                anchor.replace("ForgeCliCompletionValidator", "DisconnectedCompletion"),
            )
        }
        val report = analyze(mutated, productionPolicy())
        assertEquals(emptyList(), report.facts.references.getValue(COMPLETION_VALIDATOR_ID))
        assertEquals(setOf(Violation.MissingWiring(COMPLETION_VALIDATOR_ID)), report.violations)
    }

    @Test
    fun `production mutation——已接线 Android adapter 塞入 allowlist 必须精确报 StaleAllowlist`() {
        val pluginDir = locatePluginDir()
        val tree = SourceTree.fromPluginRoot(pluginDir)
        val path = "src/main/kotlin/com/hangox/intellij/forge/run/ForgeRunProfileState.kt"
        val anchor = "AndroidStudio261Adapter(configuration.project)"
        val baseline = analyze(tree, productionPolicy())
        val expected = listOf("$path:${lineOfExactlyOnce(tree, path, anchor)}")
        assertEquals(expected, baseline.facts.references.getValue(ANDROID_ADAPTER_ID))

        val stalePolicy = productionPolicy().copy(knownUnwired = KNOWN_UNWIRED.keys + ANDROID_ADAPTER_ID)
        val report = analyze(tree, stalePolicy)
        assertEquals(expected, report.facts.references.getValue(ANDROID_ADAPTER_ID))
        assertEquals(setOf(Violation.StaleAllowlist(ANDROID_ADAPTER_ID)), report.violations)
    }

    @Test
    fun `production mutation——Distribution 静态成员是引用且全部断开后报 MissingWiring`() {
        val pluginDir = locatePluginDir()
        val tree = SourceTree.fromPluginRoot(pluginDir)
        val path = "src/main/kotlin/com/hangox/intellij/forge/cli/ForgeCliSettingsService.kt"
        val packaged = "ForgeCliDistributionManager.packagedResourcesAvailable(platform, javaClass.classLoader)"
        val managedPath = "ForgeCliDistributionManager.managedExecutablePath(version)"
        val expected = listOf(
            "$path:${lineOfExactlyOnce(tree, path, packaged)}",
            "$path:${lineOfExactlyOnce(tree, path, managedPath)}",
        ).sorted()
        assertEquals(expected, analyze(tree, productionPolicy()).facts.references.getValue(DISTRIBUTION_CLASS_ID))

        val oneRemoved = tree.replaceExactlyOnce(path, packaged, "false /* mutation: remove packaged probe */")
        assertEquals(
            listOf("$path:${lineOfExactlyOnce(tree, path, managedPath)}"),
            analyze(oneRemoved, productionPolicy()).facts.references.getValue(DISTRIBUTION_CLASS_ID),
        )

        val allRemoved = oneRemoved.replaceExactlyOnce(path, managedPath, "Path.of(\"/missing\")")
        val report = analyze(allRemoved, productionPolicy())
        assertEquals(emptyList(), report.facts.references.getValue(DISTRIBUTION_CLASS_ID))
        assertEquals(setOf(Violation.MissingWiring(DISTRIBUTION_CLASS_ID)), report.violations)
    }

    @Test
    fun `synthetic contract——静态成员调用必须算 reference`() {
        val target = Target(
            id = "synthetic.StaticAdapter",
            symbol = "StaticAdapter",
            kind = TargetKind.CLASS,
            definitionFile = "src/main/kotlin/synthetic/StaticAdapter.kt",
            trigger = "synthetic action",
            referencePatterns = listOf(member("StaticAdapter", "probe")),
        )
        val tree = syntheticTree(
            "src/main/kotlin/synthetic/StaticAdapter.kt" to "package synthetic\nclass StaticAdapter { companion object { fun probe() = Unit } }",
            "src/main/kotlin/synthetic/Caller.kt" to "package synthetic\nfun use() = StaticAdapter.probe()",
        )
        val report = analyze(tree, Policy(listOf(target), emptySet(), emptySet()))

        assertEquals(listOf("src/main/kotlin/synthetic/Caller.kt:2"), report.facts.references.getValue(target.id))
        assertEquals(emptySet(), report.violations)
    }

    @Test
    fun `synthetic contract——plugin XML 新入口必须报 UnclassifiedPluginEntry`() {
        val tree = syntheticTree(
            "src/main/kotlin/synthetic/HiddenFactory.kt" to "package synthetic\nclass HiddenFactory",
            "src/main/resources/META-INF/plugin.xml" to
                """<idea-plugin><toolWindow factoryClass="synthetic.HiddenFactory"/></idea-plugin>""",
        )
        val report = analyze(tree, Policy(emptyList(), emptySet(), emptySet()))

        assertEquals(
            listOf(PluginXmlEntrypoint("toolWindow", "synthetic.HiddenFactory")),
            report.facts.pluginXmlEntrypoints,
        )
        assertEquals(
            setOf(Violation.UnclassifiedPluginEntry("toolWindow", "synthetic.HiddenFactory")),
            report.violations,
        )
    }

    @Test
    fun `synthetic contract——注释和字符串假引用仍必须报 MissingWiring`() {
        val target = syntheticTarget()
        val tree = syntheticTree(
            "src/main/kotlin/synthetic/SampleAdapter.kt" to "package synthetic\nclass SampleAdapter",
            "src/main/kotlin/synthetic/Caller.kt" to
                "package synthetic\n// SampleAdapter()\nval text = \"SampleAdapter()\"",
        )
        val report = analyze(tree, Policy(listOf(target), emptySet(), emptySet()))

        assertEquals(emptyList(), report.facts.references.getValue(target.id))
        assertEquals(setOf(Violation.MissingWiring(target.id)), report.violations)
    }

    private fun productionPolicy(): Policy = Policy(TARGETS, KNOWN_UNWIRED.keys, IN_PROGRESS_UNWIRED.keys)

    private fun syntheticTree(vararg units: Pair<String, String>): SourceTree {
        val map = linkedMapOf(*units)
        map.putIfAbsent("src/main/resources/META-INF/plugin.xml", "<idea-plugin/>")
        return SourceTree(map)
    }

    private fun syntheticTarget(): Target = Target(
        id = "synthetic.SampleAdapter",
        symbol = "SampleAdapter",
        kind = TargetKind.CLASS,
        definitionFile = "src/main/kotlin/synthetic/SampleAdapter.kt",
        trigger = "synthetic user action",
        referencePatterns = listOf(Regex("\\bSampleAdapter\\s*\\(")),
    )

    private fun lineOfExactlyOnce(tree: SourceTree, path: String, anchor: String): Int {
        val text = tree.text(path)
        val occurrences = text.split(anchor).size - 1
        check(occurrences == 1) { "事实 anchor 必须恰好一次：$path / $anchor，实际 $occurrences" }
        return text.take(text.indexOf(anchor)).count { it == '\n' } + 1
    }

    private fun analyze(tree: SourceTree, policy: Policy): Report {
        val virtualRoot = Path.of("/virtual-plugin")
        val sources = tree.units.mapKeys { (path, _) -> virtualRoot.resolve(path) }.mapValues { (path, text) ->
            if (path.toString().endsWith(".kt")) maskCommentsAndStrings(text) else text
        }
        val mainSources = sources.filterKeys { it.toString().contains("/src/main/kotlin/") }
        val discovered = discoverAdapterClasses(mainSources)
        val xmlEntrypoints = discoverPluginXmlEntrypoints(tree.text("src/main/resources/META-INF/plugin.xml"))
        val classTargets = policy.targets.filter { it.kind == TargetKind.CLASS }.map(Target::id).toSet()
        val referencesByTarget = policy.targets.associateWith { target -> referencePoints(target, virtualRoot, sources) }
        val references = referencesByTarget.entries.associate { (target, points) -> target.id to points }

        val violations = linkedSetOf<Violation>()
        (discovered - classTargets).sorted().forEach { violations += Violation.UnclassifiedAdapter(it) }
        xmlEntrypoints.filter { entry ->
            entry.tag !in SERVICE_ENTRY_TAGS && entry.implementation !in classTargets
        }.forEach { violations += Violation.UnclassifiedPluginEntry(it.tag, it.implementation) }
        policy.targets.filterNot { definitionExists(it, virtualRoot, sources) }
            .forEach { violations += Violation.MissingDefinition(it.id) }
        policy.targets.filter { target ->
            target.id !in policy.knownUnwired && target.id !in policy.inProgressUnwired && references.getValue(target.id).isEmpty()
        }.forEach { violations += Violation.MissingWiring(it.id) }
        policy.targets.filter { target ->
            target.id in policy.knownUnwired && references.getValue(target.id).isNotEmpty()
        }.forEach { violations += Violation.StaleAllowlist(it.id) }
        ((policy.knownUnwired + policy.inProgressUnwired) - policy.targets.map(Target::id).toSet())
            .forEach { violations += Violation.UnknownAllowlist(it) }

        return Report(
            facts = Facts(references, discovered, xmlEntrypoints),
            violations = violations,
            wiredCount = policy.targets.count { target ->
                target.id !in policy.knownUnwired && target.id !in policy.inProgressUnwired && references.getValue(target.id).isNotEmpty()
            },
            allowlistCount = policy.knownUnwired.size + policy.inProgressUnwired.size,
        )
    }

    private fun printReport(pluginDir: File, policy: Policy, report: Report) {
        println("=== Forge production adapter reachability: raw inventory ===")
        println("pluginDir=${pluginDir.absolutePath}")
        println("discoveredClasses(${report.facts.discoveredClasses.size})=${report.facts.discoveredClasses.sorted()}")
        println(
            "pluginXmlEntrypoints(${report.facts.pluginXmlEntrypoints.size})=" +
                report.facts.pluginXmlEntrypoints.sortedBy { it.implementation },
        )
        println(
            "serviceEntrypointsDelegated=" +
                report.facts.pluginXmlEntrypoints.filter { it.tag in SERVICE_ENTRY_TAGS }.map { it.implementation }.sorted(),
        )
        policy.targets.forEach { target ->
            val points = report.facts.references.getValue(target.id)
            val status = statusOf(target.id, points, policy.knownUnwired, policy.inProgressUnwired)
            println("[$status] ${target.id} -> $points | trigger=${target.trigger}")
        }
        println(
            "SUMMARY scanned=${policy.targets.size} wired=${report.wiredCount} " +
                "allowlist=${report.allowlistCount} " +
                "(known=${policy.knownUnwired.size}, inProgress=${policy.inProgressUnwired.size})",
        )
    }

    private fun renderViolation(violation: Violation): String = when (violation) {
        is Violation.MissingWiring -> {
            val target = TARGETS.firstOrNull { it.id == violation.id }
            "未登记的生产零调用：${violation.id}" + (target?.let { "（应由 ${it.trigger} 触发）" } ?: "")
        }
        is Violation.StaleAllowlist -> "已出现生产引用但仍留在 KNOWN_UNWIRED，请移出 allowlist：${violation.id}"
        is Violation.UnclassifiedPluginEntry ->
            "plugin.xml 出现未纳入 reachability inventory 的生产入口：${violation.tag}:${violation.implementation}"
        is Violation.UnclassifiedAdapter -> "发现新的关键 adapter 但未纳入 inventory：${violation.id}"
        is Violation.MissingDefinition -> "reachability inventory 指向不存在的定义：${violation.id}"
        is Violation.UnknownAllowlist -> "allowlist 含未纳入 inventory 的项：${violation.id}"
    }

    private fun statusOf(
        targetId: String,
        points: List<String>,
        knownUnwired: Set<String>,
        inProgressUnwired: Set<String>,
    ): String = when {
        targetId in inProgressUnwired -> "ALLOWLIST-IN-PROGRESS"
        targetId in knownUnwired -> "ALLOWLIST-KNOWN"
        points.isEmpty() -> "MISSING"
        else -> "WIRED"
    }

    private fun locatePluginDir(): File {
        var current: File? = File(".").absoluteFile
        while (current != null) {
            if (File(current, "src/main/resources/META-INF/plugin.xml").isFile) return current
            current = current.parentFile
        }
        error("找不到 android-studio-plugin 根目录")
    }

    private fun discoverAdapterClasses(sources: Map<Path, String>): Set<String> = sources.flatMap { (_, text) ->
        val packageName = Regex("(?m)^package\\s+([A-Za-z0-9_.]+)").find(text)?.groupValues?.get(1)
            ?: return@flatMap emptyList()
        Regex(
            "(?m)^(?:(?:public|internal|private|protected|abstract|open|sealed|data|value|enum|annotation)\\s+)*" +
                "(?:class|interface|fun\\s+interface|object)\\s+([A-Za-z0-9_]+)",
        ).findAll(text)
            .map { it.groupValues[1] }
            .filter { name -> ADAPTER_SUFFIXES.any(name::endsWith) }
            .map { "$packageName.$it" }
            .toList()
    }.toSet()

    private fun discoverPluginXmlEntrypoints(xml: String): List<PluginXmlEntrypoint> =
        Regex(
            "<([A-Za-z0-9_.-]+)\\b[^>]*\\b" +
                "(?:implementation|factoryClass|serviceImplementation|serviceInterface)=\\\"([^\\\"]+)\\\"",
        ).findAll(xml).map { match ->
            PluginXmlEntrypoint(tag = match.groupValues[1], implementation = match.groupValues[2])
        }.toList()

    private fun definitionExists(target: Target, pluginDir: Path, sources: Map<Path, String>): Boolean {
        val path = pluginDir.resolve(target.definitionFile)
        val text = sources[path] ?: return false
        return when (target.kind) {
            TargetKind.CLASS -> Regex("\\b(?:class|interface|object|fun\\s+interface)\\s+${Regex.escape(target.symbol)}\\b")
                .containsMatchIn(text)
            TargetKind.FUNCTION -> Regex("\\bfun\\s+${Regex.escape(target.symbol)}\\s*\\(").containsMatchIn(text)
        }
    }

    private fun referencePoints(target: Target, pluginDir: Path, sources: Map<Path, String>): List<String> {
        val definitionPath = pluginDir.resolve(target.definitionFile)
        return sources.flatMap { (path, original) ->
            if (path == definitionPath && target.ignoreDefinitionFileReferences) return@flatMap emptyList()
            val text = removeOwnDefinition(original, target, path == definitionPath)
            target.referencePatterns.flatMap { pattern ->
                pattern.findAll(text).map { match ->
                    val relative = runCatching { pluginDir.relativize(path) }.getOrDefault(path)
                    val line = text.take(match.range.first).count { it == '\n' } + 1
                    "$relative:$line"
                }.toList()
            }
        }.distinct().sorted()
    }

    private fun removeOwnDefinition(text: String, target: Target, isDefinitionFile: Boolean): String {
        if (!isDefinitionFile) return text
        return when (target.kind) {
            TargetKind.CLASS -> Regex("\\b(?:class|interface|object|fun\\s+interface)\\s+${Regex.escape(target.symbol)}\\b")
                .replace(text, "class __REACHABILITY_DECLARATION__")
            TargetKind.FUNCTION -> Regex("\\bfun\\s+${Regex.escape(target.symbol)}\\s*\\(")
                .replace(text, "fun __REACHABILITY_DECLARATION__(")
        }
    }

    /** 屏蔽注释、普通/三引号字符串与字符字面量，同时保留长度和换行，避免假引用且保持 path:line。 */
    private fun maskCommentsAndStrings(text: String): String {
        val out = StringBuilder(text.length)
        var index = 0
        var lineComment = false
        var blockDepth = 0
        var string = false
        var tripleString = false
        var character = false
        var escaped = false

        fun appendMasked(count: Int = 1) {
            repeat(count) {
                val char = text[index + it]
                out.append(if (char == '\n') '\n' else ' ')
            }
            index += count
        }

        while (index < text.length) {
            when {
                lineComment -> {
                    if (text[index] == '\n') {
                        out.append('\n')
                        index++
                        lineComment = false
                    } else appendMasked()
                }
                blockDepth > 0 -> when {
                    text.startsWith("/*", index) -> {
                        blockDepth++
                        appendMasked(2)
                    }
                    text.startsWith("*/", index) -> {
                        blockDepth--
                        appendMasked(2)
                    }
                    else -> appendMasked()
                }
                tripleString -> {
                    if (text.startsWith("\"\"\"", index)) {
                        appendMasked(3)
                        tripleString = false
                    } else appendMasked()
                }
                string -> {
                    val char = text[index]
                    when {
                        escaped -> {
                            appendMasked()
                            escaped = false
                        }
                        char == '\\' -> {
                            appendMasked()
                            escaped = true
                        }
                        char == '"' -> {
                            appendMasked()
                            string = false
                        }
                        else -> appendMasked()
                    }
                }
                character -> {
                    val char = text[index]
                    when {
                        escaped -> {
                            appendMasked()
                            escaped = false
                        }
                        char == '\\' -> {
                            appendMasked()
                            escaped = true
                        }
                        char == '\'' -> {
                            appendMasked()
                            character = false
                        }
                        else -> appendMasked()
                    }
                }
                text.startsWith("//", index) -> {
                    lineComment = true
                    appendMasked(2)
                }
                text.startsWith("/*", index) -> {
                    blockDepth = 1
                    appendMasked(2)
                }
                text.startsWith("\"\"\"", index) -> {
                    tripleString = true
                    appendMasked(3)
                }
                text[index] == '"' -> {
                    string = true
                    appendMasked()
                }
                text[index] == '\'' -> {
                    character = true
                    appendMasked()
                }
                else -> out.append(text[index++])
            }
        }
        return out.toString()
    }

    private enum class TargetKind { CLASS, FUNCTION }

    private data class PluginXmlEntrypoint(
        val tag: String,
        val implementation: String,
    )

    private data class Target(
        val id: String,
        val symbol: String,
        val kind: TargetKind,
        val definitionFile: String,
        val trigger: String,
        val referencePatterns: List<Regex>,
        val ignoreDefinitionFileReferences: Boolean = false,
    )

    private companion object {
        private const val GATEWAY_ID = "com.hangox.intellij.forge.cli.ForgeCliGateway"
        private const val COMPLETION_VALIDATOR_ID = "com.hangox.intellij.forge.ForgeCliCompletionValidator"
        private const val ANDROID_ADAPTER_ID = "com.hangox.intellij.forge.context.AndroidStudio261Adapter"
        private const val DISTRIBUTION_CLASS_ID = "com.hangox.intellij.forge.cli.ForgeCliDistributionManager"

        private val SERVICE_ENTRY_TAGS = setOf("projectService", "applicationService")

        private val ADAPTER_SUFFIXES = setOf(
            "Adapter", "Resolver", "Coordinator", "Deployer", "Installer", "Launcher", "Orchestrator",
            "Manager", "Gateway", "Handler", "Validator", "Parser", "Planner", "Runner",
        )

        private fun constructor(symbol: String) = Regex("\\b${Regex.escape(symbol)}\\s*\\(")
        private fun member(symbol: String, name: String) =
            Regex("\\b${Regex.escape(symbol)}\\s*\\.\\s*${Regex.escape(name)}\\s*\\(")
        private fun call(name: String) = Regex("\\b${Regex.escape(name)}\\s*\\(")
        private fun implementation(symbol: String) = Regex(":\\s*${Regex.escape(symbol)}\\b")
        private fun exact(text: String) = Regex(Regex.escape(text))

        private val TARGETS = listOf(
            Target(
                "com.hangox.intellij.forge.context.AndroidStudio261Adapter", "AndroidStudio261Adapter", TargetKind.CLASS,
                "src/main/kotlin/com/hangox/intellij/forge/context/AndroidStudio261Adapter.kt",
                "Run/Debug 解析源配置与 Before-Run", listOf(constructor("AndroidStudio261Adapter")),
            ),
            Target(
                "com.hangox.intellij.forge.context.GradleConfigurationResolver", "GradleConfigurationResolver", TargetKind.CLASS,
                "src/main/kotlin/com/hangox/intellij/forge/context/AndroidStudio261Adapter.kt",
                "AndroidStudio261Adapter 归约源 Gradle tasks", listOf(constructor("GradleConfigurationResolver")),
            ),
            Target(
                "com.hangox.intellij.forge.context.BeforeRunTaskResolver", "BeforeRunTaskResolver", TargetKind.CLASS,
                "src/main/kotlin/com/hangox/intellij/forge/context/BeforeRunTaskResolver.kt",
                "Run/Debug 提交前展开 Before-Run", listOf(constructor("BeforeRunTaskResolver")),
            ),
            Target(
                "com.hangox.intellij.forge.context.ForgeCommandPlanner", "ForgeCommandPlanner", TargetKind.CLASS,
                "src/main/kotlin/com/hangox/intellij/forge/context/ForgeCommandPlanner.kt",
                "Run/Debug 构造真实 forge argv", listOf(constructor("ForgeCommandPlanner")),
            ),
            Target(
                "com.hangox.intellij.forge.cli.ForgeCliGateway", "ForgeCliGateway", TargetKind.CLASS,
                "src/main/kotlin/com/hangox/intellij/forge/cli/ForgeCliGateway.kt",
                "CLI 来源握手、取消远端、停止轮询与项目恢复检查", listOf(constructor("ForgeCliGateway")),
            ),
            Target(
                "com.hangox.intellij.forge.cli.ForgeCliDistributionManager", "ForgeCliDistributionManager", TargetKind.CLASS,
                "src/main/kotlin/com/hangox/intellij/forge/cli/ForgeCliDistributionManager.kt",
                "CLI 来源解析探测托管资源与已安装版本路径",
                listOf(
                    member("ForgeCliDistributionManager", "packagedResourcesAvailable"),
                    member("ForgeCliDistributionManager", "managedExecutablePath"),
                ),
            ),
            Target(
                "com.hangox.intellij.forge.cli.ForgeCliDistributionManager.install", "install", TargetKind.FUNCTION,
                "src/main/kotlin/com/hangox/intellij/forge/cli/ForgeCliDistributionManager.kt",
                "托管 CLI 资源校验、解压、握手、current 切换与回滚",
                listOf(constructor("ForgeCliDistributionManager")),
                ignoreDefinitionFileReferences = true,
            ),
            Target(
                "com.hangox.intellij.forge.ForgeCliEventParser", "ForgeCliEventParser", TargetKind.CLASS,
                "src/main/kotlin/com/hangox/intellij/forge/ForgeCliEventParser.kt",
                "Handler/Recovery ProcessManager 消费 NDJSON", listOf(constructor("ForgeCliEventParser"), exact("ForgeCliEventParser.default")),
            ),
            Target(
                "com.hangox.intellij.forge.ForgeCliProcessManager", "ForgeCliProcessManager", TargetKind.CLASS,
                "src/main/kotlin/com/hangox/intellij/forge/ForgeCliProcessManager.kt",
                "恢复 attach 启动并消费 CLI", listOf(constructor("ForgeCliProcessManager")),
            ),
            Target(
                "com.hangox.intellij.forge.ForgeCliSchemaValidator", "ForgeCliSchemaValidator", TargetKind.CLASS,
                "src/main/kotlin/com/hangox/intellij/forge/ForgeCliSchemaValidator.kt",
                "parser 每行 schema 校验", listOf(member("ForgeCliSchemaValidator", "load")),
            ),
            Target(
                "com.hangox.intellij.forge.ForgeCliSequenceValidator", "ForgeCliSequenceValidator", TargetKind.CLASS,
                "src/main/kotlin/com/hangox/intellij/forge/ForgeCliSequenceValidator.kt",
                "每个 Run/attach/recovery 的跨事件校验", listOf(constructor("ForgeCliSequenceValidator")),
            ),
            Target(
                COMPLETION_VALIDATOR_ID, "ForgeCliCompletionValidator", TargetKind.CLASS,
                "src/main/kotlin/com/hangox/intellij/forge/ForgeCliCompletionValidator.kt",
                "Run 与恢复 attach 的重复终态及成功 EOF 完整性校验",
                listOf(constructor("ForgeCliCompletionValidator")),
            ),
            Target(
                "com.hangox.intellij.forge.run.ForgeProcessHandler", "ForgeProcessHandler", TargetKind.CLASS,
                "src/main/kotlin/com/hangox/intellij/forge/run/ForgeProcessHandler.kt",
                "Run/Debug 启动 forge OS 进程", listOf(member("ForgeProcessHandler", "start")),
            ),
            Target(
                "com.hangox.intellij.forge.run.ForgeAndroidProgramRunner", "ForgeAndroidProgramRunner", TargetKind.CLASS,
                "src/main/kotlin/com/hangox/intellij/forge/run/ForgeAndroidProgramRunner.kt",
                "Android App 原生 Run/Debug 入口", listOf(exact("com.hangox.intellij.forge.run.ForgeAndroidProgramRunner")),
            ),
            Target(
                "com.hangox.intellij.forge.run.ForgeDebugProgramRunner", "ForgeDebugProgramRunner", TargetKind.CLASS,
                "src/main/kotlin/com/hangox/intellij/forge/run/ForgeDebugProgramRunner.kt",
                "IntelliJ Debug executor extension", listOf(exact("com.hangox.intellij.forge.run.ForgeDebugProgramRunner")),
            ),
            Target(
                "com.hangox.intellij.forge.ForgeToolWindowFactory", "ForgeToolWindowFactory", TargetKind.CLASS,
                "src/main/kotlin/com/hangox/intellij/forge/ForgeToolWindowFactory.kt",
                "plugin.xml ToolWindow factory 入口", listOf(exact("com.hangox.intellij.forge.ForgeToolWindowFactory")),
            ),
            Target(
                "com.hangox.intellij.forge.ForgePhase0StartupActivity", "ForgePhase0StartupActivity", TargetKind.CLASS,
                "src/main/kotlin/com/hangox/intellij/forge/ForgePhase0StartupActivity.kt",
                "plugin.xml 审计条件启动入口", listOf(exact("com.hangox.intellij.forge.ForgePhase0StartupActivity")),
            ),
            Target(
                "com.hangox.intellij.forge.run.ForgeSyncStartupActivity", "ForgeSyncStartupActivity", TargetKind.CLASS,
                "src/main/kotlin/com/hangox/intellij/forge/run/ForgeSyncStartupActivity.kt",
                "plugin.xml 无条件实例化 Sync listener", listOf(exact("com.hangox.intellij.forge.run.ForgeSyncStartupActivity")),
            ),
            Target(
                "com.hangox.intellij.forge.recovery.ForgeRecoveryStartupActivity", "ForgeRecoveryStartupActivity", TargetKind.CLASS,
                "src/main/kotlin/com/hangox/intellij/forge/recovery/ForgeRecoveryStartupActivity.kt",
                "plugin.xml 项目打开恢复检查", listOf(exact("com.hangox.intellij.forge.recovery.ForgeRecoveryStartupActivity")),
            ),
            Target(
                "com.hangox.intellij.forge.run.ForgeRunConfigurationType", "ForgeRunConfigurationType", TargetKind.CLASS,
                "src/main/kotlin/com/hangox/intellij/forge/run/ForgeRunConfigurationType.kt",
                "plugin.xml Run Configuration 类型入口", listOf(exact("com.hangox.intellij.forge.run.ForgeRunConfigurationType")),
            ),
            Target(
                "com.hangox.intellij.forge.debug.ForgeDebugSessionManager", "ForgeDebugSessionManager", TargetKind.CLASS,
                "src/main/kotlin/com/hangox/intellij/forge/debug/ForgeDebugSessionManager.kt",
                "Debug 提交前校验与主调试设备附加", listOf(constructor("ForgeDebugSessionManager")),
            ),
            Target(
                "com.hangox.intellij.forge.deploy.ForgeDeviceTargetResolver", "ForgeDeviceTargetResolver", TargetKind.CLASS,
                "src/main/kotlin/com/hangox/intellij/forge/deploy/ForgeDeviceTargetResolver.kt",
                "④a Run 提交前读取已在线 selector targets", listOf(constructor("ForgeDeviceTargetResolver")),
            ),
            Target(
                "com.hangox.intellij.forge.deploy.ForgeOnlineDeploymentOrchestrator", "ForgeOnlineDeploymentOrchestrator", TargetKind.CLASS,
                "src/main/kotlin/com/hangox/intellij/forge/deploy/ForgeOnlineDeploymentOrchestrator.kt",
                "④a CLI 成功终态后 install/launch", listOf(constructor("ForgeOnlineDeploymentOrchestrator")),
            ),
            Target(
                "com.hangox.intellij.forge.deploy.DdmlibOnlineDeviceRunner", "DdmlibOnlineDeviceRunner", TargetKind.CLASS,
                "src/main/kotlin/com/hangox/intellij/forge/deploy/ForgeOnlineDeploymentOrchestrator.kt",
                "④a 真实 ddmlib install/launch adapter", listOf(constructor("DdmlibOnlineDeviceRunner")),
            ),
            Target(
                "com.hangox.intellij.forge.deploy.OnlineDeviceRunner", "OnlineDeviceRunner", TargetKind.CLASS,
                "src/main/kotlin/com/hangox/intellij/forge/deploy/ForgeOnlineDeploymentOrchestrator.kt",
                "④a runner 实现边界", listOf(implementation("OnlineDeviceRunner")),
            ),
            Target(
                "com.hangox.intellij.forge.deploy.LocalStageCancellation", "LocalStageCancellation", TargetKind.CLASS,
                "src/main/kotlin/com/hangox/intellij/forge/deploy/ForgeOnlineDeploymentOrchestrator.kt",
                "④a execution-scoped Stop/cancel", listOf(constructor("LocalStageCancellation")),
            ),
            Target(
                "com.hangox.intellij.forge.deploy.ForgeApkInstaller", "ForgeApkInstaller", TargetKind.CLASS,
                "src/main/kotlin/com/hangox/intellij/forge/deploy/ForgeApkInstaller.kt",
                "④a ddmlib runner 安装 APK", listOf(constructor("ForgeApkInstaller")),
            ),
            Target(
                "com.hangox.intellij.forge.deploy.ForgeAppLauncher", "ForgeAppLauncher", TargetKind.CLASS,
                "src/main/kotlin/com/hangox/intellij/forge/deploy/ForgeAppLauncher.kt",
                "④a Default/Specific launch", listOf(constructor("ForgeAppLauncher")),
            ),
            Target(
                "com.hangox.intellij.forge.deploy.ForgeMultiDeviceDeployer", "ForgeMultiDeviceDeployer", TargetKind.CLASS,
                "src/main/kotlin/com/hangox/intellij/forge/deploy/ForgeMultiDeviceDeployer.kt",
                "④b 完整多设备/离线/Debug 编排（或明确退役旧实现）", listOf(constructor("ForgeMultiDeviceDeployer")),
            ),
            Target(
                "com.hangox.intellij.forge.deploy.ForgeDeviceBootCoordinator", "ForgeDeviceBootCoordinator", TargetKind.CLASS,
                "src/main/kotlin/com/hangox/intellij/forge/deploy/ForgeDeviceBootCoordinator.kt",
                "④b 离线 AVD boot→ddmlib online", listOf(constructor("ForgeDeviceBootCoordinator")),
            ),
            Target(
                "com.hangox.intellij.forge.debug.ForgeDebugSessionManager.attachAndAwaitAttached", "attachAndAwaitAttached", TargetKind.FUNCTION,
                "src/main/kotlin/com/hangox/intellij/forge/debug/ForgeDebugSessionManager.kt",
                "④b 主调试设备 wait-for-debugger→Client→XDebug attach", listOf(call("attachAndAwaitAttached")),
            ),
            Target(
                "com.hangox.intellij.forge.debug.ForgeDebugSessionManager.readSuspendTopFrame", "readSuspendTopFrame", TargetKind.FUNCTION,
                "src/main/kotlin/com/hangox/intellij/forge/debug/ForgeDebugSessionManager.kt",
                "④b attach 后非阻塞断点命中 enrich", listOf(call("readSuspendTopFrame")),
            ),
            Target(
                "com.hangox.intellij.forge.recovery.attachLastCommand", "attachLastCommand", TargetKind.FUNCTION,
                "src/main/kotlin/com/hangox/intellij/forge/recovery/ForgeSessionRecovery.kt",
                "无持久化 jobId 时的 attach --last 恢复入口", listOf(call("attachLastCommand")),
            ),
            Target(
                "com.hangox.intellij.forge.recovery.closePolicy", "closePolicy", TargetKind.FUNCTION,
                "src/main/kotlin/com/hangox/intellij/forge/recovery/ForgeSessionRecovery.kt",
                "project close 时 detach/cancel remote 决策", listOf(call("closePolicy")),
            ),
        )

        /** 稳定已知未接线：一旦出现生产引用，测试反向失败，要求从清单移除。 */
        private val KNOWN_UNWIRED = linkedMapOf(
            "com.hangox.intellij.forge.cli.ForgeCliDistributionManager.install" to
                "托管 CLI install/rollback 未接；class 的资源探测/path 计算已接",
            "com.hangox.intellij.forge.deploy.ForgeMultiDeviceDeployer" to
                "④b 完整多设备编排或退役旧实现；当前 JVM 只调用 deployBounded",
            "com.hangox.intellij.forge.deploy.ForgeDeviceBootCoordinator" to
                "④b 离线 AVD boot；当前离线设备不进入本地阶段",
            "com.hangox.intellij.forge.recovery.attachLastCommand" to
                "恢复无 record 时 attach --last；当前无运行时入口",
            "com.hangox.intellij.forge.recovery.closePolicy" to
                "project close lifecycle；当前无 closing listener/设置入口",
        )

        /** 当前没有共享 worktree 施工中的临时豁免；新施工项必须带触发事件和退出条件。 */
        private val IN_PROGRESS_UNWIRED = emptyMap<String, String>()
    }
}
