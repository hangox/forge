// manager/web/src/components/sync-files-section.tsx —— #52，用户直接提的需求：
// "我希望可以显示每次 job 都修改了哪些文件，就是同步了什么文件过来，最后修改成功。
// 现在没有文件改动的显示，我不知道每个 job 是什么情况。"
//
// 折叠面板 + 懒加载（只有展开时才真的发请求，见 `enabled: open`）——跟产物/日志不同，这份
// 信息大多数时候用户不需要每次都看，默认收起避免详情页信息过载。
//
// 【三种展示分支，不能混着判断】跟后端 `WorkspaceMeta.pending_sync_steps`/
// `JobSyncSnapshot` 的设计完全对应，展示层照抄这三种情况，不能只看某一个字段就下结论：
//   ① `data === null`——这个 job 从没走到 reserve 那一步（还没到同步阶段，或者 workspace
//      已经被回收）。这是正常状态，不是错误。
//   ② `data.unchangedSinceLastBuild === true`——**必须只显示这句话，不能把 `data.steps`
//      里的列表再列一遍**（team-lead 拍板的正确性要求：那份列表属于更早一次真正发生变化的
//      同步，不是这次的，混在一起显示会让用户以为这次构建改了这些文件，是主动给错答案）。
//   ③ `data.steps`——**有序数组**，同一次构建可能累积多个同步步骤（比如 git-base 对齐 +
//      紧接着一次 changeset 推未提交差异），每一步的参照系不同（git-base 相对上一个
//      commit，changeset 相对上一次同步的工作区状态），**不能合并成一个扁平列表**——这是
//      第一版真实踩过的 bug：覆盖语义会把 git-base 那一步的全部变化整个吃掉，用户以为
//      "这次构建只改了一个文件"，实际上还对齐了一批 commit 带来的改动。按步骤分段展示，
//      每步自己的 `mode` 决定渲染成"只报总数"（full）还是"列增/改/删清单"（changeset/
//      git_base）。步骤数 ≤ 1 时不显示"第 N 步"这种编号包装，直接展示这一步的内容——
//      单步场景是最常见的情况，不应该为了通用性让它看起来比实际更复杂。

// 【#64：两种"截断"不要混淆】`data.stepsTruncated`（本文件下面渲染在步骤列表最上面）说的
// 是"这次构建累积期间，步骤本身超过了 runner 侧 `MAX_PENDING_SYNC_STEPS` 上限、丢了最老的
// 几步"；`SyncFilesSummary.truncated`（渲染在 `SyncSummaryBody` 里，紧挨着具体那一步）说的
// 是"这一步内部的文件列表超过 5000 条被截断"。两者是完全独立的维度，一次构建可能只命中
// 其中一个，也可能两个都命中——分开展示，不能合并成一条笼统的"数据不全"，否则用户分不清
// 丢的是"早期的几个同步步骤"还是"某一步里的部分文件名"。
import { useState } from 'react'
import { useQuery } from '@tanstack/react-query'
import { ChevronDown, Search } from 'lucide-react'
import { api, ApiError, type SyncFilesResponse, type SyncFilesSummary } from '@/lib/api'
import { Localized, useLocale } from '@/lib/i18n'
import { Collapsible, CollapsibleContent, CollapsibleTrigger } from '@/components/ui/collapsible'
import { Input } from '@/components/ui/input'

const MODE_LABEL: Record<SyncFilesSummary['mode'], { zh: string; en: string }> = {
  changeset: { zh: '增量同步（changeset）', en: 'Incremental sync (changeset)' },
  full: { zh: '全量同步（full）', en: 'Full sync (full)' },
  git_base: { zh: 'git 基线对齐（git-base）', en: 'Align git baseline (git-base)' },
}

function errorMessage(err: unknown): string {
  if (err instanceof ApiError) {
    if (err.code === 'RUNNER_UNREACHABLE') return '连不上这个 job 的 runner（runner 可能离线），暂时无法查看同步内容'
    if (err.code === 'RUNNER_REQUEST_FAILED') return `向 runner 请求同步内容失败：${err.message}`
    return `加载失败：${err.message}`
  }
  return `加载失败：${err instanceof Error ? err.message : String(err)}`
}

/** 单个分类（新增/修改/删除）的可搜索列表——三个分类各自独立过滤，不共用一个搜索状态，
 * 因为用户通常是在某一类里找特定文件，不是同时搜三类。 */
function FileList({ label, paths: maybePaths, colorClass }: { label: string; paths: string[] | undefined; colorClass: string }) {
  const { locale } = useLocale()
  const [filter, setFilter] = useState('')
  const localizedLabel = locale === 'en-US' ? ({ 新增: 'Added', 修改: 'Modified', 删除: 'Deleted' } as Record<string, string>)[label] ?? label : label
  const paths = maybePaths ?? [] // runner 侧空列表整个省略这个 key（skip_serializing_if），不是发一个 []
  if (paths.length === 0) return null
  const filtered = filter.trim() === '' ? paths : paths.filter((p) => p.toLowerCase().includes(filter.trim().toLowerCase()))

  return (
    <div>
      <div className="mb-1.5 flex items-center justify-between gap-3">
        <h3 className="text-xs font-medium text-zinc-500">
          <span className={`mr-1.5 inline-block size-2 rounded-sm ${colorClass}`} />
          {localizedLabel} <span className="font-mono text-zinc-400">{paths.length}</span>
        </h3>
        {paths.length > 8 && (
          <div className="relative">
            <Search className="pointer-events-none absolute left-2 top-1/2 size-3 -translate-y-1/2 text-zinc-400" aria-hidden="true" />
            <Input
              value={filter}
              onChange={(e) => setFilter(e.target.value)}
              placeholder={locale === 'en-US' ? 'Filter paths…' : '过滤路径…'}
              className="h-6 w-40 pl-6 text-xs"
            />
          </div>
        )}
      </div>
      <div className="max-h-48 overflow-y-auto rounded-md border border-zinc-100 bg-zinc-50/60">
        {filtered.length === 0 ? (
          <p className="px-3 py-2 text-xs text-zinc-400"><Localized zh="没有匹配的路径" en="No matching paths" /></p>
        ) : (
          <ul className="divide-y divide-zinc-100 font-mono text-xs">
            {filtered.map((p) => (
              <li key={p} className="truncate px-3 py-1 text-zinc-700" title={p}>
                {p}
              </li>
            ))}
          </ul>
        )}
      </div>
    </div>
  )
}

/** 单个同步步骤的内容——不带"第 N 步"这种编号包装，那部分由调用方（`SyncStepsBody`）
 * 决定要不要加，这里只管一个步骤自己的展示逻辑。 */
function SyncSummaryBody({ sync }: { sync: SyncFilesSummary }) {
  const { locale } = useLocale()
  if (sync.mode === 'full') {
    return (
      <div>
        <p className="text-sm text-zinc-700">
          {(locale === 'en-US' ? MODE_LABEL.full.en : MODE_LABEL.full.zh)} · <Localized zh="共 " en="" /><span className="font-mono font-medium">{sync.totalFiles}</span><Localized zh=" 个文件" en=" files" />
        </p>
        <p className="mt-1 text-xs text-zinc-500"><Localized zh="全量同步是整个工作区的整体替换，不区分“哪些文件变了”，只报总数。" en="A full sync replaces the workspace as a whole and reports only the total, not which files changed." /></p>
      </div>
    )
  }

  return (
    <div className="space-y-4">
      <div className="flex items-center justify-between">
        <p className="text-sm text-zinc-700">
          {(locale === 'en-US' ? MODE_LABEL[sync.mode].en : MODE_LABEL[sync.mode].zh)} · <Localized zh="共 " en="" /><span className="font-mono font-medium">{sync.totalFiles}</span><Localized zh=" 个文件变动" en=" file changes" />
        </p>
        <span className="font-mono text-xs text-zinc-500">manifest v{sync.manifestVersion}</span>
      </div>
      {sync.truncated && (
        <p className="rounded-md border border-amber-200 bg-amber-50 px-3 py-2 text-xs text-amber-800">
          文件数量超过单类 5000 条上限，下面每一类都只显示前 5000 条，不是全部——共 {sync.totalFiles} 个文件发生变动。
        </p>
      )}
      {(sync.added?.length ?? 0) === 0 && (sync.modified?.length ?? 0) === 0 && (sync.deletes?.length ?? 0) === 0 ? (
        <p className="text-sm text-zinc-400"><Localized zh="这次同步没有实际的文件变动" en="This sync contained no file changes" /></p>
      ) : (
        <div className="grid gap-4 sm:grid-cols-3">
          <FileList label="新增" paths={sync.added} colorClass="bg-emerald-500" />
          <FileList label="修改" paths={sync.modified} colorClass="bg-sky-500" />
          <FileList label="删除" paths={sync.deletes} colorClass="bg-red-500" />
        </div>
      )}
    </div>
  )
}

/** 多个同步步骤的整体展示——步骤数 ≤ 1 时自然退化成"直接展示这一步"，不额外包装编号
 * （常见情况的展示形态跟改动前完全一样）；步骤数 > 1 时才加上"共 N 步"的标题和每步的
 * 编号，让用户看清这是一条完整的因果链，不是最后一步凭空出现。 */
/** #64：步骤数超过 runner 侧上限时的提示——只在真的发生过截断时渲染，放在步骤列表最
 * 上面（不属于任何单个步骤，见文件头注释）。 */
function StepsTruncatedNotice() {
  return (
    <p className="mb-3 rounded-md border border-amber-200 bg-amber-50 px-3 py-2 text-xs text-amber-800">
      这次构建累积的同步步骤数超过了上限，最早的一部分步骤已经被丢弃，下面只展示保留下来的最新一段——不是这次构建实际发生的全部同步历史。
    </p>
  )
}

function SyncStepsBody({ steps, stepsTruncated }: { steps: SyncFilesSummary[]; stepsTruncated: boolean }) {
  if (steps.length <= 1) {
    const only = steps[0]
    return (
      <div className="px-5 py-5">
        {stepsTruncated && <StepsTruncatedNotice />}
        {only ? <SyncSummaryBody sync={only} /> : <p className="text-sm text-zinc-400"><Localized zh="这个 workspace 还没有任何同步记录" en="This workspace has no sync records yet" /></p>}
      </div>
    )
  }

  return (
    <div className="px-5 py-5">
      {stepsTruncated && <StepsTruncatedNotice />}
      <p className="mb-3 text-sm font-medium text-zinc-800"><Localized zh={`本次构建的源码同步（${steps.length} 步）`} en={`Source sync for this build (${steps.length} steps)`} /></p>
      <div className="space-y-5">
        {steps.map((step, i) => (
          <div key={i} className="border-l-2 border-zinc-200 pl-4">
            <p className="mb-2 text-xs font-medium text-zinc-500"><Localized zh={`第 ${i + 1} 步`} en={`Step ${i + 1}`} /></p>
            <SyncSummaryBody sync={step} />
          </div>
        ))}
      </div>
    </div>
  )
}

/**
 * #65 复核结论：#52 自测和 qa 走查各自独立撞到/尝试复现过一次"折叠面板展开后内容空白"，
 * 两次判断都没有互相独立确认（developer-ui 是自己诊断自己遇到的现象，qa 是没复现出来不等于
 * 证伪），具体时间点的完整讨论见任务 #65 记录，这里不重复。
 *
 * 复核时看这份组件代码本身，发现了一个跟"Radix 动画时序竞态"完全独立、且更结构性的可疑点：
 * 原来的写法是五个各自独立的 `{cond && <...>}` JSX 判断，"总有且仅有一个分支命中"是一个**隐式
 * 不变量**——没有任何东西强制这五个布尔条件互斥且穷尽。具体漏了哪个组合：`data` 在 TanStack
 * Query 里的类型是 `SyncFilesResponse | null | undefined`，`null` 有专门分支处理（"还没有同步
 * 文件信息"），但 `undefined`（查询还没跑出结果——不仅是 `isLoading` 为 true 的那段时间，
 * 理论上也包括 `enabled` 刚从 false 翻到 true、观察者还没来得及同步的任何一次渲染）**没有任何
 * 分支覆盖**，那种情况下五个条件全部为 false，`<div>` 内部真的什么都不渲染——不管这个 gap
 * 有没有在实践中被踩到过，它都是一个真实存在、独立于 Radix 点击时序的"可能全灭"的路径。
 *
 * 这里不去继续论证"点击时序竞态"那个假说是否成立（已经没有更多可以低成本验证的手段），而是
 * 换一个更划算的角度直接把结构性漏洞堵上：改成一个 if/else 链的纯函数，"总有一个分支命中"由
 * JS 语言本身保证（函数必须 return 点什么），不再依赖人肉盯着几个独立布尔条件的排列组合——
 * 不管原来报告的"偶现空白"是不是这个 `undefined` 分支缺失导致的，修完之后这一类"面板展开但
 * 内容真的什么都没有"的路径已经被结构性地排除掉了。
 */
function SyncFilesBody({ isLoading, error, data }: { isLoading: boolean; error: unknown; data: SyncFilesResponse | null | undefined }) {
  if (isLoading) return <p className="px-5 py-5 text-sm text-zinc-400"><Localized zh="加载中…" en="Loading…" /></p>
  if (error) return <p className="px-5 py-5 text-sm text-red-700">{errorMessage(error)}</p>
  if (data === null) {
    return <p className="px-5 py-5 text-sm text-zinc-400"><Localized zh="这个 job 还没有同步文件信息（还没有走到同步阶段，或 workspace 已被回收）" en="This job has no sync file information (sync has not started, or the workspace was reclaimed)" /></p>
  }
  if (data === undefined) {
    // 结构性兜底——正常路径下不应该走到这里（要么 isLoading 还没结束，要么已经有 data 了），
    // 但万一命中，也绝不能让面板展开后真的什么都不显示，退化成跟"加载中"一样的展示。
    return <p className="px-5 py-5 text-sm text-zinc-400"><Localized zh="加载中…" en="Loading…" /></p>
  }
  if (data.unchangedSinceLastBuild) {
    return <p className="px-5 py-5 text-sm text-zinc-600"><Localized zh="本次未发生新同步，源码与上一次构建相同。" en="No new sync occurred; the source is unchanged from the previous build." /></p>
  }
  return <SyncStepsBody steps={data.steps ?? []} stepsTruncated={data.stepsTruncated} />
}

export function SyncFilesSection({ jobId }: { jobId: string }) {
  const [open, setOpen] = useState(false)

  const { data, error, isLoading } = useQuery({
    queryKey: ['job-sync-files', jobId],
    queryFn: () => api.jobSyncFiles(jobId),
    enabled: open, // 懒加载：只有展开时才真的发请求，见文件头注释
  })

  return (
    <Collapsible open={open} onOpenChange={setOpen} className="rounded-lg border border-zinc-200 bg-white">
      <CollapsibleTrigger className="group flex w-full items-center justify-between gap-6 px-5 py-4 text-left">
        <div className="flex items-center gap-2">
          <ChevronDown className="size-4 text-zinc-400 transition-transform group-data-[state=closed]:-rotate-90" aria-hidden="true" />
          <h2 className="font-medium"><Localized zh="同步内容" en="Sync contents" /></h2>
        </div>
        <p className="text-xs text-zinc-500"><Localized zh="这次构建同步了哪些文件" en="Files synced for this build" /></p>
      </CollapsibleTrigger>
      <CollapsibleContent>
        <div className="border-t border-zinc-200">
          <SyncFilesBody isLoading={isLoading} error={error} data={data} />
        </div>
      </CollapsibleContent>
    </Collapsible>
  )
}
