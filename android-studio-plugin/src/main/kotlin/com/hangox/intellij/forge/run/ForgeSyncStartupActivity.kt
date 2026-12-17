package com.hangox.intellij.forge.run

import com.intellij.openapi.project.Project
import com.intellij.openapi.startup.ProjectActivity

/**
 * 无条件实例化 [ForgeRunConfigSyncListener]，使其在项目第一次 Gradle Sync 前就完成订阅。
 *
 * 历史：T2 曾因 project service 惰性加载导致审计 service 永不启动，靠 StartupActivity 显式 getService 修复。
 * T10 新增的 SyncListener 仅在 plugin.xml 注册却没有任何自然 getService 入口，导致其 init 的 GradleSync
 * 订阅从未建立，`Forge • <module>` 自动配置在真实项目中从未生成。不能复用 ForgePhase0StartupActivity：
 * 后者在未启用 E2E audit 时刻意早退，普通产品路径不会执行。将实例化写在 listener 相邻的无早退入口，避免
 * 下一个新增惰性 project service 时再次只登记不启动。
 */
class ForgeSyncStartupActivity : ProjectActivity {
    override suspend fun execute(project: Project) {
        project.getService(ForgeRunConfigSyncListener::class.java)
    }
}
