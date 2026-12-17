package com.hangox.intellij.forge.run

import com.hangox.intellij.forge.ForgeCliEventParser
import com.hangox.intellij.forge.ForgeCliCompletionValidator
import com.hangox.intellij.forge.ForgeCliSequenceValidator
import com.hangox.intellij.forge.ForgeProjectService
import com.hangox.intellij.forge.cli.ForgeCliGateway
import com.hangox.intellij.forge.model.ErrorEvent
import com.hangox.intellij.forge.model.ForgeCliEvent
import com.hangox.intellij.forge.model.ForgeEvent
import com.hangox.intellij.forge.model.LocalCancelRequestedEvent
import com.hangox.intellij.forge.model.LocalExecutionFailedEvent
import com.hangox.intellij.forge.model.OverallResult
import com.hangox.intellij.forge.model.RemoteCancelUnconfirmedEvent
import com.hangox.intellij.forge.model.TerminalJobStatus
import com.hangox.intellij.forge.model.summarize
import com.hangox.intellij.forge.recovery.inspectCommand
import com.intellij.execution.process.BaseProcessHandler
import com.intellij.execution.process.ProcessOutputTypes
import com.intellij.openapi.application.ApplicationManager
import java.io.IOException
import java.io.OutputStream
import java.nio.charset.StandardCharsets.UTF_8
import java.nio.file.Path
import java.util.concurrent.CompletableFuture
import java.util.concurrent.CompletionStage
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit

/** CLI OS 进程已经退出且两个 stream reader 已 drain 后的事实。 */
data class ForgeCliTermination(
    val exitCode: Int,
    val sawProtocolEvent: Boolean,
    val protocolViolation: Boolean,
)

/**
 * Forge CLI 子进程的 ProcessHandler（11-实施任务清单 §1.2）。
 *
 * 职责：
 * - stdout 是 NDJSON：**不**像普通 handler 那样原样泵到 console，而是逐行经 [ForgeCliEventParser]
 *   校验结构、再经每个进程独占的 [ForgeCliSequenceValidator] 校验时序；两层都通过后才（a）喂给
 *   [ForgeProjectService] 的 generation-bound reducer sink，（b）把日志渲染到 console。协议破坏行
 *   当场诊断、destroy CLI，offending 行及其后续绝不进入 sink。
 * - stderr 是 machine 模式的诊断通道（tracing），原样透传到 console 的 SYSTEM 类型。
 * - Stop：调 [decideStop] 决策——CancelRemote/ForceCancel 时杀掉本地进程并在后台跑
 *   `forge cancel <jobId> [--force] --output json`（终态 cancel 语义见 ADR-07 §3.7）；
 *   本地取消意图和取消失败分别喂 LocalCancelRequestedEvent / RemoteCancelUnconfirmedEvent。
 *
 * T11 只保证「日志 / Stop / 终态 cancel 语义」的接线与纯逻辑；Stop 按钮、Rerun 的 UI 行为
 * 由 T17 RemoteRobot 在真实 UI 里验收。
 */
class ForgeProcessHandler private constructor(
    process: Process,
    private val forgeExecutable: Path,
    private val command: List<String>,
    private val cwd: Path,
    private val parser: ForgeCliEventParser,
    private val onEvent: (ForgeEvent) -> Unit,
    private val sessionProvider: () -> com.hangox.intellij.forge.model.SessionState?,
    /** Stop 先建立本地取消意图，再处理 OS/远端语义；早于 Future 注册的取消不会丢失。 */
    private val cancelLocalStage: () -> Unit,
    /** CLI 已退出且 streams drain 后的延续；返回句柄后由 handler 统一完成 ProcessHandler。 */
    private val onCliTerminated: (ForgeCliTermination) -> CompletionStage<Int>,
) : BaseProcessHandler<Process>(process, command.joinToString(" "), UTF_8) {

    /** 每个 OS 进程独占一份时序状态；绝不能复用 parser 的共享单例生命周期。 */
    private val sequenceValidator = ForgeCliSequenceValidator()
    private val completionValidator = ForgeCliCompletionValidator()

    private val stdoutThread = Thread(::consumeStdout, "forge-cli-stdout").apply { isDaemon = true }
    private val stderrThread = Thread(::consumeStderr, "forge-cli-stderr").apply { isDaemon = true }

    @Volatile
    private var localCancelSent = false

    @Volatile
    private var stopRequested = false

    /** ProcessWaitFor callback / 本地结束路径双入口共享的单次调度 gate。 */
    @Volatile
    private var completionScheduled = false

    @Volatile
    private var sessionTerminated = false

    @Volatile
    private var detached = false

    @Volatile
    private var sawProtocolEvent = false

    @Volatile
    private var protocolFailure: String? = null

    /** 只在 CLI 失败退出时引用最后一条已通过协议校验的错误，不据单行提前判定终态。 */
    private var lastCliError: String? = null

    init {
        // Forge 自管 NDJSON reader，故不能改继承 BaseOSProcessHandler（会与第二套 raw reader 竞争 stdout）。
        // BaseProcessHandler 不会自动注册 ProcessWaitFor callback；必须在 startNotify 后显式注册。该 callback
        // queue 容量为 1，CLI 即使已秒退也会在此处收到 exitCode，不依赖「构造期恰好还活着」的竞态假设。
        stdoutThread.start()
        stderrThread.start()
        startNotify()
        myWaitFor.setTerminationCallback { exitCode -> onOSProcessTerminated(exitCode) }
    }

    private fun consumeStdout() {
        val reader = myProcess.inputStream.bufferedReader(UTF_8)
        reader.useLines { lines ->
            for (raw in lines) {
                when (val parsed = parser.parse(raw)) {
                    is ForgeCliEventParser.ParseResult.Ok -> {
                        val event = parsed.event as? ForgeCliEvent
                        if (event == null) {
                            rejectProtocolLine(raw, "解析器返回了非 CLI 事件：${parsed.event::class.simpleName}")
                            break
                        }

                        when (val validation = sequenceValidator.validate(event)) {
                            ForgeCliSequenceValidator.ValidationResult.Ok -> {
                                val completionViolation = completionValidator.accept(event)
                                if (completionViolation != null) {
                                    rejectProtocolLine(raw, completionViolation)
                                    break
                                }
                                // 只有 schema + 时序都通过的行才成为 reducer / generation sink 事实。
                                sawProtocolEvent = true
                                if (event is ErrorEvent) lastCliError = "[${event.stage}/${event.code}] ${event.message}"
                                onEvent(event)
                                renderConsoleEvent(event)?.let { line ->
                                    notifyTextAvailable(
                                        line.text + "\n",
                                        if (line.errorStream) ProcessOutputTypes.STDERR else ProcessOutputTypes.STDOUT,
                                    )
                                }
                            }
                            is ForgeCliSequenceValidator.ValidationResult.Violated -> {
                                rejectProtocolLine(raw, validation.reason)
                                break
                            }
                        }
                    }
                    is ForgeCliEventParser.ParseResult.Failed -> {
                        rejectProtocolLine(raw, parsed.reason)
                        break
                    }
                }
            }
        }
    }

    private fun rejectProtocolLine(raw: String, reason: String) {
        protocolFailure = reason
        notifyTextAvailable(
            "forge 输出协议破坏，终止解析：$reason（原始行：$raw）\n",
            ProcessOutputTypes.STDERR,
        )
        // fail-closed：停止 CLI，不能只 break reader 而让远端子进程继续跑、handler 永不收尾。
        runCatching { myProcess.destroy() }
    }

    private fun consumeStderr() {
        myProcess.errorStream.bufferedReader(UTF_8).useLines { lines ->
            for (line in lines) {
                notifyTextAvailable(line + "\n", ProcessOutputTypes.SYSTEM)
            }
        }
    }

    /**
     * 由 init 显式注册的 ProcessWaitFor callback 调用。先等 stdout/stderr reader drain，再决定是否交给
     * 本地部署/Debug 延续；不调用 super，终态只由 [completeSession] 在整个会话真正结束时发出。
     */
    override fun onOSProcessTerminated(exitCode: Int) {
        scheduleCliCompletion(exitCode)
    }

    private fun scheduleCliCompletion(exitCode: Int) {
        val shouldSchedule = synchronized(this) {
            if (completionScheduled || sessionTerminated || detached) false else {
                completionScheduled = true
                true
            }
        }
        if (!shouldSchedule) return

        executeTask(
            Runnable {
                // 两个 reader 都已到 EOF 才读取 reducer/产物事实；否则最后 artifact_completed/completed 会竞态丢失。
                runCatching { stdoutThread.join() }
                runCatching { stderrThread.join() }
                if (detached) return@Runnable

                val violation = protocolFailure
                val termination = ForgeCliTermination(exitCode, sawProtocolEvent, violation != null)
                val completionViolation = completionValidator.successfulExitViolation()
                when {
                    // destroy() 的 OS 退出码可能是 143；用户看到的必须仍是“协议失败”，而不是信号号。
                    violation != null -> completeSession(PROTOCOL_FAILURE_EXIT_CODE, "CLI 输出协议错误：$violation")
                    exitCode != 0 -> completeSession(exitCode, lastCliError ?: "Forge CLI 异常退出，请查看运行控制台")
                    !sawProtocolEvent -> {
                        val reason = "forge CLI 退出码为 0 但没有产生 NDJSON 事件，按协议失败结束"
                        notifyTextAvailable("$reason\n", ProcessOutputTypes.STDERR)
                        completeSession(PROTOCOL_FAILURE_EXIT_CODE, reason)
                    }
                    completionViolation != null -> {
                        // OS 成功不能覆盖 CLI 已声明的远端/产物失败；原事件已进 reducer，保留具体失败事实。
                        notifyTextAvailable(
                            "$completionViolation，按协议失败结束\n",
                            ProcessOutputTypes.STDERR,
                        )
                        completeSession(PROTOCOL_FAILURE_EXIT_CODE, completionViolation)
                    }
                    else -> {
                        val stage = runCatching { onCliTerminated(termination) }.getOrElse { error ->
                            notifyTextAvailable(
                                "Forge 本地阶段异常（${error.message}），结束本次执行\n",
                                ProcessOutputTypes.STDERR,
                            )
                            completeSession(LOCAL_STAGE_FAILURE_EXIT_CODE, "Forge 本地阶段异常：${error.message}")
                            return@Runnable
                        }
                        stage.whenComplete { localExitCode, error ->
                            val finalExitCode = if (error == null) {
                                localExitCode
                            } else {
                                notifyTextAvailable(
                                    "Forge 本地阶段异常（${error.message}），结束本次执行\n",
                                    ProcessOutputTypes.STDERR,
                                )
                                LOCAL_STAGE_FAILURE_EXIT_CODE
                            }
                            // handler 是唯一终态 owner：CompletionStage 无论成功或异常都只在这里 complete。
                            completeSession(finalExitCode, error?.let { "Forge 本地阶段异常：${it.message}" })
                        }
                    }
                }
            },
        )
    }

    /** 本地部署/Debug 延续的唯一终态出口；重复调用不改变首个事实。 */
    private fun completeSession(exitCode: Int, reason: String? = null) {
        val shouldNotify = synchronized(this) {
            if (sessionTerminated || detached) false else {
                sessionTerminated = true
                true
            }
        }
        if (!shouldNotify) return
        try {
            // 仅补齐仍未收口的本次执行。已有远端失败、下载失败、设备失败或取消结果优先。
            if (exitCode != 0 && !stopRequested) {
                val session = sessionProvider()
                if (session != null && summarize(session) in setOf(OverallResult.IN_PROGRESS, OverallResult.SUCCEEDED)) {
                    val detail = reason ?: "Forge 本地阶段异常结束，请查看运行控制台"
                    onEvent(LocalExecutionFailedEvent("$detail（退出码 $exitCode）"))
                }
            }
        } finally {
            notifyProcessTerminated(exitCode)
        }
    }

    private fun stopLocalStage() {
        runCatching(cancelLocalStage).onFailure {
            notifyTextAvailable("停止本地部署或调试失败：${it.message ?: it.javaClass.simpleName}\n", ProcessOutputTypes.STDERR)
        }
    }

    /** detach 只停止本地消费；不触发 cancelRemote，远端 job 继续由恢复路径处理。 */
    override fun detachProcessImpl() {
        // 先封住 handler 终态通知，再取消本地设备副作用；远端 job 仍按 detach 语义继续。
        detached = true
        stopLocalStage()
        runCatching { stdoutThread.interrupt() }
        runCatching { stderrThread.interrupt() }
        super.detachProcessImpl()
    }

    override fun destroyProcessImpl() {
        // 主动 Stop 导致的 OS 非零退出由取消链路归约，不能抢报本地失败。
        stopRequested = true
        // 必须先原子记录本地取消意图；install Future 可能尚未注册，register 后会立即复查并 cancel。
        stopLocalStage()
        val session = sessionProvider()
        val action = decideStop(session, debugAttached = session?.debug?.status == com.hangox.intellij.forge.model.StepStatus.SUCCEEDED)

        // ① 先杀本地进程（Stdout 断开会让 CLI 自己退出；这里确保 Stop 立即返回）。
        runCatching { myProcess.destroy() }.onFailure {
            notifyTextAvailable("无法停止 Forge 进程：${it.message ?: it.javaClass.simpleName}\n", ProcessOutputTypes.STDERR)
        }
        runCatching { stdoutThread.interrupt() }
        runCatching { stderrThread.interrupt() }

        // ② 按 ADR-07 决策执行远端语义。
        when (action) {
            is StopAction.CancelRemote -> cancelRemote(jobId = action.jobId, force = false)
            is StopAction.ForceCancel -> {
                // T11 无确认对话框（T17 UI）：不静默带 --force，只停本地并提示双执行风险。
                notifyTextAvailable(
                    "runner 状态不确定，强制取消需确认（--force）——本次仅停止本地，远端 job 仍在\n",
                    ProcessOutputTypes.SYSTEM,
                )
            }
            is StopAction.LocalOnly -> notifyTextAvailable("${action.message}\n", ProcessOutputTypes.SYSTEM)
            is StopAction.EndDebugger -> notifyTextAvailable("已请求停止本次调试\n", ProcessOutputTypes.SYSTEM)
        }
    }

    override fun getProcessInput(): OutputStream = myProcess.outputStream

    /**
     * TaskExecutor：IDE 正常运行统一走 pooled thread。BaseProcessHandler 在构造期即创建 ProcessWaitFor，
     * 普通 JVM 单测此时没有 Application；仅该场景退到 daemon executor，避免测试无法构造 handler，生产
     * 路径不改变线程策略。
     */
    override fun executeTask(task: Runnable): java.util.concurrent.Future<*> =
        ApplicationManager.getApplication()?.executeOnPooledThread(task) ?: FALLBACK_EXECUTOR.submit(task)

    /**
     * 后台跑 forge cancel（不阻塞 EDT），并把取消结果喂回 reducer 到终态。
     *
     * ADR-07「调 cancel --output json，再 inspect 到远端终态」的两段都在这：
     * - cancel 同步返回 `canceled` → 直接喂 [CompletedEvent](CANCELED)，overall 到 CANCELED。
     * - cancel 返回 `cancel_requested`（容器仍在停止）→ 轮询 `forge inspect --output json`
     *   直到终态，喂对应的 CompletedEvent。
     * - 退出码非 0 / 响应形状不符 / 轮询超时仍非终态 → RemoteCancelUnconfirmedEvent
     *   （CANCEL_UNCONFIRMED）。
     *
     * [localCancelSent] 同时 gate 事件发射与子进程 spawn——重复 Stop 不会起两个 cancel 进程。
     */
    private fun cancelRemote(jobId: String, force: Boolean) {
        if (localCancelSent) return
        localCancelSent = true
        onEvent(LocalCancelRequestedEvent(jobId))

        executeTask(Runnable {
            val result = runCatching {
                val response = ForgeCliGateway(forgeExecutable.toString(), cwd)
                    .run(cancelCommand(forgeExecutable, jobId, force).drop(1))
                response.exitCode to response.stdout
            }

            val (exit, stdout) = result.getOrElse { error ->
                onEvent(RemoteCancelUnconfirmedEvent(jobId))
                notifyTextAvailable(
                    "远端取消失败（${error.message}）——进入 CANCEL_UNCONFIRMED\n",
                    ProcessOutputTypes.STDERR,
                )
                return@Runnable
            }

            val response = parseCancelResponse(stdout)
            when {
                exit != 0 || response == null -> {
                    onEvent(RemoteCancelUnconfirmedEvent(jobId))
                    notifyTextAvailable(
                        "远端取消失败（退出码 $exit）——进入 CANCEL_UNCONFIRMED，可再次尝试取消\n",
                        ProcessOutputTypes.STDERR,
                    )
                }
                response.status == CancelStatus.CANCELED -> {
                    // 同步取消成功：喂终态事件，overall → CANCELED。
                    onEvent(completedEventFor(jobId, TerminalJobStatus.CANCELED))
                    notifyTextAvailable("已取消远端 job $jobId\n", ProcessOutputTypes.SYSTEM)
                }
                response.status == CancelStatus.CANCEL_REQUESTED -> {
                    // 异步停止中：inspect 轮询到终态。
                    inspectToTerminal(jobId)
                }
            }
        })
    }

    /**
     * 轮询 forge inspect 直到终态，把终态喂回 reducer；超时/子进程失败仍非终态 → CANCEL_UNCONFIRMED。
     *
     * ⚠️ 已知边界（reviewer 提示，登记 defer）：① inspect 子进程退出码非 0 会直接终止本轮轮询，
     * 按「无法确认」处理——若退出码非 0 是暂时性网络抖动，不会重试到终态；② 轮询循环没有
     * 取消机制，Stop 之后用户再次 Stop 不会打断一个已在跑的 inspect 轮询（最多多等 30s 收尾，
     * 不产生重复 cancel 进程，也不阻塞 EDT）。两条都不影响终态正确性，真机验收时关注。
     */
    private fun inspectToTerminal(jobId: String) {
        notifyTextAvailable("已请求取消远端 job $jobId，等待远端停止……\n", ProcessOutputTypes.SYSTEM)
        executeTask(Runnable {
            var terminal: TerminalJobStatus? = null
            val deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(30)
            for (attempt in 1..INSPECT_MAX_ATTEMPTS) {
                val remainingMs = TimeUnit.NANOSECONDS.toMillis(deadline - System.nanoTime())
                if (remainingMs <= 0) break
                val outcome = runCatching {
                    val response = ForgeCliGateway(forgeExecutable.toString(), cwd).run(
                        inspectCommand(forgeExecutable, jobId).drop(1),
                        timeoutMillis = minOf(10_000, remainingMs),
                    )
                    response.exitCode to response.stdout
                }.getOrNull()
                if (outcome == null || outcome.first != 0) break // 子进程起不来或 inspect 失败：不再白等
                val status = extractInspectStatus(outcome.second)
                terminal = status?.let(::inspectStatusToTerminal)
                if (terminal != null) break
                val pauseMs = minOf(INSPECT_POLL_INTERVAL_MS, TimeUnit.NANOSECONDS.toMillis(deadline - System.nanoTime()))
                if (pauseMs <= 0) break
                Thread.sleep(pauseMs)
            }

            if (terminal != null) {
                onEvent(completedEventFor(jobId, terminal))
                notifyTextAvailable("远端 job $jobId 已终态：$terminal\n", ProcessOutputTypes.SYSTEM)
            } else {
                onEvent(RemoteCancelUnconfirmedEvent(jobId))
                notifyTextAvailable(
                    "远端停止确认超时——进入 CANCEL_UNCONFIRMED，可再次检查\n",
                    ProcessOutputTypes.STDERR,
                )
            }
        })
    }

    /** 从 inspect 单文档 JSON 里取出 status 字符串（非对象/缺字段返回 null）。 */
    private fun extractInspectStatus(json: String): String? = try {
        val root = com.google.gson.JsonParser.parseString(json.trim())
        if (root.isJsonObject) root.asJsonObject.get("status")?.takeIf { !it.isJsonNull }?.asString else null
    } catch (_: Exception) {
        null
    }

    companion object {
        /** CLI 正常退出却无合法协议事件 / 出现协议破坏时，不能伪装成 exit 0。 */
        private const val PROTOCOL_FAILURE_EXIT_CODE = 2
        /** BaseProcessHandler 的构造期在普通 JVM 测试中没有 Application，fallback 必须 daemon，不拖住 JVM 退出。 */
        private val FALLBACK_EXECUTOR = Executors.newCachedThreadPool { runnable ->
            Thread(runnable, "forge-process-handler-fallback").apply { isDaemon = true }
        }
        /** 本地 Boot/Install/Launch/Debug 延续抛出异常时的 handler 终态。 */
        private const val LOCAL_STAGE_FAILURE_EXIT_CODE = 3

        /** inspect 轮询上限：30 次 × 1s，覆盖「容器停止」的典型耗时。 */
        private const val INSPECT_MAX_ATTEMPTS = 30
        private const val INSPECT_POLL_INTERVAL_MS = 1000L

        /** 启动 forge CLI 子进程并包装成 [ForgeProcessHandler]。 */
        fun start(
            forgeExecutable: Path,
            command: List<String>,
            cwd: Path,
            parser: ForgeCliEventParser,
            onEvent: (ForgeEvent) -> Unit,
            sessionProvider: () -> com.hangox.intellij.forge.model.SessionState?,
            cancelLocalStage: () -> Unit = {},
            onCliTerminated: (ForgeCliTermination) -> CompletionStage<Int> = { termination ->
                CompletableFuture.completedFuture(termination.exitCode)
            },
        ): ForgeProcessHandler {
            require(command.firstOrNull() == forgeExecutable.toString()) {
                "build command 的 argv[0] 必须等于已解析 CLI：$forgeExecutable，实际 ${command.firstOrNull()}"
            }
            val process = try {
                ProcessBuilder(command)
                    .directory(cwd.toFile())
                    .redirectErrorStream(false)
                    .start()
            } catch (error: IOException) {
                val reason = "无法启动 Forge CLI：${error.message}"
                onEvent(LocalExecutionFailedEvent(reason))
                throw com.intellij.execution.ExecutionException(reason, error)
            }
            return ForgeProcessHandler(
                process,
                forgeExecutable,
                command,
                cwd,
                parser,
                onEvent,
                sessionProvider,
                cancelLocalStage,
                onCliTerminated,
            )
        }
    }
}
