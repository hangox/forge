package com.hangox.intellij.forge

import com.intellij.testFramework.fixtures.CodeInsightTestFixture
import com.intellij.testFramework.fixtures.IdeaTestFixtureFactory

/** 使用真实平台项目。通过组合复用夹具，避免 Vintage 把 Jupiter 用例再当成无方法的 JUnit 3 测试。 */
internal fun withPlatformFixture(body: CodeInsightTestFixture.() -> Unit) {
    val factory = IdeaTestFixtureFactory.getFixtureFactory()
    val fixture = factory.createCodeInsightFixture(factory.createLightFixtureBuilder("Forge").fixture)
    fixture.setUp()
    try {
        fixture.body()
    } finally {
        fixture.tearDown()
    }
}
