// manager/web/src/components/virtual-log-list.tsx
//
// 日志专用可变高度虚拟列表。窗口本身已由 log-window.ts 限制在 5000 行/4 MiB，
// 这里再把 DOM 限制在视口 + overscan；行高由 ResizeObserver 测量，换行、全屏和窗口
// resize 都会重新计算布局。它不把 rows.length 当作贴底信号，而是比较尾行稳定 id。

import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState, type ReactNode } from 'react'
import { buildOffsets, didTailChange, firstVisibleAnchor, getVirtualRange, type ScrollAnchor } from '@/lib/virtual-log-list'
import type { LogRow } from '@/lib/log-window'

const ESTIMATED_ROW_HEIGHT = 24
const OVERSCAN_ROWS = 8
const BOTTOM_SNAP_PX = 40
const TOP_LOAD_THRESHOLD_PX = 80

type MeasureHandler = (id: string, height: number) => void

function MeasuredRow({
  row,
  top,
  children,
  onMeasured,
}: {
  row: LogRow
  top: number
  children: ReactNode
  onMeasured: MeasureHandler
}) {
  const ref = useRef<HTMLDivElement>(null)

  useLayoutEffect(() => {
    const element = ref.current
    if (!element) return
    const measure = () => onMeasured(row.id, element.getBoundingClientRect().height)
    measure()
    if (typeof ResizeObserver === 'undefined') return
    const observer = new ResizeObserver(measure)
    observer.observe(element)
    return () => observer.disconnect()
  }, [onMeasured, row.id])

  return (
    <div
      ref={ref}
      data-log-row-id={row.id}
      style={{ position: 'absolute', top, left: 0, right: 0 }}
    >
      {children}
    </div>
  )
}

export interface VirtualLogListProps {
  rows: readonly LogRow[]
  wrapLines: boolean
  autoScroll: boolean
  onAutoScrollChange: (enabled: boolean) => void
  onReachTop?: () => void
  renderRow: (row: LogRow) => ReactNode
  className?: string
  'aria-label'?: string
}

export function VirtualLogList({
  rows,
  wrapLines,
  autoScroll,
  onAutoScrollChange,
  onReachTop,
  renderRow,
  className,
  'aria-label': ariaLabel = '构建日志',
}: VirtualLogListProps) {
  const containerRef = useRef<HTMLDivElement>(null)
  const [scrollTop, setScrollTop] = useState(0)
  const [viewportHeight, setViewportHeight] = useState(0)
  const [heights, setHeights] = useState<Map<string, number>>(() => new Map())
  const scrollFrameRef = useRef<number | null>(null)
  const topNotifiedRef = useRef(false)
  const previousTailIdRef = useRef<string | null>(rows.at(-1)?.id ?? null)
  // 初次挂载也要贴到尾部；否则 autoScroll=true 只会在收到下一行后才生效。
  const previousRowsLengthRef = useRef(0)
  const previousAnchorRef = useRef<ScrollAnchor | null>(null)
  const programmaticScrollTopRef = useRef<number | null>(null)

  const ids = useMemo(() => rows.map((row) => row.id), [rows])
  const offsets = useMemo(() => buildOffsets(ids, heights, ESTIMATED_ROW_HEIGHT), [ids, heights])
  const range = useMemo(
    () => getVirtualRange({ ids, heights, estimatedHeight: ESTIMATED_ROW_HEIGHT, scrollTop, viewportHeight, overscan: OVERSCAN_ROWS }),
    [ids, heights, scrollTop, viewportHeight],
  )

  const measure = useCallback<MeasureHandler>((id, height) => {
    if (!Number.isFinite(height) || height <= 0) return
    setHeights((previous) => {
      const old = previous.get(id)
      if (old !== undefined && Math.abs(old - height) < 0.5) return previous
      const next = new Map(previous)
      next.set(id, height)
      return next
    })
  }, [])

  const scrollToBottom = useCallback((element: HTMLDivElement) => {
    element.scrollTop = element.scrollHeight
    // 赋值 scrollTop 不保证触发 scroll 事件；同步更新虚拟范围，否则实际滚动条已在
    // 尾部但仍渲染首屏行，表现为“贴底却看不到最新日志”。
    programmaticScrollTopRef.current = element.scrollTop
    setScrollTop(element.scrollTop)
  }, [])

  const readViewport = useCallback(() => {
    const element = containerRef.current
    if (!element) return
    setViewportHeight(element.clientHeight)
    setScrollTop(element.scrollTop)
  }, [])

  useLayoutEffect(() => {
    readViewport()
  }, [readViewport, wrapLines])

  useEffect(() => {
    const element = containerRef.current
    if (!element) return
    if (typeof ResizeObserver === 'undefined') return
    const observer = new ResizeObserver(() => {
      readViewport()
      if (autoScroll) scrollToBottom(element)
    })
    observer.observe(element)
    return () => observer.disconnect()
  }, [autoScroll, readViewport, scrollToBottom])

  useLayoutEffect(() => {
    const element = containerRef.current
    if (!element) return

    const previousTailId = previousTailIdRef.current
    const nextTailId = rows.at(-1)?.id ?? null
    if (autoScroll && (didTailChange(previousTailId, nextTailId) || previousRowsLengthRef.current === 0)) {
      scrollToBottom(element)
    }
    previousTailIdRef.current = nextTailId

    // autoScroll 关闭时，任何上方行的真实高度变化（prepend、ResizeObserver 测量、换行）
    // 都按“第一可见稳定 id + 其像素偏移”恢复，而不是只在 prepend 时累加总高度。
    // 同时禁用浏览器原生 scroll anchoring，避免浏览器补偿与这里的补偿叠加。
    if (!autoScroll && previousAnchorRef.current) {
      const anchor = previousAnchorRef.current
      const anchorIndex = ids.indexOf(anchor.id)
      if (anchorIndex >= 0) {
        const nextScrollTop = Math.max(0, offsets[anchorIndex] - anchor.top)
        if (Math.abs(nextScrollTop - element.scrollTop) > 0.5) {
          element.scrollTop = nextScrollTop
          programmaticScrollTopRef.current = element.scrollTop
          setScrollTop(element.scrollTop)
        }
      }
    }
    previousAnchorRef.current = firstVisibleAnchor(ids, offsets, element.scrollTop)
    previousRowsLengthRef.current = rows.length
  }, [autoScroll, heights, ids, offsets, rows, scrollToBottom, wrapLines])

  const handleScroll = () => {
    const element = containerRef.current
    if (!element) return
    if (scrollFrameRef.current !== null) cancelAnimationFrame(scrollFrameRef.current)
    scrollFrameRef.current = requestAnimationFrame(() => {
      scrollFrameRef.current = null
      const nextScrollTop = element.scrollTop
      const isProgrammatic = programmaticScrollTopRef.current === nextScrollTop
      programmaticScrollTopRef.current = null
      if (!isProgrammatic) previousAnchorRef.current = firstVisibleAnchor(ids, offsets, nextScrollTop)
      setScrollTop(nextScrollTop)
      const distanceFromBottom = element.scrollHeight - nextScrollTop - element.clientHeight
      const atBottom = distanceFromBottom <= BOTTOM_SNAP_PX
      if (atBottom !== autoScroll) onAutoScrollChange(atBottom)

      const atTop = nextScrollTop <= TOP_LOAD_THRESHOLD_PX
      if (atTop && !topNotifiedRef.current) {
        topNotifiedRef.current = true
        onReachTop?.()
      } else if (!atTop) {
        topNotifiedRef.current = false
      }
    })
  }

  useEffect(() => () => {
    if (scrollFrameRef.current !== null) cancelAnimationFrame(scrollFrameRef.current)
  }, [])

  return (
    <div
      ref={containerRef}
      onScroll={handleScroll}
      className={className}
      style={{ overflowAnchor: 'none' }}
      data-log-virtual-list="true"
      role="log"
      aria-live="off"
      aria-label={ariaLabel}
      data-wrap-lines={wrapLines ? 'true' : 'false'}
    >
      <div style={{ position: 'relative', height: range.totalHeight, minHeight: '100%' }}>
        {rows.slice(range.start, range.end).map((row, offsetIndex) => {
          const index = range.start + offsetIndex
          return (
            <MeasuredRow key={row.id} row={row} top={offsets[index]} onMeasured={measure}>
              {renderRow(row)}
            </MeasuredRow>
          )
        })}
      </div>
    </div>
  )
}
