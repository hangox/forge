import { useEffect, useMemo, useRef, useState } from 'react'
import type { Diag } from '@/hooks/useDiag'
import type { Envelope } from '@/lib/types'
import { visibleRange } from '@/lib/viewport'
import { Badge } from '@/components/ui/badge'
import { useI18n } from '@/i18n-react'

/** 行高（虚拟滚动按它换算可视窗口；与 `index.css` 里 `.drow` 的 height 必须一致）。 */
const DIAG_ROW_H = 22

/**
 * 诊断页：**原样展示含重复的原始事件流**。
 *
 * SPEC 明文要求重复必须看得见——所以这里既不做去重、也不过滤 log 行（与概览流相反）。
 * 代价是 78k 行级别的数据量，于是三件套：raw 一次拉全、逐行惰性 `JSON.parse`、
 * DOM 只建可视区（虚拟滚动）。旧页面在用户机上弹过「页面无响应」，这三条都是为它准备的。
 */
export function DiagPane({ diag, visible }: { diag: Diag; visible: boolean }) {
  const { t, locale } = useI18n()
  const scrollRef = useRef<HTMLDivElement | null>(null)
  const [scrollTop, setScrollTop] = useState(0)
  const [clientHeight, setClientHeight] = useState(600)

  const total = diag.raw.length
  const { first, end } = useMemo(() => visibleRange(scrollTop, clientHeight, total, DIAG_ROW_H), [scrollTop, clientHeight, total])

  // 容器高度随窗口/标签切换变化——每次数据变化后重新量一次。
  useEffect(() => {
    const el = scrollRef.current
    if (el) setClientHeight(el.clientHeight)
  }, [diag.version, visible])

  const rows: React.ReactNode[] = []
  for (let i = first; i < end; i++) rows.push(<DiagRow key={i} index={i} diag={diag} />)

  return (
    <div className={`pane min-h-0 flex-1 ${visible ? 'flex flex-col' : 'hidden'}`} id="pane-diag">
      <div id="diag-head" className="mb-2 shrink-0 px-1 text-xs text-muted-foreground">
        {diag.state === 'loading' ? (
          t('正在加载全量原始事件流…')
        ) : diag.error ? (
          `${t('加载失败')}：${diag.error}`
        ) : diag.state === 'idle' ? (
          t('（打开时加载全量原始事件流）')
        ) : (
          <>
            {t('原始事件流')}（{locale === 'en-US' ? `${total} records` : `共 ${total} 条`}
            {diag.dupCount ? (
              <>
                ，<span className="text-amber-600">{locale === 'en-US' ? `duplicate ${diag.dupCount} records` : `重复 ${diag.dupCount} 条`}</span>
              </>
            ) : null}
            {diag.scanning ? (locale === 'en-US' ? ', counting duplicates…' : '，重复统计进行中…') : ''}）——{locale === 'en-US' ? 'events may repeat because the protocol has no sequence or idempotency key; the timeline uses the last event of each kind, while duplicates remain visible here.' : '事件协议没有 seq/幂等键，同类事件可能重复出现；时间线按「同类事件最后一条胜出」渲染，重复在这里原样可见。'}
          </>
        )}
      </div>
      <div
        id="diag-scroll"
        ref={scrollRef}
        className="relative min-h-0 flex-1 overflow-auto rounded-lg border border-border bg-background"
        onScroll={(e) => setScrollTop(e.currentTarget.scrollTop)}
      >
        <div id="diag-spacer" className="relative" style={{ height: `${total * DIAG_ROW_H + 24}px` }}>
          <div className="absolute inset-x-0" style={{ top: `${first * DIAG_ROW_H}px` }}>
            {total ? (
              <div className="dhead">
                <span>localSeq</span>
                <span>invocation</span>
                <span>{t('类型')}</span>
                <span>{t('内容')}</span>
              </div>
            ) : null}
            {rows}
          </div>
        </div>
      </div>
    </div>
  )
}

/** 一行：**惰性解析**（`diag.parseRow` 命中缓存后不再 parse）。 */
function DiagRow({ index, diag }: { index: number; diag: Diag }) {
  const { t } = useI18n()
  const dup = diag.dup[index] === 1
  const env = diag.parseRow(index) as Envelope | null
  if (!env) {
    return (
      <div className={`drow${dup ? ' dup' : ''}`}>
        <span className="font-mono text-muted-foreground">{index}</span>
        <span className="text-muted-foreground">{t('（无法解析的行）')}</span>
      </div>
    )
  }
  const ev = env.event || ({} as Envelope['event'])
  const inv = env.invocationId || ''
  return (
    <div className={`drow${dup ? ' dup' : ''}`}>
      <span className="font-mono tabular-nums text-muted-foreground">{String(env.localSeq)}</span>
      <span className="truncate font-mono text-muted-foreground" title={inv}>
        {inv.slice(0, 14)}
      </span>
      <span className="truncate font-medium">{String(ev.event)}</span>
      <span className="truncate font-mono text-muted-foreground">
        {dup ? (
          <Badge variant="outline" className="mr-1 h-4 border-amber-500 px-1 text-[10px] text-amber-600">
            {t('重复')}
          </Badge>
        ) : null}
        {JSON.stringify(ev).slice(0, 120)}
      </span>
    </div>
  )
}
