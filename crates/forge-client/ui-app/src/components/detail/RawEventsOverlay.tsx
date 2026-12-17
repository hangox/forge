import { useEffect, useMemo, useRef, useState } from 'react'
import { ArrowLeft, Copy } from 'lucide-react'
import { fmtTime } from '@/lib/format'
import { visibleRange } from '@/lib/viewport'
import type { Diag } from '@/hooks/useDiag'
import type { Envelope, JobDetail } from '@/lib/types'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { Switch } from '@/components/ui/switch'
import { useCopy } from '@/components/useCopy'
import { useI18n } from '@/i18n-react'

/** 行高（设计稿 2.4：26px 固定行高虚拟滚动，只渲染可视区 ± 10 行）。 */
export const RAW_ROW_H = 26
const GRID = 'grid grid-cols-[72px_76px_150px_190px_minmax(0,1fr)] items-center gap-3 px-4'

/**
 * 原始事件流覆盖层：**原样列出含重复的全量事件**。
 *
 * 与概览时间线的分工（设计稿 2.4 的页脚原话）：**时间线按「同类最后一条胜出」渲染，
 * 这里原样列出**——协议没有 seq / 幂等键，同类事件可能因为重连、client 重发而重复出现，
 * 排查时"到底重复了几次、是哪种事件在重复"只能在这一层看见。
 *
 * 三条性能设计（与诊断页同一套，不另发明）：
 * ① 数据一次 HTTP 拉全 + `?after=` 尾随（`useDiag`）；
 * ② 逐行**惰性** `JSON.parse`——只解析可视窗口；
 * ③ DOM 只建可视区（`visibleRange`）。
 * ⚠️ 类型 chip 的计数与逐行类型**与重复统计在同一次分块扫描里算**（`useDiag`），
 * 否则这里又要 regex 扫一遍 78k 行。
 */
export function RawEventsOverlay({
  jobId,
  detail,
  diag,
  onClose,
  toast,
}: {
  jobId: string
  detail: JobDetail | null
  diag: Diag
  onClose: () => void
  toast: (t: string, k?: 'info' | 'error') => void
}) {
  const { t, locale } = useI18n()
  const [query, setQuery] = useState('')
  const [kind, setKind] = useState<string | null>(null)
  const [markDup, setMarkDup] = useState(true)
  const [scrollTop, setScrollTop] = useState(0)
  const [clientHeight, setClientHeight] = useState(600)
  const scrollRef = useRef<HTMLDivElement | null>(null)
  const { flash, copy } = useCopy()

  // events.ndjson 就在 build.log 旁边（同一次构建的 history 目录）。
  const eventsPath = (detail?.buildLogPath || '').replace(/build\.log$/, 'events.ndjson')

  // Esc 返回详情。
  // 🔴 两个细节都不能省（都是被测试当场打出来的）：
  // ① **capture 阶段**：外壳的 Esc 链（`App.tsx`：先关对话框、再收日志最大化）注册在
  //    window 的冒泡阶段。冒泡阶段的两个监听器按**注册顺序**跑，而"子 effect 先于父 effect"
  //    这个前提不是语言保证；capture 阶段则**结构上**早于冒泡 ⇒ 不依赖注册顺序。
  // ② `stopImmediatePropagation`：不然一次 Esc 会同时退全屏 / 关覆盖层，用户看到两层一起动。
  // ③ **对话框优先**（设计稿的 Esc 顺序：先关对话框、再退全屏/覆盖层）：`#ui-modal` 是外壳
  //    与测试都在用的既有钩子，它在就说明对话框开着 ⇒ 这一层不动，让外壳按原优先级处理。
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== 'Escape') return
      if (document.querySelector('#ui-modal')) return
      e.stopImmediatePropagation()
      onClose()
    }
    window.addEventListener('keydown', onKey, true)
    return () => window.removeEventListener('keydown', onKey, true)
  }, [onClose])

  // 覆盖层打开期间锁页面滚动（与日志全屏同款）。
  useEffect(() => {
    const prev = document.body.style.overflow
    document.body.style.overflow = 'hidden'
    return () => {
      document.body.style.overflow = prev
    }
  }, [])

  // 可视区的行号表。⚠️ 只在**用户输入/类型/数据版本**变化时重算，不随每帧重算。
  const rows = useMemo(() => {
    const q = query.trim().toLowerCase()
    const out: number[] = []
    for (let i = 0; i < diag.raw.length; i++) {
      if (kind && diag.kinds[i] !== kind) continue
      if (q && !diag.raw[i].toLowerCase().includes(q)) continue
      out.push(i)
    }
    return out
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [diag.raw.length, diag.version, query, kind])

  const total = rows.length
  const { first, end } = useMemo(() => visibleRange(scrollTop, clientHeight, total, RAW_ROW_H), [scrollTop, clientHeight, total])

  useEffect(() => {
    const el = scrollRef.current
    if (el) setClientHeight(el.clientHeight)
  }, [diag.version])

  const chips = useMemo(
    () => [...diag.kindCounts.entries()].sort((a, b) => b[1] - a[1]),
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [diag.version, diag.raw.length],
  )

  const visible: React.ReactNode[] = []
  for (let i = first; i < end; i++) visible.push(<RawRow key={rows[i]} index={rows[i]} diag={diag} markDup={markDup} />)

  return (
    <div className="fixed inset-0 z-45 flex flex-col bg-background text-foreground" id="raw-overlay">
      <div className="flex shrink-0 flex-wrap items-center gap-2.5 border-b border-border px-4 py-2.5 text-xs">
        <Button type="button" variant="outline" size="sm" className="h-6.5 gap-1 px-2 text-[11px]" id="raw-close" onClick={onClose}>
          <ArrowLeft className="size-3" />
          {t('返回详情')}
        </Button>
        <span className="font-semibold">{t('原始事件流')}</span>
        <span className="font-mono text-muted-foreground">{jobId} · events.ndjson</span>
        <div className="relative min-w-[120px] flex-[0_1_220px]">
          <Input
            type="search"
            id="raw-filter"
            value={query}
            onChange={(e) => setQuery(e.target.value)}
            placeholder={t('过滤内容 / 类型')}
            aria-label={t('过滤原始事件')}
            className="h-6.5 font-mono text-[11px]"
          />
        </div>
        <div className="flex flex-wrap gap-1">
          {/* 「全部 N」恒在最前且默认选中（设计稿 2.4）。它就是 `kind === null` 那一态——
              不需要另一份状态，否则"选中的是全部"和"没选任何类型"会成为两个含义相同的值。 */}
          <button
            type="button"
            data-raw-chip="all"
            onClick={() => setKind(null)}
            className={`inline-flex h-5.5 items-center gap-1 rounded-4xl border px-2 font-mono text-[11px] whitespace-nowrap ${
              kind === null ? 'border-primary bg-accent text-accent-foreground' : 'border-border'
            }`}
          >
            {t('全部')}
            <span className="opacity-60">{diag.raw.length}</span>
          </button>
          {chips.map(([k, n]) => (
            <button
              key={k}
              type="button"
              data-raw-chip={k}
              onClick={() => setKind((prev) => (prev === k ? null : k))}
              className={`inline-flex h-5.5 items-center gap-1 rounded-4xl border px-2 font-mono text-[11px] whitespace-nowrap ${
                kind === k ? 'border-primary bg-accent text-accent-foreground' : 'border-border'
              }`}
            >
              {k}
              <span className="opacity-60">{n}</span>
            </button>
          ))}
          {diag.scanning ? <span className="self-center text-[11px] text-muted-foreground">{t('统计中…')}</span> : null}
        </div>
        <label className="flex items-center gap-1.5 whitespace-nowrap text-muted-foreground" title="把与前一条同类同内容的事件标灰">
          <Switch id="raw-dup-switch" checked={markDup} onCheckedChange={setMarkDup} />
          {t('标出重复')}
        </label>
        <span className="ml-auto whitespace-nowrap tabular-nums text-muted-foreground" id="raw-count">
          {locale === 'en-US' ? `${total} / ${diag.raw.length} records · ${diag.dupCount} duplicates` : `${total} / ${diag.raw.length} 条 · 重复 ${diag.dupCount} 条`}
        </span>
        <Button
          type="button"
          variant="outline"
          size="sm"
          className="h-6.5 gap-1 px-2 text-[11px]"
          id="raw-copy-path"
          title={t('复制 events.ndjson 路径')}
          disabled={!eventsPath}
          onClick={() => copy(eventsPath, { flash: '已复制', ok: '已复制 events.ndjson 路径', fail: '复制失败，请检查浏览器权限' }, toast)}
        >
          <Copy className="size-3" />
          {flash ?? t('events.ndjson 路径')}
        </Button>
      </div>

      <div className={`${GRID} shrink-0 border-b border-border bg-muted py-1.5 text-[11px] font-medium text-muted-foreground`}>
        <span>localSeq</span>
        <span>recvAt</span>
        <span>invocation</span>
        <span>type</span>
        <span>payload</span>
      </div>

      <div
        ref={scrollRef}
        id="raw-scroll"
        className="min-h-0 flex-1 overflow-auto font-mono text-[11px]"
        onScroll={(e) => setScrollTop(e.currentTarget.scrollTop)}
      >
        {diag.state === 'loading' ? (
          <div className="p-6 text-center text-muted-foreground">{t('正在加载全量原始事件流…')}</div>
        ) : diag.error ? (
          <div className="p-6 text-center text-destructive">加载失败：{diag.error}</div>
        ) : diag.raw.length === 0 ? (
          <div className="p-6 text-center text-muted-foreground">{t('这个构建还没有事件记录')}</div>
        ) : total === 0 ? (
          <div className="p-6 text-center text-muted-foreground">{t('没有匹配过滤条件的事件')}</div>
        ) : (
          <div className="relative" style={{ height: `${total * RAW_ROW_H}px` }}>
            <div className="absolute inset-x-0" style={{ top: `${first * RAW_ROW_H}px` }}>
              {visible}
            </div>
          </div>
        )}
      </div>

      <div className="flex shrink-0 items-center gap-3 border-t border-border px-4 py-1.5 text-[11px] text-muted-foreground">
        事件协议没有 seq / 幂等键，同类事件可能重复出现（重连、client 重发）。时间线按「同类最后一条胜出」渲染；这里原样列出。
        <span className="ml-auto whitespace-nowrap">{t('Esc 返回')}</span>
      </div>
    </div>
  )
}

/** 一行：**惰性解析**（`diag.parseRow` 命中缓存后不再 parse）。 */
function RawRow({ index, diag, markDup }: { index: number; diag: Diag; markDup: boolean }) {
  const dup = markDup && diag.dup[index] === 1
  const env = diag.parseRow(index) as Envelope | null
  if (!env) {
    return (
      <div className={`${GRID} h-6.5 border-b border-border text-muted-foreground`}>
        <span className="tabular-nums">{index}</span>
        <span>—</span>
        <span>—</span>
        <span>（无法解析的行）</span>
        <span />
      </div>
    )
  }
  const ev = env.event || ({} as Envelope['event'])
  return (
    <div
      className={`${GRID} h-6.5 border-b border-border whitespace-nowrap ${dup ? 'text-muted-foreground opacity-70' : ''}`}
      data-raw-row={index}
    >
      <span className="truncate tabular-nums text-muted-foreground">{String(env.localSeq)}</span>
      <span className="truncate text-muted-foreground">{fmtTime(env.recvAtMs)}</span>
      <span className="truncate text-muted-foreground" title={env.invocationId}>
        {env.invocationId}
      </span>
      <span className="flex items-center gap-1.5 overflow-hidden">
        <span className="size-1.5 shrink-0 rounded-full bg-primary" />
        <span className="truncate font-medium">{String(ev.event)}</span>
        {dup ? (
          <Badge variant="outline" className="h-4 shrink-0 px-1 text-[10px] text-muted-foreground">
            重复
          </Badge>
        ) : null}
      </span>
      <span className="truncate" title={JSON.stringify(ev)}>
        {JSON.stringify(ev)}
      </span>
    </div>
  )
}
