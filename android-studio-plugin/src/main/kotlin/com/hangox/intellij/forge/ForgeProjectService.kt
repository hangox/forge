package com.hangox.intellij.forge

import com.hangox.intellij.forge.model.EMPTY_SNAPSHOT
import com.hangox.intellij.forge.model.ForgeEvent
import com.hangox.intellij.forge.model.ForgeSnapshot
import com.hangox.intellij.forge.model.RecoveryJobAnchoredEvent
import com.hangox.intellij.forge.model.ScopedForgeEvent
import com.hangox.intellij.forge.model.SessionPlanEvent
import com.hangox.intellij.forge.model.reduce
import com.intellij.openapi.Disposable
import com.intellij.openapi.components.Service
import com.intellij.openapi.diagnostic.Logger
import com.intellij.openapi.project.Project
import java.nio.file.Path
import java.util.concurrent.CopyOnWriteArrayList
import java.util.concurrent.atomic.AtomicLong

/**
 * Forge 项目级状态入口（T2 骨架 → T8 接入 reducer / snapshot / 子进程管理）。
 *
 * ⚠️ 构造器必须保持 `(project: Project)` 单参——IntelliJ 的 projectService 用它实例化，默认参数
 * 不会生成 `(Project)` 单参构造器（除非 @JvmOverloads）。因此 processManager / auditWriter 作为
 * 类体内字段初始化，而不是构造参数；T8 的可测逻辑全部下沉到纯类（ForgeReducer / 解析器 /
 * consumeLines），本类只做接线。
 *
 * - 持有当前 [ForgeSnapshot]（不可变，版本单调递增），UI 经 [snapshot]/[addListener] 观察。
 * - [ExecutionEventSink] 是事件唯一入口：CLI NDJSON 事件和插件本地事实（设备/Debug/取消）都带
 *   单次 execution generation 喂给纯 reducer；快照版本变化时写 `snapshot_changed` 审计事件（带
 *   snapshotVersion，供 black-box 截图关联到 reducer 类画面，10-测试与验收 §1.9）。
 * - [startSession] 用 [ForgeCliProcessManager] 启动 forge CLI 子进程，逐行解析 stdout 后经
 *   generation-bound sink 进入 reducer。真实 forge 二进制不在 T8 单测范围（T10/T17 才起 fake CLI /
 *   sandbox）。
 */
fun interface ForgeLocalExecutionController {
    fun cancelAndAwaitTermination(): java.util.concurrent.CompletionStage<Unit>
}

class ForgePreviousLocalExecutionActiveException(message: String) : IllegalStateException(message)

@Service(Service.Level.PROJECT)
class ForgeProjectService(
    val project: Project,
) : Disposable {
    private val processManager = ForgeCliProcessManager()
    private val auditWriter: PluginAuditWriter? = PluginAuditWriter.fromSystemProperties()

    @Volatile
    private var currentSnapshot: ForgeSnapshot = EMPTY_SNAPSHOT

    /** 每次 Run / recovery attach 的单调 execution generation；旧 controller 的回调不得写入新会话。 */
    private val nextExecutionGeneration = AtomicLong(0)

    /** project 级本地副作用 owner；新 generation / project dispose 都必须取消上一轮设备 worker。 */
    private var currentLocalExecutionController: ForgeLocalExecutionController? = null

    /** 单次执行暴露给 CLI/部署/Debug 的最小能力；不暴露 generation，更不能构造可写入 service 的实例。 */
    interface ExecutionEventSink {
        fun ingest(event: ForgeEvent)
        fun currentSession(): com.hangox.intellij.forge.model.SessionState?
    }

    /**
     * 唯一能把事件写进本 service 的 sink 实现。Kotlin 的 inner private constructor 不允许 outer 调用，
     * 因此用公开接口 + 私有实现收口：调用方只能取得 [beginExecution] 返回的接口，不能伪造 owner/generation。
     */
    private inner class BoundExecutionEventSink(
        private val executionGeneration: Long,
    ) : ExecutionEventSink {
        override fun ingest(event: ForgeEvent) {
            ingestScoped(ScopedForgeEvent(executionGeneration, event))
        }

        /** 旧 handler 在新 Run 已开始后只能看到 null，绝不能对新 job 执行 Stop/cancel。 */
        override fun currentSession(): com.hangox.intellij.forge.model.SessionState? = synchronized(this@ForgeProjectService) {
            currentSnapshot.session?.takeIf { it.plan.executionGeneration == executionGeneration }
        }
    }

    /** 上次已持久化的 jobId；新 jobId 锚定（或换 job）时才落盘，避免每个事件都写 XML。 */
    @Volatile
    private var lastPersistedJobId: String? = null

    private val listeners = CopyOnWriteArrayList<(ForgeSnapshot) -> Unit>()

    init {
        runCatching {
            auditWriter?.emit(PluginAuditEvent.PROJECT_SERVICE_STARTED)
        }.onFailure { error ->
            LOG.warn("Forge E2E 审计 writer 初始化或写入失败；普通插件运行继续", error)
        }
    }

    /** 当前不可变快照（T10/T11 UI 消费）。 */
    fun snapshot(): ForgeSnapshot = currentSnapshot

    /** 注册快照变化监听。返回一个取消注册的 runnable（ListenerDisposable 的轻量替代）。 */
    fun addListener(listener: (ForgeSnapshot) -> Unit): () -> Unit {
        listeners.add(listener)
        return { listeners.remove(listener) }
    }

    /**
     * 开始一次普通 Run。先把带 generation 的计划同步写入 reducer，再把唯一 sink 交给 CLI / 本地任务；
     * 因此 Run #2 的计划先于 CLI jobId 到达时，Run #1 的任何迟到回调也没有机会写入 Run #2。
     */
    @Synchronized
    fun beginExecution(
        plan: SessionPlanEvent,
        localExecutionController: ForgeLocalExecutionController? = null,
    ): ExecutionEventSink {
        rejectIfPreviousLocalExecutionStillActive()
        currentLocalExecutionController = localExecutionController
        val generation = nextExecutionGeneration.incrementAndGet()
        val sink: ExecutionEventSink = BoundExecutionEventSink(generation)
        sink.ingest(plan.copy(executionGeneration = generation))
        return sink
    }

    /**
     * 事件唯一入口：只能由 [ExecutionEventSink] 传入带 generation 的事实。reducer 拒绝 stale event 时
     * version 不变，这里也不会写审计或通知 UI。终态去重仍由 reducer 决定。
     */
    @Synchronized
    private fun ingestScoped(event: ScopedForgeEvent) {
        val step = reduce(currentSnapshot, event)
        val before = currentSnapshot
        currentSnapshot = step.snapshot

        // version 仍只表示会话事实变化，避免高频 LogEvent 让 snapshot_changed 审计无界膨胀；但 UI 的
        // listener 必须观察整个快照内容，recentEvents 新增 Log/Warning/Error 也要刷新 Logs Tab。
        if (step.snapshot.version != before.version) {
            auditWriter?.emit(
                PluginAuditEvent.SNAPSHOT_CHANGED,
                snapshotVersion = step.snapshot.version,
                jobId = step.snapshot.session?.jobId,
            )
        }
        if (step.snapshot != before) {
            for (listener in listeners) {
                listener(step.snapshot)
            }
        }

        // T15：会话持久化——jobId 锚定（新 job）时落盘恢复记录，供 IDE 重开恢复（08 §2.1）。
        // 只在 jobId 变化时写一次，避免每个事件都写 XML。持久化不含凭据（jobSecret 不进 IDE state）。
        val jobId = step.snapshot.session?.jobId
        if (jobId != null && jobId != lastPersistedJobId) {
            lastPersistedJobId = jobId
            runCatching {
                com.hangox.intellij.forge.recovery.ForgeSessionRecoveryService.getInstance(project)
                    .save(com.hangox.intellij.forge.recovery.sessionRecordOf(step.snapshot.session)!!)
            }.onFailure { error ->
                LOG.warn("Forge 会话恢复记录持久化失败（不影响本次构建，重开后无法恢复）", error)
            }
        }
    }

    /**
     * 启动一次已绑定 generation 的 forge CLI 会话。调用方必须传 [beginExecution] 产生的 sink，避免
     * `startSession` 成为任何 unscoped attach/CLI 的旁路。
     */
    private fun startSession(
        sink: ExecutionEventSink,
        command: List<String>,
        cwd: Path,
    ): ForgeCliProcessManager.RunResult =
        processManager.run(
            command = command,
            cwd = cwd,
            onEvent = sink::ingest,
            onBadLine = { line, reason ->
                LOG.warn("forge CLI 输出协议破坏，终止解析：$reason（原始行：$line）")
            },
        )

    /**
     * 恢复 attach 没有 JobSubmittedEvent；先建新 generation 并以持久化 jobId 锚定，才允许同 job 的
     * attach status/completed 进入 reducer。其它 jobId 仍会被 generation/job 双锁拒绝。
     */
    fun startRecoverySession(
        recoveryJobId: String,
        command: List<String>,
        cwd: Path,
    ): ForgeCliProcessManager.RunResult {
        val sink = beginExecution(
            SessionPlanEvent(
                pullRequired = true,
                deployTargets = emptyList(),
                debugRequired = false,
            ),
        )
        sink.ingest(RecoveryJobAnchoredEvent(recoveryJobId))
        return startSession(sink, command, cwd)
    }

    @Synchronized
    override fun dispose() {
        cancelCurrentLocalExecution("project dispose")
    }

    private fun rejectIfPreviousLocalExecutionStillActive() {
        val controller = currentLocalExecutionController ?: return
        val termination = runCatching(controller::cancelAndAwaitTermination).getOrElse { error ->
            throw ForgePreviousLocalExecutionActiveException(
                "上一轮 Forge 本地部署取消失败：${error.message ?: error.javaClass.simpleName}",
            )
        }.toCompletableFuture()
        if (!termination.isDone) {
            throw ForgePreviousLocalExecutionActiveException(
                "上一轮 Forge 本地部署仍在停止，设备操作尚未结束；请等待后重试",
            )
        }
        runCatching { termination.join() }.getOrElse { error ->
            throw ForgePreviousLocalExecutionActiveException(
                "上一轮 Forge 本地部署结束异常：${error.cause?.message ?: error.message}",
            )
        }
        currentLocalExecutionController = null
    }

    private fun cancelCurrentLocalExecution(reason: String) {
        val controller = currentLocalExecutionController ?: return
        currentLocalExecutionController = null
        runCatching(controller::cancelAndAwaitTermination).onFailure { error ->
            LOG.warn("取消上一轮 Forge 本地阶段失败（$reason）", error)
        }
    }

    private companion object {
        private val LOG = Logger.getInstance(ForgeProjectService::class.java)
    }
}
