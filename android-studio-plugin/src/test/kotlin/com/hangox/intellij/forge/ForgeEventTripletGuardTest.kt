package com.hangox.intellij.forge

import java.io.File
import java.nio.file.Files
import java.nio.file.Path
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertTrue

/**
 * ForgeEvent 三联表守卫：variant 声明 → reducer 专用分支 → main producer。
 *
 * local event（object 与 data class）只有直接进入 emission gateway（ingest / onEvent / emit）才算 producer；
 * 单纯构造、类型检查、when 分支、class literal、注解参数和类型位置都不是 producer。唯一专用入口是
 * `projectService.beginExecution(plan = SessionPlanEvent(...))` 与 ProjectService 内部的 unqualified
 * `beginExecution(SessionPlanEvent(...))`：该 API 分配 generation 后立即把 plan 喂进 sink。只为
 * SessionPlanEvent 收窄识别，不把其它 receiver 的同名 beginExecution 当 gateway。
 * 已知边界：alias import（`import Event as E`）以及“factory 返回 event 后再间接传入 gateway”暂不识别；当前
 * 生产 producer 均有直接 gateway 形态，若引入这些写法必须同时扩 scanner 与 contract。
 */
class ForgeEventTripletGuardTest {

    @Test
    fun `production Event 三联表完整并打印原始行号地图`() {
        val pluginDir = locatePluginDir()
        val tree = SourceTree.fromPluginRoot(pluginDir)
        val report = analyze(tree, PRODUCTION_POLICY)

        println("=== Forge Event triplet guard: raw inventory ===")
        println("pluginDir=${pluginDir.absolutePath}")
        println("canonical=${PRODUCTION_POLICY.canonicalVariants.size} discovered=${report.facts.variants.size}")
        println("variant | kind | declaration | reducer branch | main producer")
        for (key in PRODUCTION_POLICY.canonicalVariants.sortedWith(compareBy(VariantKey::kind, VariantKey::name))) {
            val declaration = report.facts.variants[key]?.render() ?: "<missing>"
            val reducers = report.facts.reducerBranches[key.name].orEmpty().renderLocations()
            val producers = report.facts.producers[key.name].orEmpty().ifEmpty {
                PRODUCTION_POLICY.knownZeroProducers[key.name]?.let { debt ->
                    listOf(SourceLocation("ALLOWLIST: ${debt.reason}；预期接线：${debt.expectedOwner}", 0))
                } ?: emptyList()
            }.renderLocations()
            println("${key.name} | ${key.kind} | $declaration | $reducers | $producers")
        }

        assertEquals(PRODUCTION_POLICY.canonicalVariants, report.facts.variants.keys, "variant universe 必须精确相等")
        assertEquals(emptySet(), report.violations, "Event 三联表违规：${report.violations}")
    }

    @Test
    fun `contract——object 类型与分支引用不算 producer，显式 ingest 才触发 stale debt`() {
        val path = "src/main/kotlin/example/References.kt"
        val tree = localObjectFixture(
            path,
            """
            package example
            val typed: DebtEvent? = null
            val klass = DebtEvent::class
            fun inspect(value: Any) {
                if (value is DebtEvent) Unit
                when (value) { DebtEvent -> Unit else -> Unit }
            }
            @Suppress("unused")
            val annotationLike = listOf(DebtEvent::class)
            // EMISSION_ANCHOR
            """.trimIndent(),
        )
        val report = analyze(tree, debtPolicy())
        assertEquals(emptyList(), report.facts.producers["DebtEvent"].orEmpty())
        assertEquals(emptySet(), report.violations)

        val emitted = tree.replaceExactlyOnce(
            path,
            "// EMISSION_ANCHOR",
            "sink.ingest(DebtEvent)",
        )
        val emittedReport = analyze(emitted, debtPolicy())
        assertEquals(listOf(SourceLocation(path, 10)), emittedReport.facts.producers["DebtEvent"])
        assertEquals(setOf<Violation>(Violation.StaleAllowlist("DebtEvent")), emittedReport.violations)
    }

    @Test
    fun `contract——data class 只构造不算 producer，gateway 内构造才触发 stale debt`() {
        val path = "src/main/kotlin/example/DataClassReferences.kt"
        val tree = SourceTree(
            mapOf(
                EVENT_PATH to "data class DataEvent(val value: String = \"x\") : ForgeLocalEvent",
                REDUCER_PATH to reducerOf("is DataEvent -> session"),
                path to """
                    package example
                    val constructedOnly = DataEvent()
                    val unrelated = other.beginExecution(DataEvent())
                    // EMISSION_ANCHOR
                """.trimIndent(),
            ),
        )
        val policy = debtPolicy("DataEvent")
        val report = analyze(tree, policy)
        assertEquals(emptyList(), report.facts.producers["DataEvent"].orEmpty())
        assertEquals(emptySet(), report.violations)

        val emitted = tree.replaceExactlyOnce(path, "// EMISSION_ANCHOR", "sink.ingest(DataEvent())")
        val emittedReport = analyze(emitted, policy)
        assertEquals(listOf(SourceLocation(path, 4)), emittedReport.facts.producers["DataEvent"])
        assertEquals(setOf<Violation>(Violation.StaleAllowlist("DataEvent")), emittedReport.violations)
    }

    @Test
    fun `contract——SessionPlan 专用 beginExecution 同时识别 named 与 positional`() {
        val namedPath = "src/main/kotlin/example/RunProfile.kt"
        val positionalPath = "src/main/kotlin/example/ProjectService.kt"
        val key = VariantKey("SessionPlanEvent", EventKind.LOCAL)
        val tree = SourceTree(
            mapOf(
                EVENT_PATH to "data class SessionPlanEvent(val value: String = \"x\") : ForgeLocalEvent",
                REDUCER_PATH to reducerOf("is SessionPlanEvent -> session"),
                namedPath to "projectService.beginExecution(plan = SessionPlanEvent())",
                positionalPath to "beginExecution(SessionPlanEvent())",
                "src/main/kotlin/example/Other.kt" to "other.beginExecution(SessionPlanEvent())",
            ),
        )
        val report = analyze(tree, Policy(setOf(key), emptyMap()))
        assertEquals(
            listOf(SourceLocation(positionalPath, 1), SourceLocation(namedPath, 1)),
            report.facts.producers["SessionPlanEvent"],
        )
        assertEquals(emptySet(), report.violations)
    }

    @Test
    fun `contract——canonical universe 漏一个必须报告精确 missing`() {
        val known = VariantKey("KnownEvent", EventKind.CLI)
        val extra = VariantKey("ExtraEvent", EventKind.CLI)
        val tree = SourceTree(
            mapOf(
                EVENT_PATH to "data class KnownEvent() : ForgeCliEvent",
                REDUCER_PATH to reducerOf("is KnownEvent -> session"),
                "src/main/kotlin/example/Parser.kt" to "val type = KnownEvent::class.java",
            ),
        )
        val report = analyze(tree, Policy(setOf(known, extra), emptyMap()))
        assertEquals(setOf(known), report.facts.variants.keys, "fixture 正控：scanner 应确实只发现 KnownEvent")
        assertEquals(
            setOf<Violation>(Violation.UniverseMismatch(missing = setOf(extra), unexpected = emptySet())),
            report.violations,
        )
    }

    @Test
    fun `contract——注释与普通三引号字符字符串中的 event 名都不算 producer`() {
        val path = "src/main/kotlin/example/TextOnly.kt"
        val tree = localObjectFixture(
            path,
            """
            package example
            // DebtEvent
            /* DebtEvent */
            val normal = "DebtEvent"
            val triple = """ + "\"\"\"DebtEvent\"\"\"" + """
            val char = 'D'
            """.trimIndent(),
        )
        val report = analyze(tree, debtPolicy())
        assertEquals(emptyList(), report.facts.producers["DebtEvent"].orEmpty())
        assertEquals(emptySet(), report.violations)
        assertTrue(tree.text(path).contains("DebtEvent"), "fixture 正控：原始文本必须真的包含 event 名")
    }

    @Test
    fun `production mutation——重新 allowlist 已接线 object 必须触发 StaleAllowlist`() {
        val tree = SourceTree.fromPluginRoot(locatePluginDir())
        val base = analyze(tree, PRODUCTION_POLICY)
        assertEquals(emptySet(), base.violations, "生产基线必须先全绿")

        val path = "src/main/kotlin/com/hangox/intellij/forge/deploy/ForgeOnlineDeploymentOrchestrator.kt"
        val expected = tree.text(path).lines().mapIndexedNotNull { index, line ->
            if (line.contains("sink.ingest(LocalExecutionCanceledEvent)")) SourceLocation(path, index + 1) else null
        }
        assertTrue(expected.isNotEmpty(), "mutation 正控：生产源码必须有 LocalExecutionCanceledEvent emission")

        val policy = PRODUCTION_POLICY.copy(
            knownZeroProducers = PRODUCTION_POLICY.knownZeroProducers + (
                "LocalExecutionCanceledEvent" to ProducerDebt(
                    "mutation：故意把已接线事件放回 allowlist",
                    "contract test",
                )
            ),
        )
        val report = analyze(tree, policy)
        assertEquals(expected, report.facts.producers["LocalExecutionCanceledEvent"])
        assertEquals(
            setOf<Violation>(Violation.StaleAllowlist("LocalExecutionCanceledEvent")),
            report.violations,
        )
    }

    @Test
    fun `production mutation——移除专用 reducer branch 必须触发 MissingReducerBranch`() {
        val tree = SourceTree.fromPluginRoot(locatePluginDir())
        val mutated = tree.replaceExactlyOnce(
            REDUCER_PATH,
            "    is LocalCancelRequestedEvent -> session.copy(jobId = event.jobId, localCancelRequested = true)",
            "    // mutation：故意移除 LocalCancelRequestedEvent 专用 reducer branch",
        )
        val report = analyze(mutated, PRODUCTION_POLICY)
        assertEquals(emptyList(), report.facts.reducerBranches["LocalCancelRequestedEvent"].orEmpty())
        assertEquals(
            setOf<Violation>(Violation.MissingReducerBranch("LocalCancelRequestedEvent")),
            report.violations,
        )
    }

    private fun localObjectFixture(path: String, referenceText: String): SourceTree = SourceTree(
        mapOf(
            EVENT_PATH to "data object DebtEvent : ForgeLocalEvent",
            REDUCER_PATH to reducerOf("is DebtEvent -> session"),
            path to referenceText,
        ),
    )

    private fun debtPolicy(name: String = "DebtEvent"): Policy = Policy(
        canonicalVariants = setOf(VariantKey(name, EventKind.LOCAL)),
        knownZeroProducers = mapOf(name to ProducerDebt("synthetic debt", "contract test")),
    )

    private fun reducerOf(branch: String): String =
        """
        private fun applyEvent(session: SessionState, event: ForgeEvent): SessionState = when (event) {
            $branch
        }
        private fun terminalToStatus(value: Any) = value
        """.trimIndent()

    private fun analyze(tree: SourceTree, policy: Policy): Report {
        val variants = parseVariants(EVENT_PATH, tree.text(EVENT_PATH)).associateBy { it.key }
        val reducerText = tree.text(REDUCER_PATH)
        val reducerBranches = variants.keys.associate { key ->
            key.name to findReducerBranches(REDUCER_PATH, reducerText, key.name)
        }
        val producers = variants.values.associate { variant ->
            variant.key.name to findProducers(tree, variant)
        }
        val catchAll = findReducerCatchAll(REDUCER_PATH, reducerText)
        val facts = Facts(
            variants = variants.mapValues { it.value.declaration },
            reducerBranches = reducerBranches,
            producers = producers,
            reducerCatchAll = catchAll,
        )

        val violations = linkedSetOf<Violation>()
        val discovered = variants.keys
        val missing = policy.canonicalVariants - discovered
        val unexpected = discovered - policy.canonicalVariants
        if (missing.isNotEmpty() || unexpected.isNotEmpty()) {
            violations += Violation.UniverseMismatch(missing, unexpected)
        }
        if (catchAll.isNotEmpty()) violations += Violation.CatchAllReducerBranch(catchAll)

        for (key in discovered) {
            if (reducerBranches[key.name].orEmpty().isEmpty()) {
                violations += Violation.MissingReducerBranch(key.name)
            }
            if (key.kind == EventKind.LOCAL) {
                val eventProducers = producers[key.name].orEmpty()
                val debt = policy.knownZeroProducers[key.name]
                when {
                    eventProducers.isEmpty() && debt == null -> violations += Violation.MissingProducer(key.name)
                    eventProducers.isNotEmpty() && debt != null -> violations += Violation.StaleAllowlist(key.name)
                }
            }
        }
        val unknownDebts = policy.knownZeroProducers.keys - policy.canonicalVariants.map { it.name }.toSet()
        if (unknownDebts.isNotEmpty()) violations += Violation.UnknownAllowlistEntries(unknownDebts)
        return Report(facts, violations)
    }

    private fun parseVariants(path: String, text: String): List<EventVariant> {
        val lines = text.lines()
        val variants = mutableListOf<EventVariant>()
        val objectPattern = Regex("""^\s*data\s+object\s+([A-Za-z0-9_]+)\s*:\s*(ForgeCliEvent|ForgeLocalEvent)\b""")
        val classPattern = Regex("""^\s*data\s+class\s+([A-Za-z0-9_]+)\b""")
        val kindPattern = Regex(""":\s*(ForgeCliEvent|ForgeLocalEvent)\b""")

        var index = 0
        while (index < lines.size) {
            val line = lines[index]
            val objectMatch = objectPattern.find(line)
            if (objectMatch != null) {
                variants += EventVariant(
                    key = VariantKey(objectMatch.groupValues[1], EventKind.fromSupertype(objectMatch.groupValues[2])),
                    declaration = SourceLocation(path, index + 1),
                    dataObject = true,
                )
                index++
                continue
            }
            val classMatch = classPattern.find(line)
            if (classMatch == null) {
                index++
                continue
            }
            val declaration = StringBuilder(line)
            var end = index
            var parenthesisDepth = line.count { it == '(' } - line.count { it == ')' }
            while (parenthesisDepth > 0 && end + 1 < lines.size && end - index < 80) {
                end++
                val nextLine = lines[end]
                declaration.append('\n').append(nextLine)
                parenthesisDepth += nextLine.count { it == '(' } - nextLine.count { it == ')' }
            }
            kindPattern.find(declaration)?.let { kindMatch ->
                variants += EventVariant(
                    key = VariantKey(classMatch.groupValues[1], EventKind.fromSupertype(kindMatch.groupValues[1])),
                    declaration = SourceLocation(path, index + 1),
                    dataObject = false,
                )
            }
            index = end + 1
        }
        return variants.distinctBy { it.key }
    }

    private fun findReducerBranches(path: String, text: String, variantName: String): List<SourceLocation> {
        val lines = maskNonCode(text).lines()
        val range = reducerRange(lines)
        val pattern = Regex("""\bis\s+${Regex.escape(variantName)}\b""")
        return range.filter { pattern.containsMatchIn(lines[it]) }.map { SourceLocation(path, it + 1) }
    }

    private fun findReducerCatchAll(path: String, text: String): List<SourceLocation> {
        val lines = maskNonCode(text).lines()
        return reducerRange(lines)
            .filter { Regex("""\belse\s*->""").containsMatchIn(lines[it]) }
            .map { SourceLocation(path, it + 1) }
    }

    private fun reducerRange(lines: List<String>): IntRange {
        val start = lines.indexOfFirst { it.startsWith("private fun applyEvent(") }
        val end = lines.indexOfFirst { it.startsWith("private fun terminalToStatus(") }
        check(start >= 0 && end > start) { "无法定位 ForgeReducer.applyEvent 边界" }
        return start until end
    }

    private fun findProducers(tree: SourceTree, variant: EventVariant): List<SourceLocation> {
        return tree.units.flatMap { (path, text) ->
            if (!path.startsWith("src/main/kotlin/") || path == EVENT_PATH || path == REDUCER_PATH) {
                return@flatMap emptyList()
            }
            val masked = maskNonCode(text)
            val names = listOf(variant.key.name) // alias import 暂不支持，见类注释。
            val patterns = when (variant.key.kind) {
                EventKind.CLI -> names.map { name -> Regex("""\b${Regex.escape(name)}::class\.java\b""") }
                EventKind.LOCAL -> {
                    val directGateways = names.map { name ->
                        val namedArgument = "(?:[A-Za-z_][A-Za-z0-9_]*\\s*=\\s*)?"
                        val eventExpression = if (variant.dataObject) {
                            "${Regex.escape(name)}\\b"
                        } else {
                            "${Regex.escape(name)}\\s*\\("
                        }
                        Regex("""\b(?:ingest|onEvent|emit)\s*\(\s*$namedArgument$eventExpression""")
                    }
                    if (variant.key.name == "SessionPlanEvent") {
                        directGateways + Regex(
                            """(?:\bprojectService\.beginExecution|(?<![A-Za-z0-9_.])beginExecution)\s*\(\s*(?:plan\s*=\s*)?SessionPlanEvent\s*\(""",
                        )
                    } else {
                        directGateways
                    }
                }
            }
            patterns.flatMap { pattern ->
                pattern.findAll(masked).mapNotNull { match ->
                    val line = masked.lineNumberAt(match.range.first)
                    val sourceLine = text.lines().getOrNull(line - 1)?.trimStart().orEmpty()
                    if (sourceLine.startsWith("import ") || sourceLine.startsWith("package ")) null
                    else SourceLocation(path, line)
                }.toList()
            }
        }.distinct().sortedWith(compareBy(SourceLocation::path, SourceLocation::line))
    }

    /** 保留换行和字符位置，只遮蔽注释/字符串/字符字面量。 */
    private fun maskNonCode(text: String): String {
        val out = StringBuilder(text.length)
        var index = 0
        var state = LexState.CODE
        var blockDepth = 0
        var escaped = false
        while (index < text.length) {
            val char = text[index]
            val next = text.getOrNull(index + 1)
            val next2 = text.getOrNull(index + 2)
            when (state) {
                LexState.CODE -> when {
                    char == '/' && next == '/' -> {
                        out.append("  "); index += 2; state = LexState.LINE_COMMENT
                    }
                    char == '/' && next == '*' -> {
                        out.append("  "); index += 2; blockDepth = 1; state = LexState.BLOCK_COMMENT
                    }
                    char == '"' && next == '"' && next2 == '"' -> {
                        out.append("   "); index += 3; state = LexState.TRIPLE_STRING
                    }
                    char == '"' -> {
                        out.append(' '); index++; escaped = false; state = LexState.STRING
                    }
                    char == '\'' -> {
                        out.append(' '); index++; escaped = false; state = LexState.CHAR
                    }
                    else -> {
                        out.append(char); index++
                    }
                }
                LexState.LINE_COMMENT -> {
                    out.append(if (char == '\n') '\n' else ' '); index++
                    if (char == '\n') state = LexState.CODE
                }
                LexState.BLOCK_COMMENT -> when {
                    char == '/' && next == '*' -> {
                        out.append("  "); index += 2; blockDepth++
                    }
                    char == '*' && next == '/' -> {
                        out.append("  "); index += 2; blockDepth--
                        if (blockDepth == 0) state = LexState.CODE
                    }
                    else -> {
                        out.append(if (char == '\n') '\n' else ' '); index++
                    }
                }
                LexState.TRIPLE_STRING -> if (char == '"' && next == '"' && next2 == '"') {
                    out.append("   "); index += 3; state = LexState.CODE
                } else {
                    out.append(if (char == '\n') '\n' else ' '); index++
                }
                LexState.STRING, LexState.CHAR -> {
                    out.append(if (char == '\n') '\n' else ' '); index++
                    if (escaped) escaped = false
                    else if (char == '\\') escaped = true
                    else if ((state == LexState.STRING && char == '"') || (state == LexState.CHAR && char == '\'')) {
                        state = LexState.CODE
                    }
                }
            }
        }
        return out.toString()
    }

    private fun String.lineNumberAt(offset: Int): Int = take(offset).count { it == '\n' } + 1
    private fun List<SourceLocation>.renderLocations(): String =
        if (isEmpty()) "<missing>" else joinToString(", ") { it.render() }
    private fun SourceLocation.render(): String = if (line > 0) "$path:$line" else path

    private fun locatePluginDir(): File {
        var current: File? = File(".").absoluteFile
        while (current != null) {
            if (File(current, EVENT_PATH).isFile) return current
            current = current.parentFile
        }
        error("找不到 android-studio-plugin 根目录")
    }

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
                val units = Files.walk(root.resolve("src/main/kotlin")).use { paths ->
                    paths.filter { Files.isRegularFile(it) && it.toString().endsWith(".kt") }
                        .toList()
                        .associate { path -> root.relativize(path).toString() to Files.readString(path) }
                }
                return SourceTree(units)
            }
        }
    }

    private data class Policy(
        val canonicalVariants: Set<VariantKey>,
        val knownZeroProducers: Map<String, ProducerDebt>,
    )
    private data class Facts(
        val variants: Map<VariantKey, SourceLocation>,
        val reducerBranches: Map<String, List<SourceLocation>>,
        val producers: Map<String, List<SourceLocation>>,
        val reducerCatchAll: List<SourceLocation>,
    )
    private data class Report(val facts: Facts, val violations: Set<Violation>)
    private data class EventVariant(val key: VariantKey, val declaration: SourceLocation, val dataObject: Boolean)
    private data class VariantKey(val name: String, val kind: EventKind)
    private data class SourceLocation(val path: String, val line: Int)
    private data class ProducerDebt(val reason: String, val expectedOwner: String)

    private sealed interface Violation {
        data class UniverseMismatch(val missing: Set<VariantKey>, val unexpected: Set<VariantKey>) : Violation
        data class MissingReducerBranch(val variant: String) : Violation
        data class MissingProducer(val variant: String) : Violation
        data class StaleAllowlist(val variant: String) : Violation
        data class CatchAllReducerBranch(val locations: List<SourceLocation>) : Violation
        data class UnknownAllowlistEntries(val names: Set<String>) : Violation
    }

    private enum class EventKind {
        CLI,
        LOCAL,
        ;
        companion object {
            fun fromSupertype(supertype: String): EventKind = when (supertype) {
                "ForgeCliEvent" -> CLI
                "ForgeLocalEvent" -> LOCAL
                else -> error("未知 Event supertype：$supertype")
            }
        }
    }
    private enum class LexState { CODE, LINE_COMMENT, BLOCK_COMMENT, STRING, TRIPLE_STRING, CHAR }

    private companion object {
        const val EVENT_PATH = "src/main/kotlin/com/hangox/intellij/forge/model/ForgeEvent.kt"
        const val REDUCER_PATH = "src/main/kotlin/com/hangox/intellij/forge/model/ForgeReducer.kt"

        val PRODUCTION_POLICY = Policy(
            canonicalVariants = setOf(
                VariantKey("SessionStartedEvent", EventKind.CLI),
                VariantKey("ContextEvent", EventKind.CLI),
                VariantKey("JobSubmittedEvent", EventKind.CLI),
                VariantKey("RunnerAllocatedEvent", EventKind.CLI),
                VariantKey("StatusEvent", EventKind.CLI),
                VariantKey("QueueEvent", EventKind.CLI),
                VariantKey("UncertainEvent", EventKind.CLI),
                VariantKey("SyncCompletedEvent", EventKind.CLI),
                VariantKey("ExecutionStatsEvent", EventKind.CLI),
                VariantKey("LogEvent", EventKind.CLI),
                VariantKey("HookStepStartedEvent", EventKind.CLI),
                VariantKey("HookStepFinishedEvent", EventKind.CLI),
                VariantKey("ArtifactStartedEvent", EventKind.CLI),
                VariantKey("ArtifactCompletedEvent", EventKind.CLI),
                VariantKey("WarningEvent", EventKind.CLI),
                VariantKey("ErrorEvent", EventKind.CLI),
                VariantKey("CompletedEvent", EventKind.CLI),
                VariantKey("DeviceStepResultEvent", EventKind.LOCAL),
                VariantKey("DebugResultEvent", EventKind.LOCAL),
                VariantKey("DebugSuspendEnrichEvent", EventKind.LOCAL),
                VariantKey("SessionPlanEvent", EventKind.LOCAL),
                VariantKey("RecoveryJobAnchoredEvent", EventKind.LOCAL),
                VariantKey("LocalExecutionCanceledEvent", EventKind.LOCAL),
                VariantKey("LocalExecutionFailedEvent", EventKind.LOCAL),
                VariantKey("DeploymentSkippedByUserEvent", EventKind.LOCAL),
                VariantKey("LocalCancelRequestedEvent", EventKind.LOCAL),
                VariantKey("RemoteCancelUnconfirmedEvent", EventKind.LOCAL),
            ),
            knownZeroProducers = mapOf(
                "DeploymentSkippedByUserEvent" to ProducerDebt(
                    "④b APK chooser 取消预留；无 chooser 时不可达；" +
                        "④b 接线后此项会自动报红，届时删除本行",
                    "④b APK chooser",
                ),
            ),
        )
    }
}
