// manager/web/src/components/client-reports-section.tsx —— job 详情页的「客户端日志」
// （2026-08-27「客户端日志上传」的页面一侧）
//
// 【先讲意图】构建本身的日志已经有 LogViewer（从 runner 流式取）；**这一块是另一半：客户端
// 那台机器上发生了什么**（同步失败、拉产物失败、差量没生效）。这两份日志来源不同、失败模式
// 也不同，所以是两个独立区块，不能塞进同一个查看器里——最需要客户端日志的时刻，恰恰是
// runner 那侧一个字都没有的时刻。
//
// 【三种"空"必须分开说，这是本组件唯一容易做错的地方】
//   ① manager 没配 FORGE_REPORTS_DIR（`storage.configured === false`）——功能没开，谁传都
//      收不到。**不能显示成"暂无日志"**：那会让人以为是同事没传，跑去催人，而正确的下一步
//      是找运维配存储目录。
//   ② 配了、但这个 job 没有报告——正常状态（客户端没失败，或者用的是旧版 CLI 不会上传）。
//   ③ 加载失败——真的出错了，原样把错误说出来。
// 这条对应 §㉞「同一个事实在各条路径上，能不能重试/下一步动作必须一致」：把三种完全不同
// 原因的"看不到东西"显示成同一句话，是这个项目明确列为最危险的一类缺陷（说了但说错了）。

import { useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { Download, Trash2 } from 'lucide-react'
import { Link } from 'react-router-dom'
import { api, ApiError } from '@/lib/api'
import { Localized, useLocale } from '@/lib/i18n'
import { useSession } from '@/lib/use-session'
import { ConfirmDialog } from '@/components/confirm-dialog'
import { Button } from '@/components/ui/button'
import { formatBytes, formatDateTime, formatRelativeTime } from '@/lib/format'
import { CopyButton } from '@/components/copy-button'
import {
  NETWORK_DIAGNOSIS_LABELS,
  extractTargets,
  networkDiagnosisCopyText,
  networkDiagnosisExcerpt,
  networkDiagnosisView,
} from '@/lib/network-diagnosis'

export function ClientReportsSection({ jobId }: { jobId: string }) {
  const { t, locale } = useLocale()
  const qc = useQueryClient()
  const { isAdmin } = useSession()
  const [deleting, setDeleting] = useState<string | null>(null)

  const { data, isLoading, error } = useQuery({
    queryKey: ['job-reports', jobId],
    queryFn: () => api.reports({ jobId }),
  })

  const del = useMutation({
    mutationFn: (reportId: string) => api.deleteReport(reportId),
    onSettled: () => {
      setDeleting(null)
      void qc.invalidateQueries({ queryKey: ['job-reports', jobId] })
    },
  })

  return (
    <section className="rounded-lg border border-zinc-200 bg-white" aria-labelledby="client-reports-title">
      <div className="border-b border-zinc-200 px-5 py-4">
        <div className="flex items-center justify-between gap-3">
          <h2 id="client-reports-title" className="font-medium"><Localized zh="客户端日志" en="Client reports" /></h2>
          <Link
            to={`/reports?q=${encodeURIComponent(jobId)}`}
            className="text-xs text-zinc-500 underline-offset-2 hover:text-zinc-800 hover:underline"
          >
            <Localized zh="在 Reports 查看全部" en="View all in Reports" />
          </Link>
        </div>
        <p className="mt-1 text-xs text-zinc-500">
          <Localized zh="开发机侧的日志包（gzip），由 " en="Report package from the development machine (gzip), uploaded by " /><code className="font-mono">forge report</code><Localized zh=" 上传。构建本身的日志在上面的日志区。" en=". Build logs are shown above." />
        </p>
      </div>

      <div className="px-5 py-5">
        {isLoading ? (
          <p className="text-sm text-zinc-400">{t('loading')}</p>
        ) : error ? (
          <p className="text-sm text-red-600">
            {t('errorLoading')}：{error instanceof ApiError ? error.localizedMessage(locale) : String(error)}
          </p>
        ) : data && !data.storage.configured ? (
          // ① 功能没开——跟"暂无"说的是完全不同的事，下一步动作也完全不同。
          <div className="rounded-md border border-amber-200 bg-amber-50 px-4 py-3">
            <p className="text-sm font-medium text-amber-800"><Localized zh="manager 未配置客户端日志存储目录" en="The manager has no client report storage directory configured" /></p>
            <p className="mt-1 text-xs text-amber-700">
              这不是"没人上传"——是这台 manager 没设 <code className="font-mono">FORGE_REPORTS_DIR</code>，
              所有上传都会被以 503 明确拒绝。需要运维把它指向服务器上的大盘
              （docs/manager/06-部署.md「客户端日志上传的存储目录」）。
            </p>
          </div>
        ) : !data || data.items.length === 0 ? (
          // ② 正常的"暂无"。
          <p className="text-sm text-zinc-400"><Localized zh="这个 job 还没有客户端日志（客户端未上传，或使用的 CLI 版本尚不支持）" en="This job has no client reports (the client did not upload one, or its CLI version does not support reports)" /></p>
        ) : (
          <div className="space-y-3">
            {data.items.map((r) => (
              <div key={r.reportId} className="flex items-center justify-between gap-6">
                <div className="min-w-0">
                  <p className="font-mono text-sm font-medium text-zinc-800">{r.reportId}.gz</p>
                  <p className="mt-1 truncate text-sm text-zinc-500">
                    {formatBytes(r.sizeBytes)}
                    <span className="mx-1.5 text-zinc-300">·</span>
                    {r.hostname ?? '未知主机'}
                    <span className="mx-1.5 text-zinc-300">·</span>
                    <span title={formatDateTime(r.createdAt)}>{formatRelativeTime(r.createdAt)}</span>
                    <span className="mx-1.5 text-zinc-300">·</span>
                    {/* 保留期是 7 天，过期自动清理——把"什么时候会没"写在这里，免得有人以为它一直在。 */}
                    <span className="text-zinc-400">{formatDateTime(r.expiresAt)} 到期清理</span>
                  </p>
                  {/* 包里的连通性自诊断结论（T5，2026-09-14）——四态分开说，见
                      `lib/network-diagnosis.ts` 文件头。 */}
                  <NetworkDiagnosisLine
                    raw={r.networkDiagnosis}
                    meta={{ reportId: r.reportId, jobId: r.jobId, hostname: r.hostname }}
                  />
                </div>
                <div className="flex shrink-0 items-center gap-2">
                  {/* 直接交给浏览器下载：同源 + cookie 会话，不在 JS 里把几十 MB 读成 blob。 */}
                  <Button asChild variant="outline" size="sm">
                    <a href={`/api/reports/${r.reportId}`} download={`${r.reportId}.gz`}>
                      <Download className="size-3.5" aria-hidden="true" />
                      <Localized zh="下载" en="Download" />
                    </a>
                  </Button>
                  {isAdmin && (
                    <ConfirmDialog
                      trigger={
                        <Button variant="ghost" size="sm" disabled={deleting === r.reportId}>
                          <Trash2 className="size-3.5" aria-hidden="true" />
                        </Button>
                      }
                      title={locale === 'en-US' ? 'Delete this client report?' : '删除这份客户端日志？'}
                      description="包体会从服务器磁盘上删除，不可恢复。"
                      confirmLabel="删除"
                      onConfirm={() => {
                        setDeleting(r.reportId)
                        del.mutate(r.reportId)
                      }}
                    />
                  )}
                </div>
              </div>
            ))}
          </div>
        )}
      </div>
    </section>
  )
}

/**
 * 一条客户端报告里的连通性自诊断结论（T5，2026-09-14）。
 *
 * **五态分开说**（分类与本文件头「三种空必须分开说」是同一条纪律的延伸，见
 * `lib/network-diagnosis.ts`）：没有可展示的记录 / 有结论 / 没跑成 / 本平台不支持 /
 * 不认识的文本（照原样显示）。**这一档一档分开，是这个功能唯一容易做错的地方**——尤其是
 * "没有记录"那一档，把它显示成"暂无诊断"会被读成"诊断跑了但没结论"。
 *
 * 🔴 那一档的文案**不断言成因**：后端 NULL 有 7 种成因，其中"日志很大、结论没能被读出来"是
 * 真实可达的一种（见下面 `absent` 分支那段注释与 reviewer 的 major）。
 *
 * 【形态：折叠行 + 展开区块 + 复制】（2026-09-14 用户拍板的交互）
 * 报告列表里可能挂着好几份包，**默认必须收起**（不然每份都摊开一大段）；
 * - **折叠行**：一句状态标签 + 原文摘要（完整原文进 `title`，鼠标悬停可见），基调色区分五态；
 * - **展开区块**：把结论排版清楚——状态、涉及的目标（逐条）、完整原文（等宽、保留换行）；
 * - **复制按钮**：把"贴进聊天工具就能求助"的纯文本写进剪贴板（job / 主机 / 报告 id / 状态 /
 *   结论 / 目标），复用仓库既有的 `CopyButton`（不在这里再写一份 clipboard 逻辑）。
 *
 * ⚠️ 摘要行**刻意保留 `<p title={原文}>` 这个形态**（而不是把原文藏进展开区）：qa 的 e2e
 * `client-reports-network-diagnosis.spec.ts` 用 `getByTitle(原文, {exact:true})` 定位、
 * 并按 `p.text-amber-700` / `p.text-zinc-600` 数基调分组。收起状态下那几行仍然在 DOM 里、
 * 仍然带 `title` 与基调类，所以那套断言与"默认收起"两者可以同时成立。
 *
 * ⚠️ 客户端给的那段文本**不做翻译**（英文界面也显示原文）：它自解释（含"疑似本地网络权限
 * 未开启，下一步见 …"这类动作指引），翻一遍只会多出一份可能说错的措辞。真要双语化，正确做法
 * 是让 CLI 同时写一个机器可读的状态码（见 `lib/network-diagnosis.ts` 文件头待办）。
 */
function NetworkDiagnosisLine({
  raw,
  meta,
}: {
  raw: string | null | undefined
  meta: { reportId: string; jobId: string | null; hostname: string | null }
}) {
  const { locale } = useLocale()
  const [expanded, setExpanded] = useState(false)
  const view = networkDiagnosisView(raw)
  const label = locale === 'en-US' ? NETWORK_DIAGNOSIS_LABELS[view.kind].en : NETWORK_DIAGNOSIS_LABELS[view.kind].zh
  const copyText = networkDiagnosisCopyText({
    reportId: meta.reportId,
    jobId: meta.jobId,
    hostname: meta.hostname,
    kind: view.kind,
    text: view.text,
    locale,
  })
  const panelId = `network-diagnosis-${meta.reportId}`
  const toneClass = view.tone === 'warn' ? 'text-amber-700' : view.tone === 'info' ? 'text-zinc-600' : 'text-zinc-400'

  // `absent`：不产生诊断行（qa 的 e2e 明确断言这一档下 `p[title]` 计数为 0——否则"旧包"会被
  // 读成"诊断跑了"）。只说一句我们自己的话，并保留复制按钮（求助时"这份报告没有那条记录"
  // 本身也是一条有用信息）。
  //
  // 🔴 **这句话刻意不断言成因**（reviewer 2026-09-14 的 major）：后端的 NULL 有 7 种成因，
  // "更早版本的 CLI 没写这个字段"只是最常见的一种；另一种是**真实可达的**——日志很大、解压后
  // 超过 512 MiB 扫描预算的那份包，结论同样读不出来（客户端只按**压缩后** 200MB 截断）。
  // 写死"是旧版本打的"就是把"这份包没读出来"说成了历史数据（§㉞：不是不说，是说错了）。
  // 成因的区分由后端 warn 日志承担（`report-store.ts::readNetworkDiagnosis`），页面只陈述
  // "没有可展示的记录"；复制出去的那段文本带上了"常见原因 + 也可能是读不出来"（那里是给
  // 帮忙的人看的，多给一条线索无害）。
  if (view.kind === 'absent') {
    return (
      <div className="mt-1 flex items-center justify-between gap-3">
        <p className="min-w-0 truncate text-xs text-zinc-400">
          <Localized
            zh="这份报告里没有可展示的连通性自诊断记录"
            en="No connectivity diagnosis to show for this report"
          />
        </p>
        <CopyButton text={copyText} size="sm" />
      </div>
    )
  }

  const targets = extractTargets(view.text)
  return (
    <div className="mt-1">
      <div className="flex items-center justify-between gap-3">
        <p title={view.text ?? undefined} className={`min-w-0 truncate text-xs ${toneClass}`}>
          <span className="font-medium">{label}</span>
          <span className="mx-1.5 text-zinc-300">·</span>
          {networkDiagnosisExcerpt(view.text)}
        </p>
        <div className="flex shrink-0 items-center gap-2">
          <button
            type="button"
            aria-expanded={expanded}
            aria-controls={panelId}
            onClick={() => setExpanded((prev) => !prev)}
            className="text-xs text-zinc-500 underline-offset-2 hover:text-zinc-800 hover:underline"
          >
            {expanded ? <Localized zh="收起" en="Collapse" /> : <Localized zh="展开" en="Expand" />}
          </button>
          <CopyButton text={copyText} size="sm" />
        </div>
      </div>

      {expanded && (
        <div id={panelId} className="mt-2 space-y-2 rounded-md border border-zinc-200 bg-zinc-50 px-3 py-2">
          <p className="text-xs text-zinc-500">
            <Localized zh="状态：" en="State: " />
            <span className="text-zinc-700">{label}</span>
          </p>
          {targets.length > 0 && (
            <div className="text-xs text-zinc-500">
              <Localized zh="涉及目标：" en="Targets: " />
              <ul className="mt-0.5 list-disc space-y-0.5 pl-5 font-mono text-zinc-700">
                {targets.map((target) => (
                  <li key={target} className="break-all">
                    {target}
                  </li>
                ))}
              </ul>
            </div>
          )}
          <div className="text-xs text-zinc-500">
            <Localized zh="完整原文：" en="Full message: " />
            <pre className="mt-0.5 whitespace-pre-wrap break-words font-mono text-zinc-700">{view.text}</pre>
          </div>
        </div>
      )}
    </div>
  )
}
