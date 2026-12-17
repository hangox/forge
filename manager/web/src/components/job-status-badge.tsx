// manager/web/src/components/job-status-badge.tsx
//
// 状态色点，全站复用（05 篇「组件复用总表」）。映射表来自 05 篇「Dashboard」一节的图例：
// 绿=succeeded、红=failed、蓝(脉动)=running、灰=canceled/expired、黄=queued/ready/assigned、
// 空心黄=waiting（尚未分配机器）、橙闪=uncertain（状态未知）。
//
// 【推断，文档未覆盖】11 个 JobStatus 里 leased/syncing 两个状态图例没提——它们跟
// queued/ready/assigned 一样都是"尚未开始执行"的中间态，但语义上是"正在主动做一件事"
// （申领 workspace / 同步文件），不是"被动排队等待"，所以归到同一个黄色桶但加脉动，
// 与纯被动等待的 queued/ready/assigned（不脉动）区分开。这是本实现的推断，不是文档明文
// 规定，如与设计意图不符，改这里的 STATUS_STYLE 即可，不影响其它地方。

import type { JobStatus } from '@schema'
import { cn } from '@/lib/utils'
import { useLocale } from '@/lib/i18n'

interface StatusStyle {
  label: string
  dot: string
  pulse?: boolean
  hollow?: boolean
}

const STATUS_STYLE: Record<JobStatus, StatusStyle> = {
  waiting: { label: 'waiting', dot: 'border-amber-500', hollow: true },
  leased: { label: 'leased', dot: 'bg-amber-500', pulse: true },
  syncing: { label: 'syncing', dot: 'bg-amber-500', pulse: true },
  ready: { label: 'ready', dot: 'bg-amber-500' },
  queued: { label: 'queued', dot: 'bg-amber-500' },
  assigned: { label: 'assigned', dot: 'bg-amber-500' },
  running: { label: 'running', dot: 'bg-sky-500', pulse: true },
  succeeded: { label: 'succeeded', dot: 'bg-emerald-500' },
  failed: { label: 'failed', dot: 'bg-red-500' },
  expired: { label: 'expired', dot: 'bg-zinc-400' },
  canceled: { label: 'canceled', dot: 'bg-zinc-400' },
}

export function JobStatusBadge({
  status,
  uncertain = false,
  className,
}: {
  status: JobStatus
  /** uncertainSince 非空时传 true——只有持有完整 BuildSnapshot 的地方（Job 详情）能提供这个信息，
   *  JobSummary 不带 uncertainSince，列表页（Dashboard/Jobs）暂时无法在行内区分 uncertain。 */
  uncertain?: boolean
  className?: string
}) {
  const { locale } = useLocale()
  if (uncertain) {
    return (
      <span className={cn('inline-flex shrink-0 items-center gap-1.5 whitespace-nowrap text-xs font-medium text-orange-600', className)}>
        <span className="size-2 shrink-0 animate-pulse rounded-full bg-orange-500" />
        {locale === 'en-US' ? 'Uncertain' : '状态未知'}
      </span>
    )
  }

  const style = STATUS_STYLE[status]
  return (
    <span className={cn('inline-flex shrink-0 items-center gap-1.5 whitespace-nowrap text-xs', className)}>
      <span
        className={cn(
          'size-2 shrink-0 rounded-full',
          style.hollow ? 'border-[1.5px] bg-white' : style.dot,
          style.hollow && style.dot,
          style.pulse && 'animate-pulse',
        )}
      />
      {locale === 'en-US'
        ? ({ waiting: 'Waiting', leased: 'Leased', syncing: 'Syncing', ready: 'Ready', queued: 'Queued', assigned: 'Assigned', running: 'Running', succeeded: 'Succeeded', failed: 'Failed', expired: 'Expired', canceled: 'Canceled' } as Record<JobStatus, string>)[status]
        : ({ waiting: '等待', leased: '已租用', syncing: '同步中', ready: '就绪', queued: '排队中', assigned: '已分配', running: '运行中', succeeded: '成功', failed: '失败', expired: '已过期', canceled: '已取消' } as Record<JobStatus, string>)[status]}
    </span>
  )
}
