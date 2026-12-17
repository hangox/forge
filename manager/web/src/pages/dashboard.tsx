import { formatJobCommand } from '@/lib/format'
// manager/web/src/pages/dashboard.tsx —— 05 篇「1. Dashboard（/）」
//
// 回答"系统现在健康吗？在跑什么？最近怎么样？"两张体检卡 + 正在运行 + 最近构建。

import { useEffect, useState } from 'react'
import { Link } from 'react-router-dom'
import { useQuery } from '@tanstack/react-query'
import { api } from '@/lib/api'
import { JobStatusBadge } from '@/components/job-status-badge'
import { useJobEvents } from '@/lib/use-job-events'
import { formatDateTime, formatDurationMs, formatRatioAsPercent } from '@/lib/format'
import type { BuildSnapshot, JobSummary } from '@schema'
import { useLocale } from '@/lib/i18n'

function MetricCard({
  title,
  subtitle,
  value,
  valueSuffix,
  detail,
  tag,
  tagTone = 'zinc',
}: {
  title: string
  subtitle: string
  value: string
  valueSuffix?: string
  detail?: string
  tag?: string
  tagTone?: 'emerald' | 'amber' | 'zinc'
}) {
  const tagClass = {
    emerald: 'border-emerald-200 bg-emerald-50 text-emerald-700',
    amber: 'border-amber-200 bg-amber-50 text-amber-700',
    zinc: 'border-zinc-200 bg-zinc-50 text-zinc-600',
  }[tagTone]

  return (
    <article className="rounded-lg border border-zinc-200 bg-white p-5">
      <div className="flex items-start justify-between gap-2">
        <div>
          <p className="text-sm font-medium text-zinc-600">{title}</p>
          <p className="mt-1 text-xs text-zinc-500">{subtitle}</p>
        </div>
        {tag && <span className={`shrink-0 whitespace-nowrap rounded-md border px-2 py-1 text-xs font-medium ${tagClass}`}>{tag}</span>}
      </div>
      <div className="mt-6 flex items-end gap-3">
        <span className="text-3xl font-semibold tracking-tight">{value}</span>
        {valueSuffix && <span className="mb-1 text-sm text-zinc-600">{valueSuffix}</span>}
      </div>
      {detail && <p className="mt-3 text-xs text-zinc-500">{detail}</p>}
    </article>
  )
}

/** 正在运行的 job 卡：额外订阅 SSE 保持状态新鲜，本地每秒跳动"已运行 XmYs"（05 篇）。 */
function RunningJobCard({ summary }: { summary: JobSummary }) {
  const { locale, t } = useLocale()
  useJobEvents(summary.jobId)
  const { data } = useQuery<BuildSnapshot>({
    queryKey: ['job', summary.jobId],
    queryFn: () => api.job(summary.jobId),
    initialData: undefined,
    staleTime: 5_000,
  })
  const [, forceTick] = useState(0)

  useEffect(() => {
    const t = setInterval(() => forceTick((n) => n + 1), 1000)
    return () => clearInterval(t)
  }, [])

  const startedAt = data?.timeline.startedAt
  const elapsed = startedAt ? Date.now() - startedAt : null

  return (
    <Link
      to={`/jobs/${summary.jobId}`}
      className="group flex items-center justify-between gap-6 px-5 py-5 transition-colors hover:bg-zinc-50"
    >
      <div className="min-w-0 flex-1">
        <div className="flex items-start gap-2">
          {/* 2026-08-28 口径修正后这张卡会出现 leased/syncing/ready/queued 的 job——原来
              硬编码的蓝色脉动点只对 running 准确，换成全状态通用的状态徽标（leased/syncing
              黄色脉动、queued/ready 黄色、running 蓝色脉动，图例见 job-status-badge.tsx）。 */}
          <JobStatusBadge status={summary.status} className="h-6" />
          <p className="min-w-0 flex-1 font-medium leading-6 break-words">
            {summary.project} <span className="mx-1 text-zinc-300">·</span>{' '}
            <span className="font-mono text-sm">{formatJobCommand(summary)}</span>
          </p>
        </div>
        <p className="mt-2 text-sm text-zinc-500">
          {data?.runner?.name ?? '…'}
          {elapsed !== null && <> · {locale === 'en-US' ? 'Running' : '已运行'} {formatDurationMs(elapsed)}</>}
        </p>
      </div>
      <div className="flex shrink-0 items-center gap-3">
        <span className="whitespace-nowrap font-mono text-xs text-zinc-500">{summary.jobId}</span>
        <span className="whitespace-nowrap rounded-md bg-zinc-900 px-3 py-1.5 text-xs font-medium text-white">{t('viewLogs')}</span>
      </div>
    </Link>
  )
}

export default function Dashboard() {
  const { t, locale, formatNumber } = useLocale()
  const { data, isLoading } = useQuery({
    queryKey: ['dashboard'],
    queryFn: api.dashboard,
    refetchInterval: 30_000,
  })

  if (isLoading || !data) {
    return <div className="text-sm text-zinc-400">{t('loading')}</div>
  }

  const { runningJobs, recentJobs } = data
  // 新首页指标由后端新契约提供；runner 切换只作为诊断信息，不参与容量判断。
  const { metrics } = data
  const hasQueueWaitSamples = metrics.queuedBuilds7d > 0

  return (
    <div className="space-y-6">
      <header className="flex items-start justify-between gap-4">
        <div>
          <p className="mb-1 text-sm text-zinc-500">{t('systemOverview')}</p>
          <h1 className="text-2xl font-semibold tracking-tight">{t('dashboard')}</h1>
        </div>
        <div className="flex shrink-0 items-center gap-2 whitespace-nowrap rounded-md border border-zinc-200 bg-white px-3 py-1.5 text-xs text-zinc-500">
          <span className="size-1.5 shrink-0 rounded-full bg-emerald-500" />
          {locale === 'en-US' ? 'Data refreshes every 30 seconds' : '数据每 30 秒刷新'}
        </div>
      </header>

      <section className="grid grid-cols-2 gap-4" aria-label={locale === 'en-US' ? 'System health' : '系统体检'}>
        <MetricCard
          title={locale === 'en-US' ? 'Queue wait' : '排队等待'}
          subtitle={locale === 'en-US' ? 'Last 7 days · queued / all builds' : '最近 7 天 · 排队构建 / 全部构建'}
          value={`${metrics.queuedBuilds7d} / ${metrics.builds7d}`}
          valueSuffix={`${locale === 'en-US' ? 'Wait share' : '等待占比'} ${formatRatioAsPercent(metrics.queueWaitRatio7d)}`}
          detail={
            hasQueueWaitSamples
              ? locale === 'en-US'
                ? `Avg wait ${formatDurationMs(metrics.queueWaitAvgMs7d)} · Max wait ${formatDurationMs(metrics.queueWaitMaxMs7d)} · Runner switches ${metrics.runnerSwitches7d} (${formatRatioAsPercent(metrics.runnerSwitchRatio7d)})`
                : `平均等待 ${formatDurationMs(metrics.queueWaitAvgMs7d)} · 最大等待 ${formatDurationMs(metrics.queueWaitMaxMs7d)} · Runner 切换 ${metrics.runnerSwitches7d} 次（${formatRatioAsPercent(metrics.runnerSwitchRatio7d)}）`
              : locale === 'en-US'
                ? `No queue records · Runner switches ${metrics.runnerSwitches7d} (${formatRatioAsPercent(metrics.runnerSwitchRatio7d)})`
                : `无排队记录 · Runner 切换 ${metrics.runnerSwitches7d} 次（${formatRatioAsPercent(metrics.runnerSwitchRatio7d)}）`
          }
          tag={hasQueueWaitSamples ? (locale === 'en-US' ? 'Capacity watch' : '容量观察') : (locale === 'en-US' ? 'No queue' : '无排队')}
          tagTone={hasQueueWaitSamples ? 'amber' : 'emerald'}
        />
        <MetricCard
          title={locale === 'en-US' ? 'Builds this week' : '本周构建'}
          subtitle={locale === 'en-US' ? 'All jobs from the last 7 days' : '最近 7 天的所有 job'}
          value={locale === 'en-US' ? `${formatNumber(metrics.builds7d)} builds` : `${formatNumber(metrics.builds7d)} 次`}
          valueSuffix={`${locale === 'en-US' ? 'Success rate' : '成功率'} ${formatRatioAsPercent(metrics.successRate7d)}`}
        />
      </section>

      <section className="rounded-lg border border-zinc-200 bg-white" aria-labelledby="running-title">
        <div className="flex items-center justify-between gap-4 border-b border-zinc-200 px-5 py-4">
          <div className="flex items-center gap-2">
            <span className="size-2 shrink-0 rounded-full bg-sky-500" />
            {/* 2026-08-28：标题从「正在运行」改「活跃构建」——口径是 SLOT_OCCUPYING_STATUSES
                六个状态（leased/syncing/ready/queued/assigned/running），原字面只覆盖 running，
                而 syncing 的 job 挂在这张卡里会被读成矛盾（§53 同族：字面与口径不符）。 */}
            <h2 id="running-title" className="font-medium">{t('activeBuilds')}</h2>
          </div>
          <span className="shrink-0 whitespace-nowrap font-mono text-xs text-zinc-500">{runningJobs.length} {locale === 'en-US' ? 'active' : '活跃'}</span>
        </div>
        {runningJobs.length === 0 ? (
          <p className="px-5 py-6 text-sm text-zinc-400">{t('currentlyIdle')}</p>
        ) : (
          <div className="divide-y divide-zinc-100">
            {runningJobs.map((job) => (
              <RunningJobCard key={job.jobId} summary={job} />
            ))}
          </div>
        )}
      </section>

      <section className="rounded-lg border border-zinc-200 bg-white" aria-labelledby="jobs-title">
        <div className="flex items-center justify-between gap-4 border-b border-zinc-200 px-5 py-4">
          <div>
            <h2 id="jobs-title" className="font-medium">{t('recentBuilds')}</h2>
            <p className="mt-1 text-xs text-zinc-500">{locale === 'en-US' ? `Latest ${recentJobs.length} jobs` : `最近 ${recentJobs.length} 条 job`}</p>
          </div>
          <Link to="/jobs" className="shrink-0 whitespace-nowrap text-sm font-medium text-zinc-700 hover:text-zinc-950">
            {locale === 'en-US' ? 'All builds →' : '全部构建 →'}
          </Link>
        </div>
        {/* 见 jobs.tsx 同一处注释：overflow-hidden 会让宽表右侧列不可达。 */}
        <div className="overflow-x-auto">
          {/* 同 jobs.tsx 那处注释：table-fixed + w-full 永不溢出，外层 overflow-x-auto 需要一个
              min-w 才会真的给出横向滚动。这张表只有四列，目前还没撞见被挤没的情况，但病因相同，
              一并给下限，别等它也被撞见。 */}
          <table className="w-full min-w-[560px] table-fixed text-left text-sm">
            <thead className="bg-zinc-50 text-xs font-medium text-zinc-500">
              <tr>
                <th className="w-28 px-5 py-3">{t('status')}</th>
                <th className="w-20 px-2 py-3">{t('time')}</th>
                <th className="px-2 py-3">{t('projectCommand')}</th>
                <th className="w-20 px-2 py-3 text-right">{t('duration')}</th>
              </tr>
            </thead>
            <tbody className="divide-y divide-zinc-100 text-zinc-700">
              {recentJobs.map((job) => (
                <tr key={job.jobId} className="cursor-pointer hover:bg-zinc-50">
                  <td className="px-5 py-3">
                    <Link to={`/jobs/${job.jobId}`}>
                      <JobStatusBadge status={job.status} />
                    </Link>
                  </td>
                  <td className="px-2 py-3 font-mono text-xs">{formatDateTime(job.createdAt)}</td>
                  <td className="truncate px-2 py-3">
                    <Link to={`/jobs/${job.jobId}`} className="block truncate">
                      <span className="font-medium">{job.project}</span>
                      <span className="mx-1.5 text-zinc-300">·</span>
                      <span className="font-mono text-xs">{formatJobCommand(job)}</span>
                    </Link>
                  </td>
                  <td className="px-2 py-3 text-right font-mono text-xs">
                    {job.finishedAt ? formatDurationMs(job.finishedAt - job.createdAt) : '—'}
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      </section>
    </div>
  )
}
