package com.hangox.intellij.forge

import com.hangox.intellij.forge.model.ForgeSnapshot
import com.hangox.intellij.forge.model.LogEvent
import com.hangox.intellij.forge.model.LogSource
import com.hangox.intellij.forge.model.LogStream
import java.awt.event.MouseWheelEvent
import javax.swing.JTextArea
import javax.swing.SwingUtilities
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertTrue

class LogsPanelTest {
    private fun logs(first: Int) = ForgeSnapshot(
        version = 1,
        recentEvents = List(200) { offset ->
            val id = first + offset
            LogEvent("job", LogSource.RUNNER, null, LogStream.STDOUT, id.toLong(),
                "> Task :service-wallet:copyDebugJniLibsProjectOnly$id")
        },
    )

    private class View(var latest: ForgeSnapshot) {
        val panel = LogsPanel { latest }
        val text = panel.component.viewport.view as JTextArea
        val bar = panel.component.verticalScrollBar

        fun layout() {
            // 无窗口的 Swing 测试须显式布局，让下一拍的滚动读到折行后的真实高度。
            repeat(2) {
                panel.component.doLayout()
                panel.component.viewport.doLayout()
            }
        }

        fun refresh() {
            panel.refresh()
            layout()
        }

        fun assertAtEnd(last: Int) {
            assertTrue(bar.maximum > bar.visibleAmount, "必须真的出现垂直滚动范围")
            assertEquals(bar.maximum, bar.value + bar.visibleAmount)
            assertEquals(0, panel.component.viewport.viewPosition.x)
            assertFalse(panel.component.horizontalScrollBar.isVisible)
            assertTrue(text.text.endsWith("ProjectOnly$last"))
        }
    }

    private fun withPanel(body: View.() -> Unit) {
        lateinit var view: View
        SwingUtilities.invokeAndWait {
            view = View(logs(1)).apply {
                panel.component.setSize(220, 180)
                refresh()
            }
        }
        try {
            view.body()
        } finally {
            SwingUtilities.invokeAndWait { view.panel.dispose() }
        }
    }

    @Test
    fun `首显定位到最新行左侧，同版本新快照可推进，回看和选中时不抢滚动位置`() = withPanel {
        SwingUtilities.invokeAndWait {
            assertAtEnd(200)
            assertTrue(text.lineWrap)
            assertTrue(text.width <= panel.component.viewport.extentSize.width)
            bar.value = bar.maximum / 2
            val position = bar.value
            latest = logs(301)
            refresh()
            assertTrue(text.text.startsWith("> Task :service-wallet:copyDebugJniLibsProjectOnly1\n"))
            assertEquals(position, bar.value)
            bar.value = bar.maximum
            refresh()
        }
        SwingUtilities.invokeAndWait {
            assertAtEnd(500)
            text.select(text.document.length - 3, text.document.length)
            latest = logs(501)
            refresh()
            assertEquals("500", text.selectedText)
            text.select(text.document.length, text.document.length)
            refresh()
        }
        SwingUtilities.invokeAndWait { assertAtEnd(700) }
    }

    @Test
    fun `折行使总高度延迟增加，切回标签后即使快照未变也回到底部，下一批日志继续推进`() = withPanel {
        SwingUtilities.invokeAndWait {
            assertAtEnd(200)
            panel.component.isVisible = false
            panel.component.setSize(110, 180)
            panel.component.isVisible = true
            layout()
            assertTrue(bar.maximum - bar.value - bar.visibleAmount >= 153, "探针须重现没有主动滚动却离底的场景")
            panel.refresh()
        }
        SwingUtilities.invokeAndWait {
            assertAtEnd(200)
            latest = logs(301)
            refresh()
        }
        SwingUtilities.invokeAndWait { assertAtEnd(500) }
    }

    @Test
    fun `滚动位置先变小再缩短总高度，仍有多屏且已到底时继续刷新`() = withPanel {
        SwingUtilities.invokeAndWait {
            assertAtEnd(200)
            // 模拟滚动窗口从大量超长日志切换到更短的 200 行时的分步布局。
            val viewport = panel.component.viewport
            val size = viewport.viewSize
            bar.value -= 1024
            assertEquals(1024, bar.maximum - bar.value - bar.visibleAmount)
            size.height -= 1024
            viewport.viewSize = size
            assertAtEnd(200)
            latest = logs(301)
            refresh()
        }
        SwingUtilities.invokeAndWait { assertAtEnd(500) }
    }

    @Test
    fun `滚轮上翻打断待执行的跟随，拖动时保留旧内容，释放至底部恢复`() = withPanel {
        SwingUtilities.invokeAndWait {
            assertAtEnd(200)
            latest = logs(101)
            refresh()
            val scroll = panel.component
            val wheel = MouseWheelEvent(
                scroll, MouseWheelEvent.MOUSE_WHEEL, 0L, 0, 10, 10, 10, 10, 0,
                false, MouseWheelEvent.WHEEL_UNIT_SCROLL, 3, -3,
            )
            scroll.mouseWheelListeners.forEach { it.mouseWheelMoved(wheel) }
            assertTrue(bar.value + bar.visibleAmount < bar.maximum, "滚轮确实已向上滚动")
        }
        SwingUtilities.invokeAndWait {
            assertTrue(bar.value + bar.visibleAmount < bar.maximum, "排队中的跟随不能覆盖用户上翻")
            latest = logs(501)
            refresh()
            assertTrue(text.text.endsWith("ProjectOnly300"))
            bar.valueIsAdjusting = true
            bar.value = bar.maximum
            refresh()
            assertTrue(text.text.endsWith("ProjectOnly300"))
            bar.valueIsAdjusting = false
            refresh()
        }
        SwingUtilities.invokeAndWait { assertAtEnd(700) }
    }
}
