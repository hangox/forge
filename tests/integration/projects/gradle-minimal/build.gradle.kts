// 见 docs/testing/04-集成测试.md §5.2「真 Gradle executor」。
// forgeFixture 任务只做一件事：把 marker 写到 build/ 目录下，
// 用来证明「真实 ./gradlew（而非 sh gradlew）在容器内、以非 root 用户执行」这条链路整体可用。
tasks.register("forgeFixture") {
    group = "forge"
    description = "写出 build/forge-marker.txt，供集成测试断言 Gradle executor 是否真的跑通"

    val markerFile = layout.buildDirectory.file("forge-marker.txt")
    outputs.file(markerFile)

    doLast {
        val file = markerFile.get().asFile
        file.parentFile.mkdirs()
        file.writeText(
            "forgeFixture ok\n" +
                "gradle.version=${gradle.gradleVersion}\n" +
                "java.version=${System.getProperty("java.version")}\n" +
                "user.name=${System.getProperty("user.name")}\n"
        )
        println("forgeFixture: wrote ${file.absolutePath}")
    }
}
