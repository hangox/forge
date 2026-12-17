package com.hangox.intellij.forge.recovery

import com.intellij.openapi.components.PersistentStateComponent
import com.intellij.openapi.components.RoamingType
import com.intellij.openapi.components.Service
import com.intellij.openapi.components.State
import com.intellij.openapi.components.Storage
import com.intellij.openapi.components.StoragePathMacros
import com.intellij.openapi.project.Project
import java.util.concurrent.CopyOnWriteArrayList

/**
 * T15 AS 适配层：workspace 级会话持久化（08 §2.1）。
 *
 * 用 [PersistentStateComponent] 把当前未完成会话的 [SessionRecord] 存成一段 JSON
 * （与 ForgeRunConfiguration 同款的单字段持久化套路）。**不含凭据**——jobSecret 仍由 CLI/manager
 * 在 attach 时重取（08 §2.2），本类只保存恢复需要的 jobId / 展示摘要 / 已校验产物路径。
 *
 * 恢复流程（inspect → 决定显示什么）由纯函数 [decideRecovery] 承担；本类只做「读/写/清除」，
 * 与 [ForgeProjectService.ingest] 的接线放在那边（jobId 锚定后落盘）。
 * 运行时正确性由 T17 sandbox 验证（真实 IDE 重开恢复链路）。
 */
@Service(Service.Level.PROJECT)
@State(
    name = "ForgeSessionRecovery",
    storages = [Storage(StoragePathMacros.WORKSPACE_FILE, roamingType = RoamingType.DISABLED)],
)
class ForgeSessionRecoveryService(
    private val project: Project,
) : PersistentStateComponent<ForgeSessionRecoveryService.State> {

    /** 持久化载体：一段 SessionRecord JSON。空串 = 无可恢复会话。 */
    class State {
        var recordJson: String = ""
    }

    private var state = State()

    /**
     * 当前恢复决策（**非持久化**，仅项目会话内 UI 展示用）。
     *
     * [ForgeRecoveryStartupActivity] 在项目打开时用 [decideRecovery] 算出后经 [setDecision] 写入，
     * Tool Window 的恢复横幅订阅 [addDecisionListener] 据此渲染（T17 补的呈现层）。持久化只认
     * [State.recordJson]（08 §2.1 的恢复事实），UI 决策不进 workspace 状态。
     */
    @Volatile
    private var currentDecision: RecoveryDecision = RecoveryDecision.None

    private val decisionListeners = CopyOnWriteArrayList<(RecoveryDecision) -> Unit>()

    override fun getState(): State = state

    override fun loadState(state: State) {
        this.state = state
    }

    /** 当前恢复决策（默认 [RecoveryDecision.None]）。 */
    fun decision(): RecoveryDecision = currentDecision

    /** 写入当前恢复决策并通知横幅订阅者（任何线程可调，订阅者自行切 EDT）。 */
    fun setDecision(decision: RecoveryDecision) {
        currentDecision = decision
        for (listener in decisionListeners) listener(decision)
    }

    /** 订阅恢复决策变化。返回取消订阅的 runnable。 */
    fun addDecisionListener(listener: (RecoveryDecision) -> Unit): () -> Unit {
        decisionListeners.add(listener)
        return { decisionListeners.remove(listener) }
    }

    /** 当前持久化的会话记录；无则 null。 */
    @Synchronized
    fun record(): SessionRecord? = sessionRecordFromJson(state.recordJson)

    /** 落盘一条会话记录（新 jobId 覆盖旧记录；无 jobId 的 record 不应到达这里）。 */
    @Synchronized
    fun save(record: SessionRecord) {
        state.recordJson = sessionRecordToJson(record)
    }

    /** 清除恢复记录（用户选择「忽略并保留运行」、恢复流程结束、或会话已终态无需恢复时）。 */
    @Synchronized
    fun clear() {
        state.recordJson = ""
    }

    companion object {
        fun getInstance(project: Project): ForgeSessionRecoveryService =
            project.getService(ForgeSessionRecoveryService::class.java)
    }
}
