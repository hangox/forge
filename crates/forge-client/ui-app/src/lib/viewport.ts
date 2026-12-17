/**
 * 视图层的一批纯判据——**从旧页面的 DOM 代码里抽出来的**。
 *
 * 抽出来的理由：这些每一条都对应一次真实回归（reviewer/qa 打穿过），而它们原先都
 * 埋在事件回调里，只能靠 playwright 探针间接观察。变成纯函数之后，同一批判据可以直接断言。
 */

/** 触底判定的容差（px）：离底 ≤40px 才算"在底部"。 */
export const AUTOSCROLL_TOLERANCE_PX = 40

/** 离底 ≤40px ⇒ 用户仍想看最新行；超过 ⇒ 用户主动往上翻了，别抢他的滚动位置。 */
export function shouldAutoScroll(distanceFromBottom: number): boolean {
  return distanceFromBottom <= AUTOSCROLL_TOLERANCE_PX
}

/**
 * 日志截断提示文案。**两层截断必须分别响**：
 * - `file`：文件/采集层截断（meta.truncated）——日志本身就不完整；
 * - `buffer`：浏览器侧只保留最近 5000 行。
 * 🔴 旧缺陷：meta=true 但页面只加载了 1725 行时旧逻辑静默（两层混成一层看就漏了）。
 */
export function logTruncationInfo(fileTruncated: boolean, bufferTruncated: boolean): string | null {
  if (fileTruncated && bufferTruncated) return '日志文件本身已被截断；页面也仅保留最近 5000 行'
  if (fileTruncated) return '日志文件本身已被截断'
  if (bufferTruncated) return '仅显示最近 5000 行'
  return null
}

/**
 * 虚拟滚动的可视窗口（诊断页 78k 行只能建可视区的 DOM）。
 * 上下各留 10 行 / 20 行缓冲，滚动时不闪白。
 */
export function visibleRange(scrollTop: number, clientHeight: number, total: number, rowHeight: number): { first: number; end: number } {
  const first = Math.max(0, Math.floor(scrollTop / rowHeight) - 10)
  const count = Math.ceil(clientHeight / rowHeight) + 20
  return { first, end: Math.min(total, first + count) }
}

/**
 * 原生双击的**第二下**会落在 modal 渲染之后的遮罩上。
 * 若无宽限，用户体感是"确认框开了又立刻消失"（POST 没发出，但看起来像没点上）。
 * 确认按钮不受此宽限影响。
 */
export const MODAL_BACKDROP_GRACE_MS = 250

export function shouldIgnoreModalBackdropClick(elapsedMs: number): boolean {
  return elapsedMs < MODAL_BACKDROP_GRACE_MS
}

/** 侧栏宽度：下限 240px，上限 60% 视口（再宽就没有正文的位置了）。 */
export const SIDEBAR_MIN_PX = 240
export const SIDEBAR_WIDTH_KEY = 'forge-ui-sidebar-width'

export function clampSidebarWidth(width: number, viewportWidth: number): number {
  return Math.max(SIDEBAR_MIN_PX, Math.min(Math.floor(viewportWidth * 0.6), Math.round(width)))
}

/* ════════════════════════════════════════════════════════════════════════════
 * 外壳分流的视口判据（14 号 §三）
 * ════════════════════════════════════════════════════════════════════════════ */

/**
 * PC 外壳的最小视口宽度（px）。
 *
 * 🔴 **这个数不是随手定的**：设计稿原型条逐字写着「桌面版 ≥768px 自动跳到 PC 版式」，
 * 14 号 §三 把它定为两套外壳的唯一分界。改它等于改分界本身——
 * 而两端的信息架构不同（三栏 ⇄ 单列两级），错分一档不是"样式差一点"，
 * 是给用户一整屏他不该看到的东西。改之前先读 14 号 §三 与 §七 Q6。
 */
export const DESKTOP_MIN_WIDTH_PX = 768

/**
 * 宽度 ⇒ 用哪套外壳。**纯函数**：不读 `window`、不碰 DOM，所以能直接断言边界。
 *
 * - `width >= 768` ⇒ PC 外壳（设计稿写的是「≥768px 自动跳到 PC 版式」，**边界值 768 算 PC**）；
 * - 其余（含 `< 768`）⇒ 移动外壳。
 *
 * ⚠️ **非有限值（`NaN` / `Infinity`）返回 false（按移动处理）**，并在调用方保证宽度有限
 * （见 `hooks/useViewportShell.ts` 的 `readViewportWidth`）。
 * 这里**不**把"算不出宽度"当成 PC —— 那会让一个本该走移动外壳的调用点静默拿到 PC 分支；
 * 但也**不抛错**，因为这条判据会被每帧调用，抛错会把一次量不准变成页面崩掉。
 *
 * ⚠️ 有意**不做**"用户手动切换外壳"的开关：14 号 §七 Q6 裁定本轮按纯视口判据
 * （手机横屏 >768 就跳 PC 版式，不做例外）。
 */
export function isDesktopViewport(width: number): boolean {
  if (!Number.isFinite(width)) return false
  return width >= DESKTOP_MIN_WIDTH_PX
}
