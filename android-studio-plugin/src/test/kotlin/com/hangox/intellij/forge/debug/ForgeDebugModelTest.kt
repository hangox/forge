package com.hangox.intellij.forge.debug

import com.hangox.intellij.forge.model.StepStatus
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertNull
import kotlin.test.assertTrue

/**
 * T14 的两条反证 + attach 状态机正反对照（10 篇 3.2 + 00-概述 5.2）。
 *
 * 反证 1（debuggable）：只按 build type 名称 `debug` 判断 debuggable 的笨实现，会被
 * 「名称叫 debug 但真实标志 false → NotDebuggable」这条断言拦住。
 * 反证 2（attach 完成才是终态）：App 进程启动 / ddmlib Client 出现（ClientDetected）后直接判
 * Debug 成功的笨实现，会被「ClientDetected 后仍 ATTACHING、非终态、debugTerminalResult 为 null」
 * 这条断言拦住——不能连 attach 都没做就判成功。attach 完成（DebuggerAttached→ATTACHED）即成功
 * 终态（产品所有者裁决）。
 */
class ForgeDebuggableTest {

    @Test
    fun `反证——名称叫 debug 但标志 false 必须 NotDebuggable，不得按名称放行`() {
        val verdict = judgeDebuggable(DebuggableFact(buildTypeName = "debug", debuggable = false))
        assertEquals(DebuggableVerdict.NotDebuggable, verdict, "只按名称判可调试的笨实现会在这里错判成 Debuggable")
    }

    @Test
    fun `反证——名称叫 release 但标志 true 必须 Debuggable`() {
        val verdict = judgeDebuggable(DebuggableFact(buildTypeName = "release", debuggable = true))
        assertEquals(DebuggableVerdict.Debuggable, verdict, "自定义名称可调试 variant 必须按真实标志放行")
    }

    @Test
    fun `标志读不到（null）判 Unknown，不放行也不误判不可调试`() {
        assertEquals(DebuggableVerdict.Unknown, judgeDebuggable(DebuggableFact("debug", debuggable = null)))
    }

    @Test
    fun `前置阻断——NotDebuggable 返回阻断原因，Debuggable 返回 null`() {
        assertNull(debugPrecheckBlockReason(DebuggableFact("debug", debuggable = true)))
        val block = debugPrecheckBlockReason(DebuggableFact("commonRelease", debuggable = false))
        assertTrue(block!!.contains(VARIANT_NOT_DEBUGGABLE), "阻断原因必须带 VARIANT_NOT_DEBUGGABLE")
        assertTrue(block.contains("commonRelease"))
    }

    @Test
    fun `前置阻断——事实读不到也阻断，不把读不到当可调试`() {
        assertTrue(debugPrecheckBlockReason(null)!!.contains("无法确认"))
    }
}

class ForgeDebuggerKindTest {

    @Test
    fun `Java debugger 放行`() {
        assertEquals(DebuggerVerdict.Java, classifyDebugger(DebuggerFact("Java", isNative = false)))
        assertNull(debuggerPrecheckBlockReason(DebuggerFact("Java", isNative = false)))
    }

    @Test
    fun `Native debugger 阻断`() {
        assertEquals(DebuggerVerdict.Native, classifyDebugger(DebuggerFact("Native", isNative = true)))
        assertTrue(debuggerPrecheckBlockReason(DebuggerFact("Native", isNative = true))!!.contains("Native"))
    }

    @Test
    fun `Hybrid debugger 阻断`() {
        assertEquals(DebuggerVerdict.Hybrid, classifyDebugger(DebuggerFact("Hybrid", isNative = true)))
        assertTrue(debuggerPrecheckBlockReason(DebuggerFact("Hybrid", isNative = true))!!.contains("Hybrid"))
    }

    @Test
    fun `Detect automatically 解析为 Java 放行，解析为 native 阻断`() {
        assertEquals(DebuggerVerdict.Java, classifyDebugger(DebuggerFact("Auto", isNative = false)))
        assertEquals(DebuggerVerdict.Native, classifyDebugger(DebuggerFact("Auto", isNative = true)))
        assertNull(debuggerPrecheckBlockReason(DebuggerFact("Auto", isNative = false)))
        assertTrue(debuggerPrecheckBlockReason(DebuggerFact("Auto", isNative = true))!!.contains("Native"))
    }

    @Test
    fun `无法解析——null 事实、未知 id、Auto 无 isNative——都阻断`() {
        assertEquals(DebuggerVerdict.Unresolved, classifyDebugger(null))
        assertEquals(DebuggerVerdict.Unresolved, classifyDebugger(DebuggerFact("SomeUnknownDebugger", null)))
        assertEquals(DebuggerVerdict.Unresolved, classifyDebugger(DebuggerFact("Auto", isNative = null)))
        assertTrue(debuggerPrecheckBlockReason(null)!!.contains("无法解析"))
        assertTrue(debuggerPrecheckBlockReason(DebuggerFact("SomeUnknownDebugger", null))!!.contains("无法解析"))
    }
}

class ForgeDebugAttachTest {
    private val clientTimeoutMs = 60_000L

    @Test
    fun `反证——Client 出现后仍 ATTACHING 非终态，不能连 attach 都没做就判成功`() {
        val state = debugSequence(
            listOf(
                DebugEvent.WaitDebuggerStarted,
                DebugEvent.ClientDetected,
            ),
            clientTimeoutMs,
        )
        assertEquals(DebugPhase.ATTACHING, state.phase, "Client 出现 ≠ Debug 成功，笨实现会在这里直接判成功")
        assertFalse(state.terminal, "ATTACHING 必须是非终态")
        assertNull(debugTerminalResult(state), "非终态不得产出 DebugResultEvent")
    }

    @Test
    fun `反证——App 启动（wait-for-debugger）后仍 WAITING_FOR_DEBUGGER，不是成功`() {
        val state = debugSequence(listOf(DebugEvent.WaitDebuggerStarted), clientTimeoutMs)
        assertEquals(DebugPhase.WAITING_FOR_DEBUGGER, state.phase, "App 启动 ≠ Debug 成功")
        assertFalse(state.terminal)
    }

    @Test
    fun `完整链路——wait→Client→attach 到 ATTACHED 成功终态`() {
        val state = debugSequence(
            listOf(
                DebugEvent.WaitDebuggerStarted,
                DebugEvent.ClientDetected,
                DebugEvent.DebuggerAttached,
            ),
            clientTimeoutMs,
        )
        assertEquals(DebugPhase.ATTACHED, state.phase)
        assertTrue(state.terminal, "attach 完成即成功终态（产品所有者裁决）")
        val result = debugTerminalResult(state)!!
        assertEquals(StepStatus.SUCCEEDED, result.status)
        assertNull(result.code)
    }

    @Test
    fun `attach 完成即终态——Client 出现不是终态，DebuggerAttached 才是`() {
        val attaching = debugSequence(
            listOf(DebugEvent.WaitDebuggerStarted, DebugEvent.ClientDetected),
            clientTimeoutMs,
        )
        assertEquals(DebugPhase.ATTACHING, attaching.phase)
        assertFalse(attaching.terminal)
        // 喂了 DebuggerAttached 后立刻到成功终态 ATTACHED。
        val attached = debugTransition(attaching, DebugEvent.DebuggerAttached, clientTimeoutMs)
        assertEquals(DebugPhase.ATTACHED, attached.phase)
        assertTrue(attached.terminal)
    }

    @Test
    fun `等待 Client 超时判 TIMEOUT + DEBUG_CLIENT_TIMEOUT`() {
        val state = debugSequence(
            listOf(DebugEvent.WaitDebuggerStarted, DebugEvent.Elapsed(60_001)),
            clientTimeoutMs,
        )
        assertEquals(DebugPhase.TIMEOUT, state.phase)
        assertEquals(DEBUG_CLIENT_TIMEOUT, state.errorCode)
        val result = debugTerminalResult(state)!!
        assertEquals(StepStatus.FAILED, result.status)
        assertEquals(DEBUG_CLIENT_TIMEOUT, result.code)
    }

    @Test
    fun `超时前 Client 出现不误判 TIMEOUT`() {
        val state = debugSequence(
            listOf(
                DebugEvent.WaitDebuggerStarted,
                DebugEvent.Elapsed(59_999),
                DebugEvent.ClientDetected,
            ),
            clientTimeoutMs,
        )
        assertEquals(DebugPhase.ATTACHING, state.phase)
    }

    @Test
    fun `attach 失败判 FAILED 带错误码`() {
        val state = debugSequence(
            listOf(
                DebugEvent.WaitDebuggerStarted,
                DebugEvent.ClientDetected,
                DebugEvent.AttachFailed(DEBUG_ATTACH_FAILED),
            ),
            clientTimeoutMs,
        )
        assertEquals(DebugPhase.FAILED, state.phase)
        assertEquals(DEBUG_ATTACH_FAILED, state.errorCode)
        assertEquals(StepStatus.FAILED, debugTerminalResult(state)!!.status)
    }

    @Test
    fun `attach 同步调用超时判 FAILED 带 DEBUG_ATTACH_TIMEOUT（⑫）`() {
        val state = debugSequence(
            listOf(
                DebugEvent.WaitDebuggerStarted,
                DebugEvent.ClientDetected,
                DebugEvent.AttachFailed(DEBUG_ATTACH_TIMEOUT),
            ),
            clientTimeoutMs,
        )
        assertEquals(DebugPhase.FAILED, state.phase)
        assertEquals(DEBUG_ATTACH_TIMEOUT, state.errorCode)
        assertEquals(DEBUG_ATTACH_TIMEOUT, debugTerminalResult(state)!!.code)
    }

    @Test
    fun `取消判 CANCELLED——SKIPPED 不算失败`() {
        val state = debugSequence(
            listOf(DebugEvent.WaitDebuggerStarted, DebugEvent.Cancelled),
            clientTimeoutMs,
        )
        assertEquals(DebugPhase.CANCELLED, state.phase)
        val result = debugTerminalResult(state)!!
        assertEquals(StepStatus.SKIPPED, result.status)
        assertNull(result.code)
    }

    @Test
    fun `终态不再被后续事件改变`() {
        val attached = debugSequence(
            listOf(
                DebugEvent.WaitDebuggerStarted,
                DebugEvent.ClientDetected,
                DebugEvent.DebuggerAttached,
            ),
            clientTimeoutMs,
        )
        val stillAttached = debugTransition(attached, DebugEvent.Cancelled, clientTimeoutMs)
        assertEquals(DebugPhase.ATTACHED, stillAttached.phase)
    }

    @Test
    fun `未开始的 Elapsed 只累计时间不推进阶段`() {
        val pending = debugTransition(DebugState(), DebugEvent.Elapsed(5_000), clientTimeoutMs)
        assertEquals(DebugPhase.PENDING, pending.phase)
        assertEquals(5_000, pending.elapsedMs)
    }
}
