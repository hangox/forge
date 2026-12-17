package com.hangox.intellij.forge.debug

import com.android.ddmlib.Client
import com.android.ddmlib.ClientData
import com.android.ddmlib.CollectingOutputReceiver
import com.android.ddmlib.IDevice
import com.android.tools.idea.execution.common.debug.AndroidDebugger
import com.android.tools.idea.execution.common.debug.AndroidDebuggerState
import com.android.tools.idea.execution.common.debug.DebugSessionStarter
import com.android.tools.idea.gradle.project.model.GradleAndroidModel
import com.android.tools.idea.run.AndroidRunConfiguration
import com.android.tools.idea.run.editor.AndroidDebuggerInfoProvider
import com.hangox.intellij.forge.run.SourceConfigRef
import com.intellij.execution.ExecutionException
import com.intellij.execution.RunManager
import com.intellij.openapi.application.ApplicationManager
import com.intellij.openapi.project.Project
import com.intellij.xdebugger.XDebugSession
import com.intellij.xdebugger.XDebugSessionListener
import kotlinx.coroutines.delay
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeoutOrNull
import java.util.concurrent.atomic.AtomicReference

/** 一次执行独占的调试器和会话，不能用当前 IDE 焦点推断目标进程或应该停止的会话。 */
class ForgeDebugSessionManager(private val project: Project) {
    private val active = AtomicReference<XDebugSession?>()

    class PreparedDebugger(
        val debugger: AndroidDebugger<AndroidDebuggerState>,
        val state: AndroidDebuggerState,
    )

    /** 在提交前读取所选变体和源配置，用户之后切换配置不会改变这次请求。 */
    fun prepare(source: SourceConfigRef): PreparedDebugger {
        val config = RunManager.getInstance(project)
            .findConfigurationByTypeAndName(source.typeId, source.name)
            ?.configuration as? AndroidRunConfiguration
            ?: throw ExecutionException("未找到要调试的 Android App 配置：${source.name}")
        val model = config.modules.firstOrNull()?.let { GradleAndroidModel.get(it) }
        val buildType = model?.selectedBasicVariant?.let { model.getBuildType(it)?.buildType }
        debugPrecheckBlockReason(buildType?.let { DebuggableFact(it.name, it.isDebuggable) })?.let {
            throw ExecutionException("$it。请先同步工程并选择可调试的构建变体。")
        }

        val provider = AndroidDebuggerInfoProvider.EP_NAME.extensionList.firstOrNull { it.supportsProject(project) }
        val selected = provider?.getSelectedAndroidDebugger(config)
        debuggerPrecheckBlockReason(selected?.let { DebuggerFact(it.id, it.isNative(project)) })?.let {
            throw ExecutionException("$it。请将源配置的 Debugger 改为 Java Only。")
        }
        // AS 的 provider 返回擦除泛型的 debugger，state 必须从同一 provider、同一配置获取。
        @Suppress("UNCHECKED_CAST")
        val debugger = checkNotNull(selected) as AndroidDebugger<AndroidDebuggerState>
        return PreparedDebugger(debugger, provider.getSelectedAndroidDebuggerState(config) ?: debugger.createState())
    }

    /**
     * 只由设备 worker 在 am start -S -D 成功后调用。Future.cancel(true) 会打断 runBlocking，
     * 取消其等待中的挂起调用。AS 的 closeOldSessionAndRun 仅排入后台任务，因此直接等待它内部
     * 使用的 DebugSessionStarter 返回目标会话，再确认这个 Client 的 JDWP 连接。
     */
    fun attachAndAwaitAttached(
        device: IDevice,
        applicationId: String,
        prepared: PreparedDebugger,
        isCancelled: () -> Boolean,
        onPause: () -> Unit,
        onDiagnostic: (String) -> Unit,
    ): DebugState {
        var attached = false
        try {
            val state = runBlocking {
                val waiting = debugTransition(DebugState(), DebugEvent.WaitDebuggerStarted, CLIENT_TIMEOUT_MS)
                val client = withTimeoutOrNull(CLIENT_TIMEOUT_MS) {
                    awaitClient(device, applicationId, isCancelled)
                } ?: return@runBlocking debugTransition(waiting, DebugEvent.Elapsed(CLIENT_TIMEOUT_MS), CLIENT_TIMEOUT_MS)
                val attaching = debugTransition(waiting, DebugEvent.ClientDetected, CLIENT_TIMEOUT_MS)
                onDiagnostic("正在附加调试器：${device.serialNumber} / $applicationId / PID ${client.clientData.pid}")
                val connected = withTimeoutOrNull(ATTACH_TIMEOUT_MS) {
                    ensureActive(isCancelled)
                    val session = DebugSessionStarter.attachDebuggerToClientAndShowTab(
                        project, client, prepared.debugger, prepared.state,
                    )
                    active.set(session)
                    val handler = session.debugProcess.processHandler
                    while (true) {
                        ensureActive(isCancelled)
                        check(!handler.isProcessTerminated && !handler.isProcessTerminating && client.isValid) {
                            "调试进程已退出"
                        }
                        if (client.isDebuggerAttached) break
                        delay(POLL_MS)
                    }
                    observeBreakpoints(session, onPause)
                    true
                }
                val event = if (connected == true) DebugEvent.DebuggerAttached else DebugEvent.AttachFailed(DEBUG_ATTACH_TIMEOUT)
                debugTransition(attaching, event, CLIENT_TIMEOUT_MS)
            }
            attached = state.phase == DebugPhase.ATTACHED && !isCancelled()
            return if (isCancelled()) DebugState(DebugPhase.CANCELLED) else state
        } finally {
            if (!attached) {
                stopSession()
                // -D 只影响本次启动。停止本次等待的应用，不能 clear-debug-app 清掉用户全局设置。
                val interrupted = Thread.interrupted()
                try {
                    device.executeShellCommand("am force-stop $applicationId", CollectingOutputReceiver())
                } catch (error: Exception) {
                    onDiagnostic("无法结束等待调试的应用 $applicationId：${error.message}")
                } finally {
                    if (interrupted) Thread.currentThread().interrupt()
                }
            }
        }
    }

    private suspend fun awaitClient(device: IDevice, applicationId: String, isCancelled: () -> Boolean): Client {
        while (true) {
            ensureActive(isCancelled)
            check(device.isOnline) { "调试设备 ${device.serialNumber} 已离线" }
            val client = device.getClient(applicationId)
            if (client != null && client.isValid && client.device.serialNumber == device.serialNumber &&
                client.clientData.debuggerConnectionStatus == ClientData.DebuggerStatus.WAITING
            ) return client
            delay(POLL_MS)
        }
    }

    private fun ensureActive(isCancelled: () -> Boolean) {
        if (project.isDisposed || isCancelled()) throw InterruptedException("已取消调试")
    }

    /** 只监听本次附加的会话。首个断点可能在安装 listener 之前就命中，因此订阅后再读一次。 */
    private fun observeBreakpoints(session: XDebugSession, onPause: () -> Unit) {
        ApplicationManager.getApplication().invokeLater({
            if (active.get() !== session || session.debugProcess.processHandler.isProcessTerminated) return@invokeLater
            session.addSessionListener(object : XDebugSessionListener {
                override fun sessionPaused() = onPause()
                override fun sessionStopped() {
                    active.compareAndSet(session, null)
                    session.removeSessionListener(this)
                }
            })
            if (session.isSuspended) onPause()
        }, project.disposed)
    }

    fun readSuspendTopFrame(): String? {
        val session = active.get()?.takeIf { it.isSuspended } ?: return null
        val position = session.currentPosition ?: return null
        return "${position.file.name}:${position.line + 1}"
    }

    fun stopSession() {
        val session = active.getAndSet(null) ?: return
        ApplicationManager.getApplication().invokeLater({ session.stop() }, project.disposed)
    }

    private companion object {
        const val CLIENT_TIMEOUT_MS = 60_000L
        const val ATTACH_TIMEOUT_MS = 30_000L
        const val POLL_MS = 200L
    }
}
