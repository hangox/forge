// manager/web/src/lib/virtual-log-list.ts
//
// 可变高度日志行的纯布局计算。React 组件只负责测量真实行高和维护 scrollTop；这里负责
// 前缀高度、二分定位与历史 prepend 的锚点换算，避免把 DOM 数量或总行数当成滚动位置。

export interface VirtualRange {
  start: number
  end: number
  totalHeight: number
  top: number
  bottom: number
}

export type ScrollAnchor = { id: string; top: number }

/** 返回首个与当前 scrollTop 相交的稳定行及其相对 viewport 顶端的像素偏移。 */
export function firstVisibleAnchor(ids: readonly string[], offsets: readonly number[], scrollTop: number): ScrollAnchor | null {
  if (ids.length === 0) return null
  let low = 0
  let high = ids.length
  const target = Math.max(0, scrollTop)
  while (low < high) {
    const middle = Math.floor((low + high) / 2)
    if (offsets[middle + 1] <= target) low = middle + 1
    else high = middle
  }
  const index = Math.min(low, ids.length - 1)
  return { id: ids[index], top: offsets[index] - scrollTop }
}

export interface VirtualRangeOptions {
  ids: readonly string[]
  heights?: ReadonlyMap<string, number>
  estimatedHeight?: number
  scrollTop: number
  viewportHeight: number
  overscan?: number
}

export function buildOffsets(
  ids: readonly string[],
  heights: ReadonlyMap<string, number> = new Map(),
  estimatedHeight = 24,
): number[] {
  const estimate = Math.max(1, estimatedHeight)
  const offsets = [0]
  for (const id of ids) {
    const height = heights.get(id)
    offsets.push(offsets.at(-1)! + (height !== undefined && height > 0 ? height : estimate))
  }
  return offsets
}

/** 找到第一个与 [position, +∞) 相交的行。 */
function firstIndexAtOrAfter(offsets: readonly number[], position: number): number {
  let low = 0
  let high = offsets.length - 1
  const target = Math.max(0, position)
  while (low < high) {
    const middle = Math.floor((low + high) / 2)
    if (offsets[middle + 1] <= target) low = middle + 1
    else high = middle
  }
  return Math.min(low, Math.max(0, offsets.length - 2))
}

/** 找到第一个完全位于 position 之后的边界，返回行数组的 end（排他）。 */
function endIndexAfter(offsets: readonly number[], position: number): number {
  let low = 0
  let high = offsets.length - 1
  const target = Math.max(0, position)
  while (low < high) {
    const middle = Math.floor((low + high) / 2)
    if (offsets[middle] < target) low = middle + 1
    else high = middle
  }
  return Math.max(0, Math.min(low, offsets.length - 1))
}

export function getVirtualRange(options: VirtualRangeOptions): VirtualRange {
  const { ids } = options
  if (ids.length === 0) return { start: 0, end: 0, totalHeight: 0, top: 0, bottom: 0 }

  const offsets = buildOffsets(ids, options.heights, options.estimatedHeight)
  const overscan = Math.max(0, Math.floor(options.overscan ?? 6))
  const first = firstIndexAtOrAfter(offsets, options.scrollTop)
  const last = endIndexAfter(offsets, options.scrollTop + Math.max(0, options.viewportHeight))
  const start = Math.max(0, first - overscan)
  const end = Math.min(ids.length, Math.max(first + 1, last) + overscan)

  return {
    start,
    end,
    totalHeight: offsets.at(-1)!,
    top: offsets[start],
    bottom: offsets[end],
  }
}

export function rowOffset(
  ids: readonly string[],
  rowId: string,
  heights: ReadonlyMap<string, number> = new Map(),
  estimatedHeight = 24,
): number | null {
  const index = ids.indexOf(rowId)
  if (index < 0) return null
  return buildOffsets(ids, heights, estimatedHeight)[index]
}

/**
 * 历史 prepend 后把同一稳定行恢复到原来的 viewport 像素位置。
 * 若锚点已不在新窗口，返回 null；调用方应保留当前 scrollTop，而不是猜总高度。
 */
export function scrollTopForAnchor(options: {
  ids: readonly string[]
  anchorId: string
  anchorOffset: number
  heights?: ReadonlyMap<string, number>
  estimatedHeight?: number
}): number | null {
  const offset = rowOffset(options.ids, options.anchorId, options.heights, options.estimatedHeight)
  if (offset === null) return null
  return Math.max(0, offset - options.anchorOffset)
}

/** 5000 行窗口满后，用尾行身份而不是 rows.length 判断是否有新内容。 */
export function didTailChange(previousTailId: string | null, nextTailId: string | null): boolean {
  return previousTailId !== nextTailId
}
