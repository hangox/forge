package com.hangox.intellij.forge

import com.intellij.openapi.application.ApplicationManager
import com.intellij.openapi.project.Project
import com.intellij.openapi.startup.ProjectActivity
import java.util.concurrent.atomic.AtomicInteger

/**
 * T3 Phase 0 触发点：项目打开时，仅在外部 supervisor 显式传入两个审计启动属性时，
 * 读取配置/目标/variant/debugger 关键事实并写入 plugin-events.ndjson。
 *
 * variant/debugger 依赖 GradleAndroidModel（sync 完成后才有），而 StartupActivity 在
 * 项目打开时早于 sync；因此项目打开先记一轮，再在后台按秒重试直到 model 可读或超时。
 * recordAllFacts 自带签名去重，重试不会把同一条事实反复刷进文件。
 * 纯 platform API，避免依赖 gradle-plugin 的运行时类（插件类加载器看不到它）。
 * 未传入属性时零副作用——不实例化任何业务状态，普通产品运行不受影响。
 */
class ForgePhase0StartupActivity : ProjectActivity {
    override suspend fun execute(project: Project) {
        val writer = PluginAuditWriter.fromSystemProperties() ?: return

        runCatching {
            // 强制实例化 project service，补上 T2 发现的懒加载缺口：project_service_started 必须真实落盘。
            project.getService(ForgeProjectService::class.java)
            val probe = project.getService(ForgePhase0Probe::class.java)
            probe.recordAllFacts(writer)
            retryUntilModelReady(project, probe, writer)
        }.onFailure { error ->
            com.intellij.openapi.diagnostic.Logger.getInstance(ForgePhase0StartupActivity::class.java)
                .warn("Forge Phase 0 事实读取失败", error)
        }
    }

    /** 后台轮询最多 120 秒，等 GradleAndroidModel 就绪后补记 variant/debugger 事实。 */
    private fun retryUntilModelReady(project: Project, probe: ForgePhase0Probe, writer: PluginAuditWriter) {
        val attempts = AtomicInteger(0)
        ApplicationManager.getApplication().executeOnPooledThread {
            while (attempts.incrementAndGet() <= 120) {
                if (project.isDisposed) return@executeOnPooledThread
                runCatching { probe.recordAllFacts(writer) }
                if (probe.modelReady()) return@executeOnPooledThread
                Thread.sleep(1000)
            }
        }
    }
}
