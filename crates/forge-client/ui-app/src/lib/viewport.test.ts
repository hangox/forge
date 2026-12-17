import { describe, expect, it } from 'vitest'
import {
  clampSidebarWidth,
  DESKTOP_MIN_WIDTH_PX,
  isDesktopViewport,
  logTruncationInfo,
  MODAL_BACKDROP_GRACE_MS,
  shouldAutoScroll,
  shouldIgnoreModalBackdropClick,
  visibleRange,
} from './viewport'

/**
 * 一批从 DOM 回调里抽出来的纯判据。
 *
 * 来源（同一批判据，原值未改，只是从 playwright 探针/页内自测换成了直接断言）：
 * - `shouldAutoScroll` ← `page_log_auto_scroll_and_server_truncation_states`
 *   （qa 实测的缺陷：滚离底部 120px 时复选框仍勾选、暂停从未生效）；
 * - `logTruncationInfo` ← 同一条测试的两层截断分支；
 * - `shouldIgnoreModalBackdropClick` ← `page_modal_backdrop_grace_handles_native_dblclick_second_tap`；
 * - `visibleRange` ← `page_diag_lazy_parsing_memory_guard` 的"窗口有界"那一半。
 *   ⚠️ 它的另一半——**惰性解析**（全量拉回后已解析项数必须为 0）——不在本文件，在
 *   `src/hooks/useDiag.test.tsx`（那里能直接量到"解析了多少项"，纯函数量不到）。
 *   两处合起来才是原来那条判据的完整口径；只看这里会以为空间维度已经覆盖全了。
 * - 接线（滚动监听绑对元素、按钮文案/aria 同步）在 `src/App.test.tsx`，
 *   本文件只保证**纯判据**对——判据对而接线断了，在这一层看不出来。
 */
describe('shouldAutoScroll', () => {
  it('离底 ≤40px 才算"在底部"', () => {
    expect(shouldAutoScroll(0)).toBe(true)
    expect(shouldAutoScroll(40)).toBe(true)
    expect(shouldAutoScroll(41)).toBe(false)
    // qa 实测的那个场景：用户往上翻了 120px，必须停掉自动滚动。
    expect(shouldAutoScroll(120)).toBe(false)
  })
})

describe('logTruncationInfo（两层截断必须分别响）', () => {
  it('两层都真 → 文案里两层都要有', () => {
    const s = logTruncationInfo(true, true)
    expect(s).toContain('日志文件本身已被截断')
    expect(s).toContain('5000 行')
  })
  it('只有文件层 / 只有缓冲层', () => {
    expect(logTruncationInfo(true, false)).toBe('日志文件本身已被截断')
    expect(logTruncationInfo(false, true)).toBe('仅显示最近 5000 行')
  })
  it('都没有 → null（不显示提示条）', () => {
    expect(logTruncationInfo(false, false)).toBeNull()
  })
})

describe('shouldIgnoreModalBackdropClick', () => {
  it('250ms 宽限内的遮罩点击被忽略（原生双击的第二下）', () => {
    expect(shouldIgnoreModalBackdropClick(0)).toBe(true)
    expect(shouldIgnoreModalBackdropClick(MODAL_BACKDROP_GRACE_MS - 1)).toBe(true)
    expect(shouldIgnoreModalBackdropClick(MODAL_BACKDROP_GRACE_MS)).toBe(false)
    expect(shouldIgnoreModalBackdropClick(5000)).toBe(false)
  })
})

describe('visibleRange（虚拟滚动窗口）', () => {
  it('只覆盖可视区 + 上下缓冲，**不是全量**（78k 行建全量 DOM 曾把主线程卡 20s）', () => {
    const { first, end } = visibleRange(0, 660, 78628, 22)
    expect(first).toBe(0)
    // 660/22 = 30 行可视 + 20 行缓冲。
    expect(end).toBe(50)
    expect(end - first).toBeLessThan(200)
  })

  it('滚动后窗口跟着走，且不会越过尾部', () => {
    const { first, end } = visibleRange(22 * 1000, 660, 78628, 22)
    expect(first).toBe(990)
    expect(end).toBe(1040)
    // 贴底时 end 必须被 total 截断（越界会渲染出 undefined 行）。
    const bottom = visibleRange(22 * 78628, 660, 78628, 22)
    expect(bottom.end).toBe(78628)
    expect(bottom.first).toBeLessThan(78628)
  })

  it('空数据不产生负下标', () => {
    expect(visibleRange(0, 660, 0, 22)).toEqual({ first: 0, end: 0 })
    expect(visibleRange(-5, 660, 10, 22).first).toBe(0)
  })
})

describe('clampSidebarWidth', () => {
  it('下限 240，上限 60% 视口', () => {
    expect(clampSidebarWidth(10, 1440)).toBe(240)
    expect(clampSidebarWidth(340, 1440)).toBe(340)
    expect(clampSidebarWidth(2000, 1440)).toBe(864)
  })
  it('小窗口时上限低于下限 —— 取 240（宁可挤正文，也不给一个负宽度）', () => {
    expect(clampSidebarWidth(500, 300)).toBe(240)
  })
})

/**
 * 外壳分流的视口判据（14 号 §三）。
 *
 * ⚠️ 这里的用例是**成对**的（`< 768` 与 `≥ 768` 各一条），因为这条判据的两半各自都能
 * 被一个"更笨的实现"单独满足：恒 `true`（永远 PC）能过 PC 那半、恒 `false`
 * （永远移动）能过移动那半 —— **只写一半等于什么都没验**（docs/testing/09 §㊸）。
 * 边界值 768 单独一条，是为了把 `>` 这个最顺手的写法叉掉（设计稿写的是「≥768px」）。
 */
describe('isDesktopViewport（外壳的分界）', () => {
  it('宽 <768 ⇒ 移动外壳（设计稿预览视口 390 是这一档）', () => {
    expect(isDesktopViewport(390)).toBe(false)
    expect(isDesktopViewport(767)).toBe(false)
    expect(isDesktopViewport(320)).toBe(false)
  })

  it('宽 ≥768 ⇒ PC 外壳（**768 本身算 PC**，"≥768px 自动跳到 PC 版式"）', () => {
    expect(isDesktopViewport(DESKTOP_MIN_WIDTH_PX)).toBe(true)
    expect(isDesktopViewport(768)).toBe(true)
    expect(isDesktopViewport(1024)).toBe(true)
    expect(isDesktopViewport(1440)).toBe(true)
  })

  it('边界两侧只差 1px，方向必须相反（叉掉 `>` 那个最顺手的写法）', () => {
    expect(isDesktopViewport(DESKTOP_MIN_WIDTH_PX - 1)).toBe(false)
    expect(isDesktopViewport(DESKTOP_MIN_WIDTH_PX)).toBe(true)
  })

  it('宽度算不出来（NaN / Infinity）⇒ 不当成 PC，也不抛错', () => {
    // jsdom 与"窗口还没量到"都可能给出非有限值；这条判据会被每帧调用，
    // 抛错会把一次量不准升级成页面崩掉。
    expect(isDesktopViewport(Number.NaN)).toBe(false)
    expect(isDesktopViewport(Number.POSITIVE_INFINITY)).toBe(false)
    expect(isDesktopViewport(Number.NEGATIVE_INFINITY)).toBe(false)
  })
})
