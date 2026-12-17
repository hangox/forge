package com.hangox.intellij.forge

import com.hangox.intellij.forge.model.ForgeCliEvent
import com.hangox.intellij.forge.model.ForgeEvent
import java.io.BufferedReader
import java.io.InputStreamReader
import java.nio.charset.StandardCharsets.UTF_8
import java.nio.file.Path

/**
 * forge CLI 子进程管理与 stdout 逐行流式消费（T8）。
 *
 * 职责边界（纯 JVM，不依赖 IDE 运行时）：
 * - [run] 用 `ProcessBuilder` 启动 forge CLI，逐行读 stdout（NDJSON），先经 [ForgeCliEventParser]
 *   校验单行结构，再以每次调用独占的 [ForgeCliSequenceValidator] 校验跨行语义；两层都通过才回调
 *   [onEvent]。任何协议破坏都回调 [onBadLine]、终止消费并 destroy CLI。
 * - 退出码经 [RunResult] 返回给调用方；协议破坏固定映射为 2，不能泄漏 destroy 的信号退出码。
 *
 * [consumeLines] 同时支持内存序列单测；接线验收则用 fake CLI + 真实 fixture 启动真实子进程。
 */
class ForgeCliProcessManager(
    private val parser: ForgeCliEventParser = ForgeCliEventParser.default,
) {
    /** 子进程运行结果：退出码 + 是否因协议破坏而中止。 */
    data class RunResult(
        val exitCode: Int,
        /** 协议破坏行的原始文本；成功 EOF 缺少合法完成事实时为 `<EOF>`。 */
        val protocolViolation: String?,
    )

    /** 把逐行文本消费成事件回调。返回协议破坏行（null = 全部消费成功）。 */
    fun consumeLines(
        lines: Sequence<String>,
        onEvent: (ForgeEvent) -> Unit,
        onBadLine: (String, String) -> Unit,
    ): String? = consumeValidatedLines(lines, onEvent, onBadLine, ForgeCliCompletionValidator())

    private fun consumeValidatedLines(
        lines: Sequence<String>,
        onEvent: (ForgeEvent) -> Unit,
        onBadLine: (String, String) -> Unit,
        completionValidator: ForgeCliCompletionValidator,
    ): String? {
        // manager 是 ProjectService 的长生命周期字段；时序状态必须按每次 run/attach/recovery 调用隔离。
        val sequenceValidator = ForgeCliSequenceValidator()
        for (raw in lines) {
            when (val parsed = parser.parse(raw)) {
                is ForgeCliEventParser.ParseResult.Ok -> {
                    val event = parsed.event as? ForgeCliEvent
                    if (event == null) {
                        val reason = "解析器返回了非 CLI 事件：${parsed.event::class.simpleName}"
                        onBadLine(raw, reason)
                        return raw
                    }
                    when (val validation = sequenceValidator.validate(event)) {
                        ForgeCliSequenceValidator.ValidationResult.Ok -> {
                            val reason = completionValidator.accept(event)
                            if (reason != null) {
                                onBadLine(raw, reason)
                                return raw
                            }
                            onEvent(event)
                        }
                        is ForgeCliSequenceValidator.ValidationResult.Violated -> {
                            onBadLine(raw, validation.reason)
                            return raw
                        }
                    }
                }
                is ForgeCliEventParser.ParseResult.Failed -> {
                    onBadLine(parsed.line, parsed.reason)
                    return parsed.line
                }
            }
        }
        return null
    }

    /**
     * 启动 forge CLI 子进程并流式消费 stdout。stderr 原样透传（machine 模式的诊断通道），
     * 不参与协议解析。stdin 不接（run/attach 不需要交互输入）。
     */
    fun run(
        command: List<String>,
        cwd: Path,
        onEvent: (ForgeEvent) -> Unit,
        onBadLine: (String, String) -> Unit,
    ): RunResult {
        val process = ProcessBuilder(command)
            .directory(cwd.toFile())
            .redirectErrorStream(false)
            .start()

        // stderr 透传：只读不解析。单独起线程避免 stderr 写满缓冲区阻塞子进程。
        val stderrThread = Thread {
            process.errorStream.bufferedReader(UTF_8).use { reader ->
                reader.forEachLine { System.err.println(it) }
            }
        }
        stderrThread.isDaemon = true
        stderrThread.start()

        var violation: String? = null
        val completionValidator = ForgeCliCompletionValidator()
        process.inputStream.bufferedReader(UTF_8).use { reader ->
            violation = consumeValidatedLines(
                lines = reader.lineSequence(),
                onEvent = onEvent,
                onBadLine = onBadLine,
                completionValidator = completionValidator,
            )
        }

        if (violation != null) {
            // fail-closed：不能依赖 CLI 因 stdout 关闭自行退出；它可能仍在远端推进构建或永久等待。
            runCatching { process.destroy() }
        }
        val osExitCode = process.waitFor()
        stderrThread.join()
        if (violation == null && osExitCode == 0) {
            completionValidator.successfulExitViolation()?.let { reason ->
                violation = "<EOF>"
                onBadLine("<EOF>", reason)
            }
        }
        return RunResult(
            exitCode = if (violation != null) PROTOCOL_FAILURE_EXIT_CODE else osExitCode,
            protocolViolation = violation,
        )
    }

    private companion object {
        const val PROTOCOL_FAILURE_EXIT_CODE = 2
    }
}
