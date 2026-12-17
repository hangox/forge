import { useMemo } from 'react'
import { Copy, Download, RefreshCw } from 'lucide-react'
import { ansiToHtml } from '@/lib/ansi'
import { fmtBytes } from '@/lib/format'
import { lastOfKind, timelineRows } from '@/lib/network'
import type { LogBuffer } from '@/lib/log-buffer'
import type { Artifact, Envelope, JobDetail } from '@/lib/types'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Card, CardContent, CardHeader, CardTitle } from '@/components/ui/card'
import { useCopy } from './useCopy'
import { useI18n } from '@/i18n-react'

/**
 * 概览页：状态徽标 + 重跑按钮 + 阶段时间线 + 日志尾部 + 产物。
 *
 * 全部是**磁盘事实的只读投影**：时间线是 `status`/`queue`/`completed` 等事件的投影，
 * 产物是 `artifact_completed` 事件的投影（meta 不存产物）。UI 不发明任何状态。
 */
export function OverviewPane({
  selected,
  envelopes,
  detail,
  buffer,
  logVersion,
  visible,
  onRerun,
  toast,
}: {
  selected: string | null
  envelopes: Envelope[]
  detail: JobDetail | null
  buffer: LogBuffer
  logVersion: number
  visible: boolean
  onRerun: () => void
  toast: (t: string, k?: 'info' | 'error') => void
}) {
  const { t, raw } = useI18n()
  const rows = useMemo(() => timelineRows(envelopes), [envelopes])

  // 🔴 只在概览可见时算尾部 HTML——日志页停在后台时，每 50ms 重解析 200 行 ANSI
  // 是白烧的（旧页面同款顾虑：renderOverview 只在概览可见时随帧刷新）。
  // 反过来也修掉了旧缺陷：停在日志页时最后一批不触发概览重渲 ⇒ 切回概览尾部永远停在旧值。
  // 这里靠 version 失效，切回来时必然重算。
  const tailHtml = useMemo(() => {
    if (!visible) return ''
    const tail = buffer.lines.slice(-200).join('\n')
    return ansiToHtml(tail)
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [visible, logVersion, buffer])

  if (!selected) {
    return (
      <div className={`pane min-h-0 flex-1 overflow-auto p-4${visible ? '' : ' hidden'}`} id="pane-overview">
        <div className="grid h-full place-items-center text-sm text-muted-foreground">{t('← 从左侧选择一次构建')}</div>
      </div>
    )
  }

  const lastStatus = (lastOfKind(envelopes, 'status')?.jobStatus as string) || (lastOfKind(envelopes, 'job_submitted')?.status as string)
  const completed = lastOfKind(envelopes, 'completed')
  const overviewStatus = lastStatus || (completed?.jobStatus as string) || 'unknown'
  const arts: Artifact[] = detail?.artifacts || []

  return (
    <div className={`pane min-h-0 flex-1 space-y-3 overflow-auto p-4${visible ? '' : ' hidden'}`} id="pane-overview">
      <div className="flex flex-wrap items-center gap-2">
        <Badge variant={statusBadgeVariant(overviewStatus)} className={`pill-status st-${overviewStatus} font-mono`}>
          {overviewStatus === 'unknown' ? t('无状态') : raw(overviewStatus)}
        </Badge>
        {completed ? (
          <Badge variant="outline" className="font-mono tabular-nums">
            exit {String(completed.exitCode)}
          </Badge>
        ) : null}
        <Button type="button" size="sm" variant="outline" id="rerun-btn" onClick={onRerun} className="ml-1 gap-1.5">
          <RefreshCw className="size-3.5" />
          {t('重跑（原命令原目录）')}
        </Button>
      </div>

      <Card className="gap-0 py-0">
        <CardHeader className="border-b py-2.5">
          <CardTitle className="text-xs font-medium text-muted-foreground">{t('阶段时间线')}</CardTitle>
        </CardHeader>
        <CardContent className="p-0">
          {rows.length ? (
            <ul className="timeline divide-y divide-border">
              {rows.map((r, i) => (
                <li key={i} className="flex items-baseline gap-3 px-4 py-1.5 text-xs">
                  <span className="t w-[88px] shrink-0 font-mono tabular-nums text-muted-foreground">{r.t}</span>
                  <span className="phase w-[130px] shrink-0 font-medium">{r.phase}</span>
                  <span className="extra text-muted-foreground">{r.extra}</span>
                </li>
              ))}
            </ul>
          ) : (
            <div className="px-4 py-8 text-center text-sm text-muted-foreground">{t('还没有阶段事件')}</div>
          )}
        </CardContent>
      </Card>

      <Card className="gap-0 py-0">
        <CardHeader className="border-b py-2.5">
          <CardTitle className="text-xs font-medium text-muted-foreground">{t('日志尾部')}</CardTitle>
        </CardHeader>
        <CardContent className="p-0">
          {/* 同上：ScrollArea 内层 display:table 会按 max-content 撑宽，日志行会被撑出卡片 */}
          <div className="max-h-[280px] overflow-auto">
            <div className="log m-3" dangerouslySetInnerHTML={{ __html: tailHtml || '（暂无）' }} />
          </div>
        </CardContent>
      </Card>

      {arts.length ? (
        <Card className="gap-0 py-0">
          <CardHeader className="border-b py-2.5">
          <CardTitle className="text-xs font-medium text-muted-foreground">{t('产物')}</CardTitle>
          </CardHeader>
          <CardContent className="space-y-1.5 p-3">
            {arts.map((a, i) => (
              <ArtifactRow key={i} artifact={a} jobId={selected} toast={toast} />
            ))}
          </CardContent>
        </Card>
      ) : null}
    </div>
  )
}

/** 状态 → shadcn Badge 的 variant（颜色语义跟状态点保持一致，不发明第二套配色）。 */
function statusBadgeVariant(status: string): 'default' | 'secondary' | 'destructive' | 'outline' {
  if (status === 'succeeded') return 'default'
  if (status === 'failed' || status === 'expired') return 'destructive'
  if (status === 'canceled' || status === 'uncertain') return 'outline'
  return 'secondary'
}

/**
 * 产物行。
 *
 * ⚠️ 「已复制」这个瞬时文案必须是**每个按钮自己的 state**：早先把它放在 OverviewPane
 * 顶层时，点多产物列表里第 2 条会去改第 1 条的按钮文案——标签和动作对不上，
 * 而两者在截图/肉眼上都"看起来正常"（自审时发现并修掉）。
 */
function ArtifactRow({ artifact: a, jobId, toast }: { artifact: Artifact; jobId: string; toast: (t: string, k?: 'info' | 'error') => void }) {
  const { flash, copy } = useCopy()
  const { t } = useI18n()
  // index 是 artifact_completed 事件自身字段，**下载端点按它匹配**，不按数组下标。
  const index = Number.isInteger(a.index) ? (a.index as number) : null
  return (
    <div className="artifact-row flex items-center gap-2 rounded-md border border-border px-2.5 py-1.5">
      <Button
        type="button"
        variant="link"
        className="artifact-copy h-auto min-w-0 flex-1 justify-start truncate p-0 font-mono text-xs"
        title={t('点击复制绝对路径')}
        onClick={() => copy(a.localPath || '', { flash: t('已复制路径'), ok: t('已复制产物路径'), fail: t('复制失败，请检查浏览器权限') }, toast)}
      >
        {flash ?? `${a.name || t('产物')} · ${fmtBytes(a.bytesTransferred ?? a.size)}`}
      </Button>
      <span className="artifact-size shrink-0 font-mono text-[11px] text-muted-foreground">{a.mode || ''}</span>
      {a.sha256 ? (
        <Button
          type="button"
          variant="ghost"
          size="sm"
          className="artifact-hash h-6 shrink-0 px-1.5 font-mono text-[11px] text-muted-foreground"
          title={`${a.sha256}（${t('点击复制完整 SHA-256')}）`}
          onClick={() => copy(String(a.sha256), { flash: t('已复制 SHA'), ok: t('已复制完整 SHA-256'), fail: t('复制 SHA-256 失败，请检查浏览器权限') }, toast)}
        >
          <Copy className="size-3" />
          {flash ?? `${String(a.sha256).slice(0, 12)}…`}
        </Button>
      ) : null}
      {index == null ? null : (
        <Button asChild variant="ghost" size="sm" className="artifact-download h-6 shrink-0 px-1.5">
          <a href={`/api/jobs/${encodeURIComponent(jobId)}/artifacts/${index}`} title={t('下载产物')} aria-label={`${t('下载')} ${a.name || t('产物')}`}>
            <Download className="size-3.5" />
          </a>
        </Button>
      )}
    </div>
  )
}
