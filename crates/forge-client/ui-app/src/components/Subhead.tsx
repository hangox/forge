import type { JobDetail } from '@/lib/types'
import { Badge } from '@/components/ui/badge'
import { TriangleAlert } from 'lucide-react'
import { useI18n } from '@/i18n-react'

/**
 * 右栏顶部：选中构建的命令行 + 元信息 + 「记录被截断」提示。
 *
 * 元信息口径与旧页面逐字一致：`cwd · project · runner <名字> · exit <码>`，
 * 缺项留空（不打印 `undefined`）。
 */
export function Subhead({ detail, selected }: { detail: JobDetail | null; selected: string | null }) {
  const { t } = useI18n()
  if (!detail || !selected) {
    return (
      <div className="flex min-h-9 shrink-0 items-center gap-3 border-b border-border bg-background px-4 py-2">
        <span className="text-sm text-muted-foreground">{t('未选择构建')}</span>
      </div>
    )
  }
  const m = detail.meta || ({} as JobDetail['meta'])
  const cmd = ((m.command as string[]) || []).join(' ')
  const meta = `${m.cwd || ''} · ${m.project || ''} · ${m.runnerName ? 'runner ' + m.runnerName : ''} ${m.exitCode != null ? '· exit ' + m.exitCode : ''}`
  return (
    <div className="flex min-h-9 shrink-0 items-start gap-3 border-b border-border bg-background px-4 py-2">
      <span
        className="line-clamp-2 min-w-0 flex-1 font-mono text-xs leading-[18px] text-foreground"
        id="sel-cmd"
      >
        {cmd || selected}
      </span>
      <span className="shrink-0 text-xs leading-[18px] text-muted-foreground" id="sel-meta">
        {meta}
      </span>
      {m.truncated ? (
        <Badge variant="outline" id="sel-truncated" className="shrink-0 border-amber-500 text-amber-600">
          <TriangleAlert className="size-3" />
          {t('记录被截断（truncated）')}
        </Badge>
      ) : null}
    </div>
  )
}
