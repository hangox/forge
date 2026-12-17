package com.hangox.intellij.forge.run

import com.hangox.intellij.forge.model.TerminalJobStatus
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertNull

/**
 * Stop 成功后「cancel/inspect 单文档 JSON → 终态事件」桥的正反对照（T11 MAJOR 修复的核心）。
 *
 * 反证：解析失败 / 缺字段 / 未知 status 一律返回 null（不能当取消成功）；canceled → CANCELED；
 * cancel_requested → 需要 inspect 轮询（本身不是终态）。inspect 的非终态 status 不得被误判成终态。
 */
class ForgeCancelResultTest {

    @Test
    fun `canceled 响应解析出 CANCELED 状态`() {
        val resp = parseCancelResponse("""{"jobId":"job_1","status":"canceled"}""")
        assertEquals(CancelStatus.CANCELED, resp?.status)
        assertEquals("job_1", resp?.jobId)
        assertEquals(null, resp?.fenced)
    }

    @Test
    fun `cancel_requested 响应解析出 CANCEL_REQUESTED`() {
        val resp = parseCancelResponse("""{"jobId":"job_1","status":"cancel_requested"}""")
        assertEquals(CancelStatus.CANCEL_REQUESTED, resp?.status)
    }

    @Test
    fun `force 响应解析出 fenced=true`() {
        val resp = parseCancelResponse("""{"jobId":"job_1","status":"canceled","fenced":true}""")
        assertEquals(CancelStatus.CANCELED, resp?.status)
        assertEquals(true, resp?.fenced)
    }

    @Test
    fun `非 JSON 返回 null`() {
        assertNull(parseCancelResponse("这不是 JSON"))
    }

    @Test
    fun `缺 status 返回 null`() {
        assertNull(parseCancelResponse("""{"jobId":"job_1"}"""))
    }

    @Test
    fun `未知 status 返回 null（不能当取消成功）`() {
        assertNull(parseCancelResponse("""{"jobId":"job_1","status":"whatever"}"""))
    }

    @Test
    fun `status 是嵌套对象时返回 null 不抛异常（形状不符兑现为 null）`() {
        assertNull(parseCancelResponse("""{"jobId":"job_1","status":{"nested":true}}"""))
    }

    @Test
    fun `jobId 是数组时返回 null 不抛异常`() {
        assertNull(parseCancelResponse("""{"jobId":[1,2],"status":"canceled"}"""))
    }

    @Test
    fun `inspect 终态映射`() {
        assertEquals(TerminalJobStatus.CANCELED, inspectStatusToTerminal("canceled"))
        assertEquals(TerminalJobStatus.FAILED, inspectStatusToTerminal("failed"))
        assertEquals(TerminalJobStatus.EXPIRED, inspectStatusToTerminal("expired"))
        assertEquals(TerminalJobStatus.SUCCEEDED, inspectStatusToTerminal("succeeded"))
    }

    @Test
    fun `inspect 非终态返回 null（不误判成终态）`() {
        assertNull(inspectStatusToTerminal("waiting"))
        assertNull(inspectStatusToTerminal("queued"))
        assertNull(inspectStatusToTerminal("running"))
        assertNull(inspectStatusToTerminal("assigned"))
    }

    @Test
    fun `completedEventFor 的 exitCode 对齐 run 命令约定`() {
        assertEquals(1L, completedEventFor("job_1", TerminalJobStatus.CANCELED).exitCode)
        assertEquals(1L, completedEventFor("job_1", TerminalJobStatus.FAILED).exitCode)
        assertEquals(0L, completedEventFor("job_1", TerminalJobStatus.SUCCEEDED).exitCode)
        assertEquals(TerminalJobStatus.CANCELED, completedEventFor("job_1", TerminalJobStatus.CANCELED).jobStatus)
    }
}
