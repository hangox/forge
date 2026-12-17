package com.hangox.intellij.forge.cli

import java.nio.file.Path
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertTrue
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicReference
import kotlin.concurrent.thread

class ForgeCliGatewayTest {
    @Test
    fun `stderr 超过管道容量也必须得到独立 stdout 与真实退出码`() {
        // alarm 是故障探针自身的上限：旧实现堵塞时退出 88，不留下永久挂起的进程。
        val result = gateway().run(listOf("-e", """
            use POSIX ();
            ${'$'}SIG{ALRM} = sub { POSIX::_exit(88) }; alarm 3;
            print STDERR "x" x 200000;
            print STDOUT '{"ok":true}';
        """.trimIndent()))
        assertEquals(0, result.exitCode, "stderr 未被消费会触发探针 alarm，不能误认为 CLI 自身失败")
        assertEquals("{\"ok\":true}", result.stdout, "诊断不能混进 JSON stdout")
    }

    @Test
    fun `短命令非零退出必须保留 stdout 和退出码`() {
        val result = gateway().run(listOf("-e", "print STDOUT 'failure'; exit 7"))
        assertEquals(7, result.exitCode)
        assertEquals("failure", result.stdout)
    }

    @Test
    fun `超时必须回收子进程并在预算内返回`() {
        val started = System.nanoTime()
        val result = gateway().run(listOf("-e", "${'$'}|=1; print ${'$'}${'$'}; sleep 30;"), timeoutMillis = 300)
        assertTrue(result.timedOut)
        assertEquals(-1, result.exitCode)
        assertTrue((System.nanoTime() - started) / 1_000_000 < 3_000)
        val pid = result.stdout.toLong()
        assertFalse(ProcessHandle.of(pid).map { it.isAlive }.orElse(false), "超时返回后 CLI 不得残留")
    }

    @Test
    fun `短命令立即获得 stdin EOF`() {
        val result = gateway().run(listOf("-e", "my ${'$'}line = <STDIN>; print defined(${'$'}line) ? 'input' : 'eof';"), timeoutMillis = 1_000)
        assertEquals(0, result.exitCode)
        assertEquals("eof", result.stdout)
        assertFalse(result.timedOut)
    }

    @Test
    fun `stderr 诊断与 stdout JSON 分开返回`() {
        val result = gateway().run(listOf("-e", "print STDERR 'diagnostic'; print STDOUT '{\"status\":\"running\"}';"))
        assertEquals(0, result.exitCode)
        assertEquals("diagnostic", result.stderr)
        assertEquals("{\"status\":\"running\"}", result.stdout)
    }

    @Test
    fun `短命令退出前最后写入的 JSON 不得丢失`() {
        repeat(40) { index ->
            val expected = "{\"run\":$index}"
            val result = gateway().run(listOf("-e", "select(undef, undef, undef, 0.003); print '$expected';"))
            assertEquals(0, result.exitCode)
            assertEquals(expected, result.stdout)
        }
    }

    @Test
    fun `超大 stderr 继续排空且限制保留大小`() {
        val result = gateway().run(listOf("-e", "print STDERR 'x' x 2000000; print STDOUT 'done';"))
        assertEquals(0, result.exitCode)
        assertEquals("done", result.stdout)
        assertEquals(1024 * 1024, result.stderr.length)
        assertTrue(result.outputTruncated)
    }

    @Test
    fun `stdout 被截断不得表示协议成功`() {
        val result = gateway().run(listOf("-e", "print STDOUT 'x' x 2000000;"))
        assertEquals(-1, result.exitCode)
        assertEquals(1024 * 1024, result.stdout.length)
        assertTrue(result.outputTruncated)
    }

    @Test
    fun `线程中断后保留标记并回收进程`() {
        val result = AtomicReference<ForgeCliGateway.RunResult>()
        val interruptPreserved = AtomicBoolean()
        val worker = thread(isDaemon = true) {
            result.set(gateway().run(listOf("-e", "${'$'}|=1; print ${'$'}${'$'}; sleep 30;")))
            interruptPreserved.set(Thread.currentThread().isInterrupted)
        }
        try {
            // 只需命令线程已进入 waitFor；不依赖 reader 或设备时序。
            val deadline = System.nanoTime() + 3_000_000_000L
            while (worker.state != Thread.State.TIMED_WAITING && worker.isAlive && System.nanoTime() < deadline) Thread.sleep(5)
            worker.interrupt()
            worker.join(3_000)
            assertFalse(worker.isAlive)
            assertTrue(interruptPreserved.get())
            assertEquals(-1, result.get().exitCode)
            result.get().stdout.toLongOrNull()?.let { pid ->
                assertFalse(ProcessHandle.of(pid).map { it.isAlive }.orElse(false))
            }
        } finally {
            worker.interrupt()
        }
    }

    @Test
    fun `父命令已退出且后代持有管道时不遗留输出读取线程`() {
        // 父命令延迟退出，确保两个 reader 已开始；子进程自身限时，并由测试精确 PID 清理。
        val result = gateway().run(listOf("-e", """
            ${'$'}|=1;
            my ${'$'}child = fork();
            if (${'$'}child == 0) { sleep 5; exit 0; }
            print "${'$'}${'$'} ${'$'}child";
            select(undef, undef, undef, 0.3);
        """.trimIndent()), timeoutMillis = 1_000)
        val pids = result.stdout.trim().split(" ").map { it.toLong() }
        try {
            assertEquals(0, result.exitCode)
            assertFalse(result.timedOut)
            assertFalse(Thread.getAllStackTraces().keys.any { it.isAlive && it.name.startsWith("Forge CLI ${pids[0]} 输出读取") })
        } finally {
            ProcessHandle.of(pids[1]).ifPresent { it.destroyForcibly() }
        }
    }

    private fun gateway() = ForgeCliGateway("/usr/bin/perl", Path.of(System.getProperty("java.io.tmpdir")))
}
