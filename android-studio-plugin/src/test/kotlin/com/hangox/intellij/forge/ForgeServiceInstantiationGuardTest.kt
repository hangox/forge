package com.hangox.intellij.forge

import java.io.File
import java.nio.file.Files
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertTrue
import kotlin.test.fail

/**
 * 惰性 IntelliJ service 守卫：注册（plugin.xml 或 @Service）不等于实例化。输出完整原始清单而非只输出
 * “全部通过”，让 service 来源、扫描范围和实例化位置可复核；未找到入口必须 fail-loud。
 */
class ForgeServiceInstantiationGuardTest {
    @Test
    fun `所有 XML 或 Service 注解注册的 service 都必须有显式实例化入口`() {
        val pluginDir = locatePluginDir()
        val sourceFiles = Files.walk(pluginDir.toPath().resolve("src/main/kotlin"))
            .filter { Files.isRegularFile(it) && it.toString().endsWith(".kt") }
            .toList()
        val sourceText = sourceFiles.associate { it to Files.readString(it) }

        val xmlServices = xmlServices(File(pluginDir, "src/main/resources/META-INF/plugin.xml"))
        val annotatedServices = sourceText.flatMap { (path, text) -> annotatedServices(path.toString(), text) }
        val registrations = linkedMapOf<String, MutableSet<String>>()
        xmlServices.forEach { registrations.getOrPut(it) { linkedSetOf() } += "XML" }
        annotatedServices.forEach { registrations.getOrPut(it) { linkedSetOf() } += "@Service" }

        // 先打印不经过判定的原始事实，防“扫描到 0 个”与“全部有入口”在输出上同形。
        println("=== Forge service instantiation guard: raw inventory ===")
        println("pluginDir=${pluginDir.absolutePath}")
        println("XML services (${xmlServices.size})=${xmlServices.sorted()}")
        println("@Service services (${annotatedServices.size})=${annotatedServices.sorted()}")
        assertTrue(
            "com.hangox.intellij.forge.cli.ForgeCliHealthService" in annotatedServices,
            "注解扫描必须看到 ForgeCliHealthService；否则只扫 plugin.xml 的探针已失效",
        )
        assertEquals(
            setOf("XML", "@Service"),
            registrations["com.hangox.intellij.forge.recovery.ForgeSessionRecoveryService"]?.toSet(),
            "@Service→@State→class 形态的 RecoveryService 必须同时被 XML 与注解路径识别",
        )
        // 第三种注册形态的正控：纯 @Service + @State、**没有 XML 兜底**。
        //
        // 为什么必须显式钉住它：本测试遍历的 universe 就是扫描器自己产出的 registrations——
        // 如果扫描器漏掉一个「只有注解、没有 XML」的 service，它既不在 annotatedServices、
        // 也不在 XML 那一半，于是**守卫根本不知道它存在**、不会检查它，主断言照样绿。
        // Health（@Service 紧贴 class）与 Recovery（有 XML 兜底）都覆盖不到这个形态。
        assertEquals(
            setOf("@Service"),
            registrations["com.hangox.intellij.forge.cli.ForgeCliSettingsService"]?.toSet(),
            "纯 @Service+@State（无 XML）形态的 ForgeCliSettingsService 必须被注解扫描看到；" +
                "漏掉它时守卫会静默失明——它不在 XML 那一半，没有任何东西会替它报警",
        )

        val points = registrations.keys.associateWith { service -> instantiationPoints(service, sourceText) }
        points.forEach { (service, locations) -> println("$service -> $locations") }
        val missing = points.filterValues { it.isEmpty() }
        if (missing.isNotEmpty()) {
            fail("惰性 service 无显式实例化入口：${missing.keys.sorted()}；注册来源=${missing.mapValues { registrations[it.key] }}")
        }
    }

    @Test
    fun `正控——自然注解顺序的 light service 被扫描且泛型 service 入口被识别`() {
        val source = """
            package synthetic

            @Service(Service.Level.PROJECT)
            @State(name = "Synthetic")
            @Storage("synthetic.xml")
            class NaturalLightService

            fun access(project: Project) = project.service<NaturalLightService>()
        """.trimIndent()
        val service = "synthetic.NaturalLightService"
        assertEquals(listOf(service), annotatedServices("Synthetic.kt", source), "@Service→@State→@Storage→class 必须被识别")
        assertTrue(
            instantiationPoints(service, mapOf(java.nio.file.Path.of("Synthetic.kt") to source)).isNotEmpty(),
            "project.service<T>() 必须被认作显式实例化入口",
        )

        val withoutEntry = source.substringBefore("fun access")
        assertTrue(
            instantiationPoints(service, mapOf(java.nio.file.Path.of("Synthetic.kt") to withoutEntry)).isEmpty(),
            "没有实例化点的自然注解 light service 必须落入缺失集合",
        )
    }

    private fun locatePluginDir(): File {
        var current: File? = File(".").absoluteFile
        while (current != null) {
            if (File(current, "src/main/resources/META-INF/plugin.xml").isFile) return current
            current = current.parentFile
        }
        error("找不到 android-studio-plugin 根目录")
    }

    private fun xmlServices(pluginXml: File): List<String> {
        val xml = pluginXml.readText()
        return Regex("<(?:projectService|applicationService)\\b[^>]*(?:serviceImplementation|serviceInterface)=\\\"([^\\\"]+)\\\"")
            .findAll(xml)
            .map { it.groupValues[1] }
            .toList()
    }

    private fun annotatedServices(path: String, text: String): List<String> {
        val packageName = Regex("(?m)^package\\s+([A-Za-z0-9_.]+)").find(text)?.groupValues?.get(1) ?: return emptyList()
        // 注解参数可嵌套（@State(storages=[Storage(...)] )），正则不能可靠地平衡括号。以每个 @Service
        // 为锚，取其后最近的 class：允许 @State/@Storage 等任意中间注解，同时不把自然写法静默漏掉。
        val classNames = Regex("@Service(?:\\([^\\n]*\\))?")
            .findAll(text)
            .mapNotNull { service ->
                Regex("\\bclass\\s+([A-Za-z0-9_]+)")
                    .find(text.substring(service.range.last + 1))
                    ?.groupValues
                    ?.get(1)
            }
            .toList()
        return classNames.map { "$packageName.$it" }
    }

    private fun instantiationPoints(serviceFqn: String, sources: Map<java.nio.file.Path, String>): List<String> {
        val simple = serviceFqn.substringAfterLast('.')
        val patterns = listOf(
            Regex("getService\\(\\s*$simple::class\\.java\\s*\\)"),
            Regex("$simple\\.getInstance\\("),
            // Kotlin 扩展入口：project.service<Foo>() / service<Foo>()，与字面 getService 同样是显式实例化。
            Regex("(?:[A-Za-z0-9_]+\\.)?service\\s*<\\s*$simple\\s*>\\s*\\("),
        )
        return sources.flatMap { (path, text) ->
            patterns.filter { it.containsMatchIn(text) }.map { path.fileName.toString() }
        }.distinct()
    }
}
