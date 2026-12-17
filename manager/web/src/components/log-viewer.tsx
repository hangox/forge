// manager/web/src/components/log-viewer.tsx
//
// 构建日志的显示层：网络窗口由 use-job-log-view 管理，页面窗口由 log-window.ts 限制在
// 5000 行/4 MiB，这里只负责筛选、ANSI 展示、历史/实时状态和下载入口。VirtualLogList
// 负责变高行虚拟化，因此 DOM 数量跟视口和 overscan 相关，不跟日志总量线性增长。
//
// manager 不保存日志副本，只做代理。日志不可达时下载入口必须同步失效；新协议不被旧
// runner 支持时则显示升级提示，但仍保留原始文件下载，不把旧 SSE 全量回放当作退路。
//
// 【行首时间戳（2026-09-15）】runner 现在给每行打 `[HH:MM:SS] `（本地时间），这里把它拆出来
// 单独渲染成灰色等宽字，正文才进 ANSI 解析。拆分逻辑在 `lib/log-line.ts`（纯函数、有单测），
// 「拆不出来的行怎么办」与缓存键的理由都写在那里。**下载入口不做任何处理**——它透传 runner
// 落盘的原文件，文件里自然就带 `[HH:MM:SS] ` 文本（改落盘格式是这次改动的本来目的）。

import { memo, useEffect, useMemo, useState, type CSSProperties } from 'react'
import Anser from 'anser'
import { Maximize2, Minimize2 } from 'lucide-react'
import { Input } from '@/components/ui/input'
import { Switch } from '@/components/ui/switch'
import { Button } from '@/components/ui/button'
import { cn } from '@/lib/utils'
import type { LogUnavailable } from '@/lib/use-job-events'
import { Localized, useLocale } from '@/lib/i18n'
import { logLineMatchesFilter, splitLogTimestamp } from '@/lib/log-line'
import type { LogRow } from '@/lib/log-window'
import { VirtualLogList } from './virtual-log-list'

const MAX_ANSI_CACHE_ENTRIES = 6_000

type AnsiSegment = {
  content: string
  fg?: string
  bg?: string
  decorations: string[]
}

const ansiCache = new Map<string, { line: string; segments: AnsiSegment[] }>()

function parseAnsi(id: string, line: string): AnsiSegment[] {
  const cached = ansiCache.get(id)
  if (cached?.line === line) return cached.segments

  const segments = Anser.ansiToJson(line, { remove_empty: false }) as AnsiSegment[]
  ansiCache.delete(id)
  ansiCache.set(id, { line, segments })
  while (ansiCache.size > MAX_ANSI_CACHE_ENTRIES) {
    ansiCache.delete(ansiCache.keys().next().value!)
  }
  return segments
}

const AnsiLine = memo(function AnsiLine({ id, line, filter }: { id: string; line: string; filter: string }) {
  const segments = useMemo(() => parseAnsi(id, line), [id, line])
  const lowerFilter = filter.toLowerCase()

  return (
    <>
      {segments.map((seg, index) => {
        const style: CSSProperties = {}
        if (seg.fg) style.color = seg.fg
        if (seg.bg) style.backgroundColor = seg.bg
        if (seg.decorations.includes('bold')) style.fontWeight = 700
        if (seg.decorations.includes('italic')) style.fontStyle = 'italic'
        if (seg.decorations.includes('underline')) style.textDecoration = 'underline'

        if (!lowerFilter) return <span key={index} style={style}>{seg.content}</span>

        const lowerContent = seg.content.toLowerCase()
        const matchIndex = lowerContent.indexOf(lowerFilter)
        if (matchIndex === -1) return <span key={index} style={style}>{seg.content}</span>
        const before = seg.content.slice(0, matchIndex)
        const match = seg.content.slice(matchIndex, matchIndex + filter.length)
        const after = seg.content.slice(matchIndex + filter.length)
        return (
          <span key={index} style={style}>
            {before}
            <mark className="rounded-sm bg-amber-400/70 text-[#0d1117]">{match}</mark>
            {after}
          </span>
        )
      })}
    </>
  )
})

const UNAVAILABLE_TITLE: Record<LogUnavailable['kind'], string> = {
  tunnelUnavailable: '这台 runner 当前不可达，日志暂时翻查不了',
  tunnelRequestFailed: 'runner 可达，但这次日志请求失败',
  streamFailed: '日志流未能建立',
  logsGone: '这次构建的日志已经不在了',
  notStartedYet: '构建还没开始执行',
  neverRan: '这次构建没有产生日志',
  sessionExpired: '会话已过期',
  unsupported: '这台 runner 尚不支持按需日志浏览',
}

/** 英文侧与 `UNAVAILABLE_TITLE` 一一对应；键集合必须与 `LogUnavailable['kind']` 一样全，
 *  少一个 `Record<…>` 直接编译不过（这正是要的：将来加 kind 时漏一个会当场报错）。 */
const UNAVAILABLE_TITLE_EN: Record<LogUnavailable['kind'], string> = {
  tunnelUnavailable: 'This runner is unreachable; logs are temporarily unavailable',
  tunnelRequestFailed: 'The runner is reachable, but this log request failed',
  streamFailed: 'The log stream could not be established',
  logsGone: 'Logs for this build are no longer available',
  notStartedYet: 'The build has not started yet',
  neverRan: 'This build produced no logs',
  sessionExpired: 'The session has expired',
  unsupported: 'This runner does not support on-demand log viewing yet',
}

const UNAVAILABLE_HINT: Record<LogUnavailable['kind'], string> = {
  tunnelUnavailable: 'manager 不保存日志副本，只做转发——等这台 runner 重新上线后即可翻查。构建结果本身不受影响。',
  tunnelRequestFailed: '隧道是通的，是这一次请求出了问题，可以重试；持续失败请报障。',
  streamFailed: '请刷新重试；持续如此说明 manager 侧代理有问题。',
  logsGone: 'runner 上的日志文件已被清理，或那台 runner 重启过。manager 不保存日志副本、只做转发，所以这次的日志无法再翻查了——重试没有用。构建结果本身不受影响。',
  notStartedYet: '当前还在同步或排队阶段，日志会在容器真正开始跑之后出现。这不是日志丢失，也无需刷新——开始执行后这里会自动接上。',
  neverRan: '这次构建在真正开始执行前就结束了（被取消或租约过期），从头到尾没有产生过日志。构建结果本身不受影响；需要重新构建请重新提交。',
  sessionExpired: '正在跳转到登录页……登录后会自动带你回到这里。',
  unsupported: '当前 runner 版本没有按需日志接口。请升级 runner 后重新打开；在此之前仍可下载已保留的原始日志文件。',
}

const UNAVAILABLE_HINT_EN: Record<LogUnavailable['kind'], string> = {
  tunnelUnavailable: 'The manager does not keep log copies; wait for this runner to come back online. The build result itself is unaffected.',
  tunnelRequestFailed: 'The tunnel is available but this request failed; retry, and report a persistent failure.',
  streamFailed: 'Refresh and retry; persistent failures indicate a manager proxy problem.',
  logsGone: 'The runner log was cleaned up or that runner restarted. The manager keeps no log copies, so this log cannot be retrieved — retrying will not help. The build result itself is unaffected.',
  notStartedYet: 'The build is still syncing or queued; logs appear once execution actually starts. Nothing is lost and no refresh is needed.',
  neverRan: 'The build ended before execution (canceled or lease expired) and produced no logs. The build result itself is unaffected; submit a new build to try again.',
  sessionExpired: 'Redirecting to login; you will return here after signing in.',
  unsupported: 'This runner version has no on-demand log endpoint. Upgrade the runner and reopen; the retained raw log file can still be downloaded meanwhile.',
}

const UNAVAILABLE_TITLE_CLASS: Record<LogUnavailable['kind'], string> = {
  notStartedYet: 'text-[#79c0ff]',
  sessionExpired: 'text-[#79c0ff]',
  unsupported: 'text-[#d2a8ff]',
  tunnelUnavailable: 'text-[#f85149]',
  tunnelRequestFailed: 'text-[#f85149]',
  streamFailed: 'text-[#f85149]',
  logsGone: 'text-[#f85149]',
  neverRan: 'text-[#f85149]',
}

type LegacyLogLine = { seq: number; line: string }
type LogViewerLine = LogRow | LegacyLogLine

function normalizeLogLines(lines: readonly LogViewerLine[]): LogRow[] {
  return lines.map((line) => 'id' in line
    ? line
    : { id: `legacy:${line.seq}`, seq: line.seq, line: line.line, omitted: false })
}

export interface LogViewerProps {
  jobId: string
  logs: readonly LogViewerLine[]
  /** 当前 Web 窗口主动裁剪；不代表 runner 磁盘上的原始日志缺失。 */
  windowTruncated: boolean
  /** runner 落盘上限造成的截断；下载也只包含保留部分。 */
  retentionTruncated: boolean
  unavailable?: LogUnavailable | null
  hasMoreBefore?: boolean
  loadingEarlier?: boolean
  onLoadEarlier?: () => void
  historyPaused?: boolean
  onReturnLatest?: () => void
  retryExhausted?: boolean
  resetRetryExhausted?: boolean
  logGap?: { fromSeq: number; toSeq: number; reason: string } | null
  resetReason?: string | null
}

export function LogViewer({
  jobId,
  logs,
  windowTruncated,
  retentionTruncated,
  unavailable = null,
  hasMoreBefore = false,
  loadingEarlier = false,
  onLoadEarlier,
  historyPaused = false,
  onReturnLatest,
  retryExhausted = false,
  resetRetryExhausted = false,
  logGap = null,
  resetReason = null,
}: LogViewerProps) {
  // 双语：静态 JSX 文案走 `<Localized>`，属性/插值走 `locale === 'en-US' ? … : …`
  // （与 gitlab/main 既有组件的模式一致）。
  const { locale } = useLocale()
  const [autoScroll, setAutoScroll] = useState(true)
  const [wrapLines, setWrapLines] = useState(true)
  const [fullscreen, setFullscreen] = useState(false)
  const [filter, setFilter] = useState('')
  const normalizedLogs = useMemo(() => normalizeLogLines(logs), [logs])

  // 过滤判据集中在 `logLineMatchesFilter`（只看正文，与高亮同一个口径）——曾经这里是
  // `row.line.includes(...)`（连时间戳一起匹配），而 highlight 走的是剥掉前缀的 `body`
  // ⇒ 输入 `14:32` 会命中一整屏行、却**一个黄标都没有**，计数器还写着"N/M 行匹配"：
  // 界面说了话、说的是错的（§㉞）。理由与取舍写死在 `log-line.ts` 那个纯函数旁边。
  const visibleLines = useMemo(
    () => filter ? normalizedLogs.filter((row) => logLineMatchesFilter(row.line, filter)) : normalizedLogs,
    [filter, normalizedLogs],
  )

  useEffect(() => {
    if (!fullscreen) return
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === 'Escape') setFullscreen(false)
    }
    window.addEventListener('keydown', onKeyDown)
    const previousOverflow = document.body.style.overflow
    document.body.style.overflow = 'hidden'
    return () => {
      window.removeEventListener('keydown', onKeyDown)
      document.body.style.overflow = previousOverflow
    }
  }, [fullscreen])

  const downloadDisabled = unavailable !== null && unavailable.kind !== 'unsupported'
  const canLoadEarlier = hasMoreBefore && onLoadEarlier !== undefined
  // historyPaused 是行为约束，不只是控件样式：即使调用方忘了先改本地开关，
  // 有效尾随也必须为 false，实时新行不能把历史阅读位置推到底部。
  const effectiveAutoScroll = !historyPaused && autoScroll
  const handleLoadEarlier = () => {
    setAutoScroll(false)
    onLoadEarlier?.()
  }
  const handleReturnLatest = () => {
    setAutoScroll(true)
    onReturnLatest?.()
  }

  return (
    <section
      className={cn(
        'rounded-lg border border-zinc-200 bg-white',
        fullscreen && 'fixed inset-0 z-50 flex flex-col overflow-hidden rounded-none border-0',
      )}
      aria-labelledby="logs-title"
    >
      <div className="flex flex-wrap items-center justify-between gap-3 border-b border-zinc-200 px-5 py-4">
        <div>
          <h2 id="logs-title" className="font-medium"><Localized zh="日志" en="Logs" /></h2>
          <p className="mt-0.5 text-xs text-zinc-500"><Localized zh="按需窗口 · runner SSE 批次 · 仅此区使用终端配色" en="On-demand window · runner SSE batches · terminal colors are used only in this section" /></p>
        </div>
        <div className="flex flex-wrap items-center gap-3">
          <label className="inline-flex items-center gap-2 text-sm text-zinc-700">
            <Switch
              checked={effectiveAutoScroll}
              disabled={historyPaused}
              aria-disabled={historyPaused}
              onCheckedChange={(checked) => {
                if (!historyPaused) setAutoScroll(checked)
              }}
            />
            <Localized zh="自动滚动" en="Auto-scroll" />
          </label>
          <label className="inline-flex items-center gap-2 text-sm text-zinc-700">
            <Switch checked={wrapLines} onCheckedChange={setWrapLines} />
            <Localized zh="自动换行" en="Wrap lines" />
          </label>
          <Input
            className="h-8 w-44 text-sm"
            placeholder={locale === 'en-US' ? 'Filter loaded logs' : '过滤已加载日志'}
            value={filter}
            onChange={(event) => setFilter(event.target.value)}
            aria-label={locale === 'en-US' ? 'Filter loaded logs' : '过滤已加载日志'}
          />
          {downloadDisabled ? (
            <Button
              variant="outline"
              size="sm"
              disabled
              title={locale === 'en-US' ? UNAVAILABLE_TITLE_EN[unavailable!.kind] : UNAVAILABLE_TITLE[unavailable!.kind]}
            >
              <Localized zh="下载" en="Download" />
            </Button>
          ) : (
            <Button variant="outline" size="sm" asChild>
              <a href={`/api/jobs/${jobId}/logs?raw=1`} download={`${jobId}.log`}><Localized zh="下载" en="Download" /></a>
            </Button>
          )}
          <Button
            variant="outline"
            size="sm"
            onClick={() => setFullscreen((value) => !value)}
            title={fullscreen
              ? (locale === 'en-US' ? 'Exit fullscreen (Esc)' : '退出全屏（Esc）')
              : (locale === 'en-US' ? 'View logs fullscreen' : '全屏查看日志')}
            aria-pressed={fullscreen}
          >
            {fullscreen ? <Minimize2 className="size-3.5" aria-hidden="true" /> : <Maximize2 className="size-3.5" aria-hidden="true" />}
            <Localized zh={fullscreen ? '退出全屏' : '全屏'} en={fullscreen ? 'Exit fullscreen' : 'Fullscreen'} />
          </Button>
        </div>
      </div>

      {historyPaused && (
        <div className="flex flex-wrap items-center justify-between gap-2 border-b border-amber-200 bg-amber-50 px-5 py-2.5 text-xs text-amber-800">
          <span><Localized zh="正在浏览历史日志，实时输出已暂停，不会挤掉当前阅读位置。" en="Browsing history: live output is paused so new lines cannot push your reading position away." /></span>
          {onReturnLatest && (
            <Button variant="outline" size="xs" onClick={handleReturnLatest}>
              <Localized zh="回到最新" en="Back to latest" />
            </Button>
          )}
        </div>
      )}
      {resetReason && (
        <p className="border-b border-amber-200 bg-amber-50 px-5 py-2.5 text-xs text-amber-800">
          {locale === 'en-US'
            ? (resetRetryExhausted
              ? `The log file changed; automatic recovery stopped (reason: ${resetReason}). Reopen this page.`
              : `The log file changed; fetching the latest window (reason: ${resetReason}).`)
            : (resetRetryExhausted
              ? `日志文件发生变化，自动恢复已停止（原因：${resetReason}）；请重新打开页面。`
              : `日志文件发生变化，正在重新获取最新窗口（原因：${resetReason}）。`)}
        </p>
      )}
      {logGap && (
        <p className="border-b border-red-200 bg-red-50 px-5 py-2.5 text-xs text-red-700">
          {locale === 'en-US'
            ? `Gap in the live log (seq ${logGap.fromSeq}–${logGap.toSeq}, ${logGap.reason}); the missing lines may not be persisted — a download contains only what the runner kept and cannot guarantee the gap is refilled.`
            : `实时日志存在缺口（seq ${logGap.fromSeq}–${logGap.toSeq}，${logGap.reason}）；缺失内容可能未落盘，下载仅包含 runner 保留的日志，不能保证补回实时缺口。`}
        </p>
      )}
      {canLoadEarlier && (
        <div className="flex items-center justify-center border-b border-zinc-100 px-5 py-2.5">
          <Button variant="outline" size="sm" onClick={handleLoadEarlier} disabled={loadingEarlier}>
            <Localized zh={loadingEarlier ? '加载更早日志…' : '加载更早日志'} en={loadingEarlier ? 'Loading earlier logs…' : 'Load earlier logs'} />
          </Button>
        </div>
      )}

      <div className={cn('p-4', fullscreen && 'flex min-h-0 flex-1 flex-col')}>
        {windowTruncated && (
          <p className="mb-2 rounded-md border border-amber-200 bg-amber-50 px-3 py-1.5 text-xs text-amber-700">
            <Localized zh="当前仅显示已加载的日志窗口；可加载更早日志，或使用下载查看 runner 保留的原始文件。" en="Only the loaded log window is shown; load earlier logs, or download the raw file the runner kept." />
          </p>
        )}
        {retentionTruncated && (
          <p className="mb-2 rounded-md border border-orange-200 bg-orange-50 px-3 py-1.5 text-xs text-orange-800">
            <Localized zh="runner 的落盘日志已达到保留上限；下载也只包含保留部分，未落盘的实时内容无法恢复。" en="The runner's on-disk log reached its retention cap; a download also covers only the retained part, and live content that was never persisted cannot be recovered." />
          </p>
        )}
        {filter && (
          <p className="mb-2 text-xs text-zinc-500">
            <Localized
              zh={`过滤已加载日志：${visibleLines.length}/${normalizedLogs.length} 行`}
              en={`${visibleLines.length}/${normalizedLogs.length} loaded lines match the filter`}
            />
          </p>
        )}
        {visibleLines.length === 0 ? (
          <div
            className={cn(
              'flex items-center justify-center overflow-y-auto rounded-md border border-[#30363d] bg-[#0d1117] p-4 font-mono text-xs leading-6 text-[#6e7681]',
              fullscreen ? 'min-h-0 flex-1' : 'h-[430px]',
            )}
            role="log"
            aria-live="off"
            aria-label={locale === 'en-US' ? 'Build logs' : '构建日志'}
          >
            {unavailable && normalizedLogs.length === 0 ? (
              <div className="max-w-md space-y-1.5 text-center">
                <p className={cn('font-medium', UNAVAILABLE_TITLE_CLASS[unavailable.kind])}>{locale === 'en-US' ? UNAVAILABLE_TITLE_EN[unavailable.kind] : UNAVAILABLE_TITLE[unavailable.kind]}</p>
                <p className="text-xs leading-5 text-[#8b949e]">{locale === 'en-US' ? UNAVAILABLE_HINT_EN[unavailable.kind] : UNAVAILABLE_HINT[unavailable.kind]}</p>
                <p className="font-mono text-[11px] leading-5 text-[#6e7681]">{unavailable.message}</p>
                {retryExhausted && unavailable.kind === 'notStartedYet' && (
                  <p className="text-xs leading-5 text-[#8b949e]"><Localized zh="等待时间较长，已停止自动重试；构建开始后可重新打开此页面。" en="Waited a long time, so automatic retries stopped; reopen this page once the build starts." /></p>
                )}
              </div>
            ) : (
              normalizedLogs.length === 0
                ? <Localized zh="等待日志…" en="Waiting for logs…" />
                : <Localized zh="没有匹配过滤条件的日志行" en="No log lines match the filter" />
            )}
          </div>
        ) : (
          <VirtualLogList
            rows={visibleLines}
            wrapLines={wrapLines}
            autoScroll={effectiveAutoScroll}
            onAutoScrollChange={(enabled) => {
              if (!historyPaused) setAutoScroll(enabled)
            }}
            onReachTop={canLoadEarlier ? handleLoadEarlier : undefined}
            className={cn(
              'rounded-md border border-[#30363d] bg-[#0d1117] p-4 font-mono text-xs leading-6 text-[#c9d1d9]',
              fullscreen ? 'min-h-0 flex-1' : 'h-[430px]',
              wrapLines ? 'overflow-y-scroll overflow-x-auto whitespace-pre-wrap wrap-anywhere' : 'overflow-y-scroll overflow-x-auto whitespace-pre',
            )}
            renderRow={(row) => {
              // 行首 `[HH:MM:SS] `（2026-09-15 起 runner 打的时间戳）在这里拆掉：时间戳单独用
              // 灰色等宽字渲染，**正文才是 AnsiLine 的输入**——ANSI 缓存按 (id, line) 整行内容
              // 比对，把时间戳一起传进去等于每来一行就让缓存失效一次（log-line.ts 文件头有
              // 完整理由）。拆不出来的行（2026-09-15 **之前**落盘的旧日志；`[forge] …` 提示行
              // 从那一天起也带时间戳了，不在此列）body 就是整行，行为不变。
              const { timestamp, body } = splitLogTimestamp(row.line)
              return (
                <div className="min-h-6">
                  {timestamp !== null && <span className="text-[#6e7681]">{timestamp} </span>}
                  <AnsiLine id={row.id} line={body} filter={filter} />
                  {row.omitted && <span className="text-[#8b949e]"><Localized zh=" …［本行过长，已省略；完整内容请下载］" en=" …[line too long; omitted — download for the full content]" /></span>}
                </div>
              )
            }}
          />
        )}
      </div>
    </section>
  )
}
