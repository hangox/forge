import { formatJobCommand } from '@/lib/format'
// manager/web/src/pages/jobs.tsx —— 05 篇「2. Jobs 列表（/jobs）」
//
// 筛选来自数据本身：状态用协议里的 11 个 JobStatus 枚举值（@schema），机器从已加载 jobs 的
// clientEndpointId distinct 派生（M4 D-2），项目从 workspaces distinct 派生。
// 项目【推断，文档未给专门的项目列表接口】用 /api/workspaces 里出现过的 project 去重——
// 这是本实现在缺一个"项目枚举"接口时的合理凑法，不是权威来源，如果后端后续想给一个专门
// 的项目列表接口，这里直接换数据源即可。

import { useLocation, useNavigate, useSearchParams } from 'react-router-dom'
import { useQuery, useQueryClient } from '@tanstack/react-query'
import { jobStatus } from '@schema'
import { api, ApiError, type JobsQuery } from '@/lib/api'
import { useLocale } from '@/lib/i18n'
import { classifyListState } from '@/lib/query-state'
import { applyJobsFilter, parseJobsSearch, withJobsPage, JOBS_ALL } from '@/lib/jobs-search'
import { JobStatusBadge } from '@/components/job-status-badge'
import { CancellationInline } from '@/components/cancellation'
import { Pagination } from '@/components/pagination'
import { Button } from '@/components/ui/button'
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select'
import { formatDateTime, formatDurationMs } from '@/lib/format'

const PAGE_SIZE = 20

export default function Jobs() {
  const { t, locale, formatNumber } = useLocale()
  const navigate = useNavigate()
  const location = useLocation()
  const qc = useQueryClient()
  // 🔴 **URL 是唯一真相源**（docs/design/31 §十四 批次 1）：每次渲染现算，**不设 useState 副本**。
  // 旧形态（useState 初值只读一次 + effect 只写不读，即 `reports.tsx` 那份）实测在浏览器
  // 后退下会分叉——地址栏回到 ?status=failed 而组件仍显示 succeeded（本批 spike 的对照实验）。
  const [params, setParams] = useSearchParams()
  const parsed = parseJobsSearch(params)

  const query: JobsQuery = {
    status: parsed.status,
    clientEndpointId: parsed.clientEndpointId,
    project: parsed.project,
    page: parsed.page,
    pageSize: PAGE_SIZE,
  }

  const jobsQuery = useQuery({
    queryKey: ['jobs', query],
    queryFn: () => api.jobs(query),
  })
  // 四态判定（loading / error / empty / ready）——见 lib/query-state.ts 的文件头：
  // 这一版之前"请求失败"和"没有匹配的构建"走的是同一条渲染分支。
  const listState = classifyListState({
    isLoading: jobsQuery.isLoading,
    error: jobsQuery.error,
    itemCount: jobsQuery.data?.items.length ?? 0,
  })
  const filterOptionsQuery = useQuery({
    queryKey: ['jobs-filter-options'],
    queryFn: api.jobsFilterOptions,
    staleTime: 30_000,
  })

  const projectOptions = filterOptionsQuery.data?.projects ?? []
  const endpointOptions = (filterOptionsQuery.data?.endpoints ?? []).map((e) => e.id)
  const endpointHostnames = new Map<string, string>()
  for (const ep of filterOptionsQuery.data?.endpoints ?? []) {
    if (ep.hostname) {
      endpointHostnames.set(ep.id, ep.hostname)
    }
  }
  const endpointLabel = (id: string) => {
    const hostname = endpointHostnames.get(id)
    return hostname ? `${hostname} (${id.slice(0, 8)})` : id.slice(0, 8)
  }

  const total = jobsQuery.data?.total ?? 0
  const totalPages = Math.max(1, Math.ceil(total / PAGE_SIZE))
  // 越界判定必须**先有响应**——否则加载中就会报"超出范围"（又一种"说了但说错了"）
  const pageOutOfRange = parsed.invalidPage === null && jobsQuery.data !== undefined && parsed.page > totalPages
  // §10.2：机器 id 在不在下拉里**不能判定**（下拉只从最近 100 条派生），所以这里不是"报错"，
  // 而是显式渲染"当前筛选值"提示 + 清除入口。加载中不提示（那时 options 恒为空，会假报）。
  const endpointNotInOptions =
    parsed.clientEndpointId !== undefined && !filterOptionsQuery.isLoading && !endpointOptions.includes(parsed.clientEndpointId)

  const runnerName = (id: string | null) => (id ? filterOptionsQuery.data?.runners.find((r) => r.id === id)?.name ?? id : '—')

  return (
    <div className="space-y-6">
      <header className="flex items-start justify-between">
        <div>
          <p className="mb-1 text-sm text-zinc-500">{locale === 'en-US' ? 'All builds' : '全部构建'}</p>
          <h1 className="text-2xl font-semibold tracking-tight">{t('jobs')}</h1>
        </div>
        <Button variant="outline" size="sm" onClick={() => qc.invalidateQueries({ queryKey: ['jobs'] })}>
          {locale === 'en-US' ? 'Refresh' : '刷新'}
        </Button>
      </header>

      {/* ── 非法/越界参数的横幅（docs/design/31 §10.2；后端是 warn+回退+HTTP 200，浏览器无感，
             所以"必须会响"这件事只能前端扛）────────────────────────────────────────── */}
      {parsed.invalidStatus !== null && (
        <div className="rounded-lg border border-red-200 bg-red-50 px-4 py-3 text-sm">
          <p className="text-red-700">
            URL 里的 <code className="rounded bg-red-100 px-1">status={parsed.invalidStatus}</code> 不是合法状态——这个筛选已被忽略。
          </p>
          <p className="mt-1 text-red-600">合法值：{jobStatus.options.join(' / ')}</p>
          <Button
            variant="outline"
            size="sm"
            className="mt-2"
            onClick={() => setParams(applyJobsFilter(params, { status: null }))}
          >
            清除这个筛选
          </Button>
        </div>
      )}

      {parsed.invalidPage !== null && (
        <div className="rounded-lg border border-red-200 bg-red-50 px-4 py-3 text-sm">
          <p className="text-red-700">
            URL 里的 <code className="rounded bg-red-100 px-1">page={parsed.invalidPage}</code> 不是合法的页码（应为 ≥1 的整数）。
          </p>
          <Button variant="outline" size="sm" className="mt-2" onClick={() => setParams(withJobsPage(params, 1))}>
            回到第 1 页
          </Button>
        </div>
      )}

      {pageOutOfRange && (
        <div className="rounded-lg border border-amber-200 bg-amber-50 px-4 py-3 text-sm">
          <p className="text-amber-800">
            第 {parsed.page} 页超出范围（共 {totalPages} 页）。
          </p>
          <Button variant="outline" size="sm" className="mt-2" onClick={() => setParams(withJobsPage(params, 1))}>
            回到第 1 页
          </Button>
        </div>
      )}

      {endpointNotInOptions && (
        <div className="rounded-lg border border-zinc-200 bg-zinc-50 px-4 py-3 text-sm text-zinc-600">
          当前筛选：机器 <code className="rounded bg-zinc-100 px-1">{parsed.clientEndpointId!.slice(0, 8)}…</code>
          （不在最近 100 条构建里，可能它最近没有构建）
          <Button
            variant="outline"
            size="sm"
            className="ml-2"
            onClick={() => setParams(applyJobsFilter(params, { clientEndpointId: null }))}
          >
            清除
          </Button>
        </div>
      )}

      <div className="rounded-lg border border-zinc-200 bg-white">
        <div className="flex flex-wrap items-center gap-3 border-b border-zinc-200 px-5 py-4">
          <Select
            value={parsed.status ?? JOBS_ALL}
            // 改筛选一律经 `applyJobsFilter`——它**同时把 page 归 1**（§十七.3：否则会 push 出
            // ?status=failed&page=3，而结果只有 1 页 ⇒ 页面自己把用户没做错的事说成"URL 错了"）
            onValueChange={(v) => setParams(applyJobsFilter(params, { status: v === JOBS_ALL ? null : v }))}
          >
            <SelectTrigger className="w-36"><SelectValue placeholder={t('status')} /></SelectTrigger>
            <SelectContent>
              <SelectItem value={JOBS_ALL}>{locale === 'en-US' ? 'All statuses' : '全部状态'}</SelectItem>
              {jobStatus.options.map((s) => (
                <SelectItem key={s} value={s}>{s}</SelectItem>
              ))}
            </SelectContent>
          </Select>

          <Select
            value={parsed.clientEndpointId ?? JOBS_ALL}
            onValueChange={(v) => setParams(applyJobsFilter(params, { clientEndpointId: v === JOBS_ALL ? null : v }))}
          >
            <SelectTrigger className="w-40"><SelectValue placeholder={locale === 'en-US' ? 'Runner' : '机器'} /></SelectTrigger>
            <SelectContent>
              <SelectItem value={JOBS_ALL}>{locale === 'en-US' ? 'All runners' : '全部机器'}</SelectItem>
              {endpointOptions.map((id) => (
                <SelectItem key={id} value={id} title={id}>{endpointLabel(id)}</SelectItem>
              ))}
            </SelectContent>
          </Select>

          <Select
            value={parsed.project ?? JOBS_ALL}
            onValueChange={(v) => setParams(applyJobsFilter(params, { project: v === JOBS_ALL ? null : v }))}
          >
            <SelectTrigger className="w-40"><SelectValue placeholder={locale === 'en-US' ? 'Project' : '项目'} /></SelectTrigger>
            <SelectContent>
              <SelectItem value={JOBS_ALL}>{locale === 'en-US' ? 'All projects' : '全部项目'}</SelectItem>
              {projectOptions.map((p) => (
                <SelectItem key={p} value={p}>{p}</SelectItem>
              ))}
            </SelectContent>
          </Select>

          <span className="ml-auto font-mono text-xs text-zinc-500">{locale === 'en-US' ? `${formatNumber(total)} ${total === 1 ? 'build' : 'builds'}` : `${formatNumber(total)} 条`}</span>
        </div>

        {/* overflow-x-auto，不是 overflow-hidden：表自然宽超过容器时必须能横向滚动，
            否则右侧列（含操作按钮）直接不可达。2026-08-26 实测 Workspaces 在 1024px 下
            「回收」按钮被完全裁出且无横滚入口——四个页面都是同一套复制来的容器，一起改。 */}
        <div className="overflow-x-auto">
          {/* ⚠️ `min-w-[860px]` 是让外层 overflow-x-auto 真正生效的关键，缺了它那层容器等于摆设：
              `table-fixed w-full` 的表宽**恒等于容器宽**，永远不会溢出，于是浏览器永远不给横向
              滚动条，列只会被越挤越窄。2026-08-26 实测：768px 视口下「命令」列被压到 **15px**，
              表头逐字竖排、正文完全不可读——**这是上一轮修「列覆盖」时引入的回归**：加了 truncate
              不再互相盖住，却把「盖住」换成了「挤没」。
              860 = 七个固定列约 620px + 给命令列留约 240px 的可读下限。低于这个宽度就横向滚动，
              而不是继续压缩。 */}
          <table className="w-full min-w-[860px] table-fixed text-left text-sm">
            <thead className="bg-zinc-50 text-xs font-medium text-zinc-500">
              <tr>
                <th className="w-24 px-5 py-3">{t('status')}</th>
                <th className="w-20 px-2 py-3">{t('time')}</th>
                <th className="w-28 px-2 py-3">{locale === 'en-US' ? 'Runner' : '机器'}</th>
                <th className="w-32 px-2 py-3">{locale === 'en-US' ? 'Endpoint' : '端点'}</th>
                <th className="px-2 py-3">{locale === 'en-US' ? 'Command' : '命令'}</th>
                <th className="w-28 px-2 py-3">runner</th>
                <th className="w-20 px-2 py-3">{locale === 'en-US' ? 'Transfer' : '传输'}</th>
                <th className="w-20 px-2 py-3 text-right">{t('duration')}</th>
              </tr>
            </thead>
            <tbody className="divide-y divide-zinc-100 text-zinc-700">
              {listState === 'loading' && (
                <tr><td colSpan={8} className="px-5 py-8 text-center text-zinc-400">{t('loading')}</td></tr>
              )}
              {/* 🔴 docs/design/31 §十四 批次 0.5 ②：原实现只判 `!isLoading && items.length === 0`
                  ⇒ 500 之后 data=undefined、isLoading=false ⇒ 渲染成「没有匹配的构建」，把
                  **请求失败**说成"你的筛选没命中"（§㉞ 的"说了但说错了"）。判定在
                  `lib/query-state.ts::classifyListState`，那里有单测钉住 error 优先于 empty。 */}
              {listState === 'error' && (
                <tr><td colSpan={8} className="px-5 py-8 text-center">
                  <p className="text-red-600">
                    ✕ {t('errorLoading')}：{jobsQuery.error instanceof ApiError ? jobsQuery.error.localizedMessage(locale) : String(jobsQuery.error)}
                  </p>
                  <Button
                    variant="outline"
                    size="sm"
                    className="mt-2"
                    onClick={() => void jobsQuery.refetch()}
                    disabled={jobsQuery.isFetching}
                  >
                    {jobsQuery.isFetching ? t('retrying') : t('retry')}
                  </Button>
                </td></tr>
              )}
              {listState === 'empty' && !pageOutOfRange && (
                <tr><td colSpan={8} className="px-5 py-8 text-center text-zinc-400">{t('noJobs')}</td></tr>
              )}
              {jobsQuery.data?.items.map((job) => (
                <tr
                  key={job.jobId}
                  className="cursor-pointer hover:bg-zinc-50"
                  onClick={() => navigate(`/jobs/${job.jobId}`, { state: { from: location.pathname + location.search } })}
                >
                  <td className="px-5 py-3">
                    <JobStatusBadge status={job.status} />
                    {/* 取消来源挤在状态格子里，不另开一列：只有 canceled 行会有内容，
                        单开一列的话其余 99% 的行都是空白，而"这列是空的"看起来像坏了。 */}
                    <CancellationInline
                      canceledByKind={job.canceledByKind}
                      canceledBy={job.canceledBy}
                      jobStatus={job.status}
                    />
                  </td>
                  <td className="px-2 py-3 font-mono text-xs">{formatDateTime(job.createdAt)}</td>
                  {/* truncate + title：表是 table-fixed，机器名（如 mac-host-01.local，
                      需 133px）超过列宽 112px 时不截断就会**盖到右边的端点列上**，渲染成
                      `mac-host-01.loc542f…` 这种看起来像数据串列的样子。2026-08-26 实测。
                      注意这跟容器 overflow-x-auto 是两件事：table-fixed 下表宽永远等于容器宽，
                      不会触发横滚，所以换可滚容器**消不掉**这里的列覆盖，必须显式截断。 */}
                  <td className="truncate px-2 py-3" title={job.submittedByHostname ?? undefined}>
                    {job.submittedByHostname ?? '—'}
                  </td>
                  <td className="px-2 py-3 font-mono text-xs" title={job.clientEndpointId ?? undefined}>
                    {job.clientEndpointId ? `${job.clientEndpointId.slice(0, 8)}…` : '—'}
                  </td>
                  <td className="truncate px-2 py-3 font-mono text-xs" title={formatJobCommand(job)}>
                    {formatJobCommand(job)}
                  </td>
                  <td className="truncate px-2 py-3" title={runnerName(job.runnerId)}>{runnerName(job.runnerId)}</td>
                  <td className="px-2 py-3">{job.transport ?? '—'}</td>
                  <td className="px-2 py-3 text-right font-mono text-xs">
                    {job.finishedAt ? formatDurationMs(job.finishedAt - job.createdAt) : '—'}
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>

        <Pagination page={parsed.page} totalPages={totalPages} onChange={(next) => setParams(withJobsPage(params, next))} />
      </div>
    </div>
  )
}
