// manager/web/src/pages/reports.tsx —— 客户端日志报告的独立列表页（2026-08-27）
//
// 【为什么必须有这一页，而不是只在 job 详情里显示】QA 实测发现的真缺口：把 project token
// 改错一个字符，构建在**提交阶段**就被拒（`HTTP 401 BAD_TOKEN`）——**这类失败根本没产生
// jobId**。`forge report` 不带 jobId 也能上传成功（后端一直支持，`job_reports.jobId` 可空），
// 但在此之前**管理页唯一的消费方是 job 详情页的区块**，它按 jobId 查——于是一份
// `jobId = null` 的报告，页面上**没有任何地方能显示它**。
//
// ⇒ 这不是能力缺口，是接线缺口：数据一直在库里、`GET /api/reports` 一直会返回它，
//   只是没有入口。而**最需要客户端日志的时刻，恰恰是连 job 都没建起来的那一刻**。
//
// 🔴 **`jobId = null` 不塞进 job 详情页**：它不属于任何 job，塞进去是假归属。
// 🔴 **空的 jobId 列必须显式写出来**（`— 提交前失败（无 jobId）`），不能留空——留空会被读成
//    "数据缺失"，写出来才说明"这类失败本来就没有 jobId"。同一个道理见下面 `configured`
//    的处理：**不让读者自己去猜一个空值是什么意思**（§㉞：说了但说错了，比什么都不说更危险）。

import { useEffect, useMemo, useState } from 'react'
import { Link, useSearchParams } from 'react-router-dom'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { Download, Search, Trash2 } from 'lucide-react'
import { api, ApiError, type ReportItem } from '@/lib/api'
import { Localized, useLocale } from '@/lib/i18n'
import { applyReportsQuery, parseReportsQuery } from '@/lib/reports-search'
import { useSession } from '@/lib/use-session'
import { ConfirmDialog } from '@/components/confirm-dialog'
import { ClearReportsDialog } from '@/components/clear-reports-dialog'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { formatBytes, formatDateTime, formatRelativeTime } from '@/lib/format'

/** 过滤：同事在聊天里贴过来的通常只有 `rpt_...`，所以 reportId 必须能直接定位；
 *  顺带也匹配 jobId / hostname / projectId，省得为三个维度做三个框。走 URL 参数（`?q=`），
 *  这样"我筛出来的这一条"本身是可以贴给别人的链接。 */
function matches(r: ReportItem, q: string): boolean {
  if (q === '') return true
  const needle = q.trim().toLowerCase()
  return [r.reportId, r.jobId ?? '', r.hostname ?? '', r.projectId, r.clientEndpointId ?? ''].some((v) =>
    v.toLowerCase().includes(needle),
  )
}

function ReportSearchInput({ query, params, setParams }: {
  query: string
  params: URLSearchParams
  setParams: ReturnType<typeof useSearchParams>[1]
}) {
  const { locale } = useLocale()
  // 这是输入框的短暂编辑草稿，不是筛选结果的真相源。组件以 query 为 key，URL 变化（包括
  // 浏览器前进/后退）时会重建它；过滤结果仍只由父组件每次渲染从 URL 派生的 query 决定。
  const [draft, setDraft] = useState(query)
  useEffect(() => {
    const timer = setTimeout(() => {
      const next = applyReportsQuery(params, draft)
      if (next.toString() !== params.toString()) setParams(next, { replace: true })
    }, 200)
    return () => clearTimeout(timer)
  }, [draft, params, setParams])

  return (
    <Input
      value={draft}
      onChange={(e) => setDraft(e.target.value)}
      placeholder={locale === 'en-US' ? 'Paste rpt_… / job_… / hostname' : '粘贴 rpt_… / job_… / 主机名'}
      className="h-8 w-72 pl-8 text-sm"
      aria-label={locale === 'en-US' ? 'Filter by reportId, jobId, or hostname' : '按 reportId、jobId、主机名过滤'}
    />
  )
}

export default function Reports() {
  const { t, locale, formatNumber } = useLocale()
  const [params, setParams] = useSearchParams()
  // 🔴 URL 是过滤结果的唯一真相源（docs/design/31 批次 3）：每次渲染从 `?q=` 现算，
  // 不设一个只在挂载时初始化、之后不读回的 state 副本——那种实现会在浏览器后退时出现
  // "地址栏已经回到旧 q，但列表仍按新 q 过滤"的分叉。
  const query = parseReportsQuery(params)
  const qc = useQueryClient()
  const { isAdmin } = useSession()

  const { data, isLoading, error, refetch, isFetching } = useQuery({
    queryKey: ['reports'],
    queryFn: () => api.reports({}),
    // 同 relays/workspaces 列表：500 是部署/配置缺陷不是瞬时抖动，自动重试只会把失败伪装成
    // 加载中（§8.3），重试交给显式按钮。
    retry: false,
  })

  const del = useMutation({
    mutationFn: (reportId: string) => api.deleteReport(reportId),
    onSettled: () => void qc.invalidateQueries({ queryKey: ['reports'] }),
  })

  // 最近清理记录（§8.1：readonly 看不到操作按钮，但能看到最近一次清理何时、由谁、结果如何）。
  const { data: runsData } = useQuery({ queryKey: ['report-cleanup-runs'], queryFn: () => api.cleanupRuns() })

  const items = useMemo(() => (data?.items ?? []).filter((r) => matches(r, query)), [data, query])
  const storage = data?.storage
  const lastRun = runsData?.items[0] ?? null

  return (
    <div className="space-y-6">
      <header className="flex items-start justify-between gap-6">
        <div>
          <p className="mb-1 text-sm text-zinc-500">
            <Localized zh="开发机侧上传的诊断日志包（" en="Diagnostic report packages uploaded by the development machine (" /><code className="font-mono">forge report</code><Localized zh="）。" en="). " />
            <strong className="font-medium text-zinc-700"><Localized zh="包括还没建起 job 就失败的那些" en="Including failures that happened before a job was created" /></strong>。
          </p>
          <h1 className="text-2xl font-semibold tracking-tight">{locale === 'en-US' ? 'Reports' : '报告'}</h1>
        </div>
        <div className="flex items-center gap-2">
          {/* 2026-08-30 docs/design/19 阶段 1：清空改为常驻入口——只要 storage 配了 + admin 就
              可见，不再按 storage.clearable（FORGE_REPORTS_ALLOW_CLEAR）门控。真正的门槛是
              preview/confirm 里的确认短语，不是部署时的一个开关。 */}
          {isAdmin && storage?.configured === true && <ClearReportsDialog />}
          <Button variant="outline" size="sm" onClick={() => qc.invalidateQueries({ queryKey: ['reports'] })}>
            {locale === 'en-US' ? 'Refresh' : '刷新'}
          </Button>
        </div>
      </header>

      {/* 最近一次清理的审计摘要——readonly 也能看到（§8.1）。部分失败时如实说 partial_failed，
          不假装成功；失败项行已保留，可走列表内单删重试。 */}
      {lastRun && (
        <div className="rounded-md border border-zinc-200 bg-zinc-50 px-4 py-2 text-xs text-zinc-600">
          {lastRun.result === 'succeeded' ? '最近一次清理' : '最近一次清理（部分失败）'}
          ：{lastRun.requestedBy} 于 {formatDateTime(lastRun.confirmedAt)} 清空 {lastRun.targetCount} 条
          （删除 {lastRun.succeededCount}、已不存在 {lastRun.alreadyAbsentCount}、失败 {lastRun.failedCount}），
          实际释放 {formatBytes(lastRun.freedBytes)}。
        </div>
      )}

      {/* manager 没配 FORGE_REPORTS_DIR 时列表必然是空的（根本收不到上传）——必须把这个事实
          直接说出来，否则"一条都没有"会被读成"大家都没传"，而真实原因是这台 manager 压根
          没开这个功能。两者的下一步动作完全不同（找运维 vs 催同事）。 */}
      {storage && !storage.configured && (
        <div className="rounded-md border border-amber-200 bg-amber-50 px-4 py-3">
          <p className="text-sm font-medium text-amber-800"><Localized zh="manager 未配置客户端日志存储目录" en="The manager has no client report storage directory configured" /></p>
          <p className="mt-1 text-xs text-amber-700">
            这不是"没人上传"——是这台 manager 没设 <code className="font-mono">FORGE_REPORTS_DIR</code>，
            所有上传都会被以 503 明确拒绝。需要运维把它指向服务器上的大盘
            （docs/manager/06-部署.md「客户端日志上传的存储目录」）。
          </p>
        </div>
      )}

      <div className="flex flex-wrap items-center justify-between gap-3">
        <div className="relative">
          <Search className="pointer-events-none absolute left-2.5 top-1/2 size-3.5 -translate-y-1/2 text-zinc-400" aria-hidden="true" />
          <ReportSearchInput key={query} query={query} params={params} setParams={setParams} />
        </div>
        {storage?.configured && (
          // 用量摆在日常点得开的地方：磁盘写满这类事故的特征是"只有到写满那一刻才有人知道"。
          <p className="text-xs text-zinc-500">
            <Localized zh="已用 " en="Used " />{formatBytes(storage.usedBytes)} / <Localized zh="上限 " en="Limit " />{formatBytes(storage.capBytes)}
            <span className="mx-1.5 text-zinc-300">·</span>
            <Localized zh="单份上限 " en="Per-report limit " />{formatBytes(storage.maxBytes)}
            <span className="mx-1.5 text-zinc-300">·</span>
            <Localized zh="保留 " en="Retain " />{formatNumber(Math.round(storage.retentionMs / 86_400_000))} <Localized zh="天" en="days" />
          </p>
        )}
      </div>

      {/* 同 jobs.tsx：overflow-hidden 会让宽表右侧列不可达，这里用 overflow-x-auto。 */}
      <div className="overflow-x-auto rounded-lg border border-zinc-200 bg-white">
        <table className="w-full text-left text-sm">
          <thead className="bg-zinc-50 text-xs font-medium text-zinc-500">
            <tr>
              <th className="px-5 py-3">reportId</th>
              <th className="px-2 py-3">{locale === 'en-US' ? 'Related job' : '关联 job'}</th>
              {/* 🔴 hostname 与机器标识**都是客户端自报**的（`X-Forge-Client-Hostname` /
                  `X-Forge-Client-Endpoint-Id` 两个 header），可重名、可改名、可伪造。
                  列头必须写出这一点：这个字段的用途是"归类到哪台机器"，**不是身份认证**。
                  M1 后机器登记层（network_endpoints challenge/bind）已删，不存在"经 manager
                  认证的机器身份"——真正经过验证的是 runner Endpoint（runner 绑定仍保留），
                  但那不是这个列能表达的信息。不写清楚，读的人会当它是可信的。 */}
              <th className="px-2 py-3">
                <Localized zh="来源机器 " en="Source machine " /><span className="font-normal text-zinc-400"><Localized zh="（客户端自报）" en="(reported by client)" /></span>
              </th>
              <th className="px-2 py-3">
                <Localized zh="机器标识 " en="Machine identifier " /><span className="font-normal text-zinc-400"><Localized zh="（客户端自报）" en="(reported by client)" /></span>
              </th>
              <th className="px-2 py-3">project</th>
              <th className="px-2 py-3">{locale === 'en-US' ? 'Size' : '大小'}</th>
              <th className="px-2 py-3">{locale === 'en-US' ? 'Uploaded' : '上传时间'}</th>
              <th className="px-2 py-3 text-right">{locale === 'en-US' ? 'Actions' : '操作'}</th>
            </tr>
          </thead>
          <tbody className="divide-y divide-zinc-100 text-zinc-700">
            {isLoading && (
              <tr><td colSpan={8} className="px-5 py-8 text-center text-zinc-400">{t('loading')}</td></tr>
            )}
            {error && (
              <tr><td colSpan={8} className="px-5 py-8 text-center">
                <p className="text-red-600">
                  ✕ {t('errorLoading')}：{error instanceof ApiError ? error.localizedMessage(locale) : String(error)}
                </p>
                <Button variant="outline" size="sm" className="mt-2" onClick={() => void refetch()} disabled={isFetching}>
                  {isFetching ? t('retrying') : t('retry')}
                </Button>
              </td></tr>
            )}
            {!isLoading && !error && items.length === 0 && (
              <tr><td colSpan={8} className="px-5 py-8 text-center text-zinc-400">
                {/* 三种"空"分开说：功能没开（上面横幅已说）/ 过滤没命中 / 真的一条都没有 */}
                {/* 🔴 2026-09-10 复核者指出的边界：用 query.trim() 判断"有没有查询词"，
                    不能直接用 query !== ''——`parseReportsQuery` 刻意不 trim（见该函数
                    文档），`?q=%20` 这类手写链接会让 query 是一个纯空白字符串，
                    `!== ''` 会误判成"有查询词"，渲染出带孤立空格的「没有匹配「 」的报告」。
                    matches() 内部本来就会 trim 所以过滤结果不受影响，这里只是消息选择。 */}
                {storage && !storage.configured
                  ? (locale === 'en-US' ? 'Feature not enabled; see the notice above' : '功能未启用，见上方提示')
                  : query.trim() !== ''
                    ? (locale === 'en-US' ? `No reports match “${query}”` : `没有匹配「${query}」的报告`)
                    : (locale === 'en-US' ? 'No client reports have been uploaded yet' : '还没有任何客户端日志上传')}
              </td></tr>
            )}
            {items.map((r) => (
              <tr key={r.reportId}>
                <td className="px-5 py-3 font-mono text-xs">{r.reportId}</td>
                <td className="px-2 py-3">
                  {r.jobId ? (
                    <Link to={`/jobs/${r.jobId}`} className="font-mono text-xs text-zinc-700 underline-offset-2 hover:underline">
                      {r.jobId}
                    </Link>
                  ) : (
                    // 🔴 显式说明，不留空：留空会被读成"数据缺失"，而事实是这类失败
                    // （register/提交阶段就被拒）**本来就没有 jobId**。
                    <span className="text-xs text-zinc-500" title={locale === 'en-US' ? 'Failed during submission or registration before a job was created; this is not missing data' : '提交/注册阶段就失败，还没有建起 job，因此没有 jobId——这不是数据缺失'}>
                      — 提交前失败（无 jobId）
                    </span>
                  )}
                </td>
                <td className="px-2 py-3">{r.hostname ?? <span className="text-zinc-400"><Localized zh="未知" en="Unknown" /></span>}</td>
                <td className="px-2 py-3 font-mono text-xs">
                  {r.clientEndpointId ? (
                    // 64 hex 全长没人看，前 12 位足够肉眼分辨；完整值放 title 供复制核对。
                    <span title={`${r.clientEndpointId}（客户端自报，未经认证）`}>{r.clientEndpointId.slice(0, 12)}…</span>
                  ) : (
                    // 生产上这一列目前**全是空的**（客户端还没发这个 header）。显式写出来，
                    // 不要留空——留空会被读成"**这台机器没有身份**"，实际是"**这个版本的客户端
                    // 还没实现上报**"。两者对排查者意味着完全不同的下一步：前者去查机器注册，
                    // 后者去升级客户端。同 jobId 那一列的处理。
                    <span
                      className="text-zinc-400"
                      title={locale === 'en-US' ? 'This upload had no X-Forge-Client-Endpoint-Id header; the client is likely older, not unidentified' : '这次上传没有带 X-Forge-Client-Endpoint-Id header——多半是客户端版本较旧，不是这台机器没有标识'}
                    >
                      — 客户端未上报
                    </span>
                  )}
                </td>
                {/* 目前没有 project id → name 的查询端点，先显示 id（不编一个名字出来）。 */}
                <td className="px-2 py-3 font-mono text-xs text-zinc-500">{r.projectId}</td>
                <td className="px-2 py-3">{formatBytes(r.sizeBytes)}</td>
                <td className="px-2 py-3" title={`${formatDateTime(r.createdAt)} · ${formatDateTime(r.expiresAt)} 到期清理`}>
                  {formatRelativeTime(r.createdAt)}
                </td>
                <td className="px-2 py-3">
                  <div className="flex items-center justify-end gap-2">
                    {/* 直接交给浏览器下载：同源 + cookie 会话，不在 JS 里把几十 MB 读成 blob。 */}
                    <Button asChild variant="outline" size="sm">
                      <a href={`/api/reports/${r.reportId}`} download={`${r.reportId}.gz`}>
                        <Download className="size-3.5" aria-hidden="true" />
                        下载
                      </a>
                    </Button>
                    {isAdmin && (
                      <ConfirmDialog
                        trigger={
                          <Button variant="ghost" size="sm" aria-label={`删除 ${r.reportId}`}>
                            <Trash2 className="size-3.5" aria-hidden="true" />
                          </Button>
                        }
                        title={locale === 'en-US' ? 'Delete this client report?' : '删除这份客户端日志？'}
                        description="包体会从服务器磁盘上删除，不可恢复。"
                        confirmLabel="删除"
                        onConfirm={() => del.mutate(r.reportId)}
                      />
                    )}
                  </div>
                </td>
              </tr>
            ))}
          </tbody>
        </table>
      </div>
    </div>
  )
}
