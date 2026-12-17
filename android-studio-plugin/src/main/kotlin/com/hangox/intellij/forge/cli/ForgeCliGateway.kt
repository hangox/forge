package com.hangox.intellij.forge.cli

import java.nio.charset.StandardCharsets.UTF_8
import java.nio.file.Path
import java.io.ByteArrayOutputStream
import java.io.InputStream
import java.util.concurrent.TimeUnit
import kotlin.concurrent.thread

/**
 * T16 AS 适配层：forge CLI 网关（capability 握手入口 + 其它命令面的执行壳，11-实施任务清单 §1.2）。
 *
 * 握手是「任何 CLI 来源都必须先过的一关」（ADR-06）：只认 `forge capabilities --output json` 的
 * 单文档 JSON，判定走纯函数 [capabilityVerdict]（协议版本匹配 + 必需 feature），
 * [CapabilityHandshake.clientVersion] 只作展示、不作兼容判据。
 *
 * 本类仅供 capabilities、inspect、cancel 等短控制命令复用，默认 10 秒超时，每个输出流最多保留
 * 1 MiB。build、attach、pull 等长任务和持续日志流由专用进程生命周期管理，不能通过这里执行。
 */
class ForgeCliGateway(
    /** forge 可执行文件的绝对路径（托管 CLI 或系统 CLI 解析后注入）。 */
    private val forgePath: String,
    private val cwd: Path,
) {

    init {
        require(Path.of(forgePath).isAbsolute) { "ForgeCliGateway 只接受已解析的绝对 CLI 路径：$forgePath" }
    }

    /** 跑 `forge capabilities --output json`，解析成 [CapabilityHandshake]；失败/形状不符返回 null。 */
    fun capabilities(): CapabilityHandshake? {
        val result = run(listOf("capabilities", "--output", "json"))
        if (result.exitCode != 0) return null
        return parseCapabilityHandshake(result.stdout)
    }

    /**
     * 通用命令执行：返回 stdout + 退出码（不解析，供各命令面各自归约）。
     *
     * ⚠️ **契约（args 不含程序名）**：本方法的 `args` 只放 forge 的参数，**不含** `"forge"` 字面量
     * ——`forgePath` 已经是 argv[0]（可执行文件绝对路径，见构造参数），[run] 内部拼成
     * `[forgePath] + args` 后交给 `ProcessBuilder`。
     *
     * 这与 `cancelCommand` / `attachCommand` / `inspectCommand` 的约定不同——那些函数返回包含已解析
     * 绝对 executable 的完整 argv，供 `ProcessBuilder(command)` 直接执行。不要把完整命令直接喂给 [run]，
     * 否则 argv[0] 会被当成 forge 子命令；这里只接受不含程序名的参数列表。
     */
    fun run(args: List<String>, timeoutMillis: Long = 10_000): RunResult {
        require(timeoutMillis > 0) { "CLI 命令超时必须大于零" }
        val process = runCatching {
            ProcessBuilder(listOf(forgePath) + args)
                .directory(cwd.toFile())
                .redirectErrorStream(false)
                .start()
        }.getOrElse { return RunResult(exitCode = -1, stdout = "") }

        val stdout = CapturedStream(process.inputStream, process)
        val stderr = CapturedStream(process.errorStream, process)
        val readers = listOf(stdout, stderr).mapIndexed { index, capture ->
            thread(isDaemon = true, name = "Forge CLI ${process.pid()} 输出读取 $index") { capture.drain() }
        }
        val deadline = System.nanoTime() + TimeUnit.MILLISECONDS.toNanos(timeoutMillis)
        var interrupted = false
        var completed = false
        try {
            // 短命令没有交互输入；立即给 EOF，避免 CLI 等待永远不会到来的 stdin。
            process.outputStream.close()
            if (!process.waitFor(remainingNanos(deadline), TimeUnit.NANOSECONDS)) {
                return RunResult(-1, stdout.text(), stderr.text(), timedOut = true)
            }
            for (reader in readers) {
                val remaining = remainingNanos(deadline)
                if (remaining > 0) TimeUnit.NANOSECONDS.timedJoin(reader, remaining)
                if (reader.isAlive) return RunResult(-1, stdout.text(), stderr.text(), timedOut = true)
            }
            completed = true
            // stdout 截断后不再是完整协议，不能拿 CLI 的 exit 0 对外表示成功。
            val exit = if (stdout.truncated || stdout.failed || stderr.failed) -1 else process.exitValue()
            return RunResult(exit, stdout.text(), stderr.text(), outputTruncated = stdout.truncated || stderr.truncated)
        } catch (_: InterruptedException) {
            interrupted = true
            return RunResult(-1, stdout.text(), stderr.text())
        } catch (_: java.io.IOException) {
            return RunResult(-1, stdout.text(), stderr.text())
        } finally {
            if (!completed) {
                // 仅回收本次命令及仍可追踪的后代，不扫描或终止其它 CLI 实例。
                runCatching { process.descendants().use { descendants -> descendants.forEach { it.destroyForcibly() } } }
                process.destroyForcibly()
                try {
                    process.waitFor(1, TimeUnit.SECONDS)
                } catch (_: InterruptedException) {
                    interrupted = true
                }
                readers.forEach { it.interrupt() }
                val cleanupDeadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(1)
                for (reader in readers) {
                    try {
                        val remaining = remainingNanos(cleanupDeadline)
                        if (remaining > 0) TimeUnit.NANOSECONDS.timedJoin(reader, remaining)
                    } catch (_: InterruptedException) {
                        interrupted = true
                    }
                }
            }
            if (interrupted) Thread.currentThread().interrupt()
        }
    }

    data class RunResult(
        val exitCode: Int,
        val stdout: String,
        val stderr: String = "",
        val timedOut: Boolean = false,
        val outputTruncated: Boolean = false,
    )

    private fun remainingNanos(deadline: Long): Long = (deadline - System.nanoTime()).coerceAtLeast(0)

    /** 达到保留上限后继续排空管道，避免大量诊断造成反向阻塞或无界内存增长。 */
    private class CapturedStream(private val input: InputStream, private val process: Process) {
        private val bytes = ByteArrayOutputStream()
        @Volatile var truncated = false
            private set
        @Volatile var failed = false
            private set

        fun drain() {
            try {
                input.use {
                    val buffer = ByteArray(8192)
                    while (true) {
                        // 只读已就绪字节：父命令退出后，孤儿进程即使仍持有管道也不能挂住 reader。
                        val available = it.available()
                        if (available == 0) {
                            // 首次 available 与退出观察之间可能刚写入最后一段 JSON，退出后须重查。
                            if (!process.isAlive) {
                                if (it.available() == 0) break
                                continue
                            }
                            Thread.sleep(5)
                            continue
                        }
                        val count = it.read(buffer, 0, minOf(buffer.size, available))
                        if (count < 0) break
                        synchronized(bytes) {
                            val retained = count.coerceAtMost((MAX_OUTPUT_BYTES - bytes.size()).coerceAtLeast(0))
                            bytes.write(buffer, 0, retained)
                            if (retained < count) truncated = true
                        }
                    }
                }
            } catch (_: java.io.IOException) {
                failed = true
            } catch (_: InterruptedException) {
                Thread.currentThread().interrupt()
            }
        }

        fun text(): String = synchronized(bytes) { bytes.toString(UTF_8) }
    }

    private companion object {
        const val MAX_OUTPUT_BYTES = 1024 * 1024
    }
}
