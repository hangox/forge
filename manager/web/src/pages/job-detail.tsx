import { formatJobCommand } from '@/lib/format'
// manager/web/src/pages/job-detail.tsx —— 05 篇「3. Job 详情（/jobs/:id）」
//
// 页面核心是日志，元信息压缩在头部。
//
// 【契约缺口，已补上一半】BuildSnapshot（GET /api/jobs/:id 的响应形状，schema/entities.ts
// buildSnapshotBase）原来不含来源开发机 hostname，所以本页只渲染 "→ {runner.name}"，05 篇
// 线框里的 "mbp-m5 → runner-host-01" 拿不到。2026-09-03 把 submittedByHostname / workspaceTag /
// clientEndpointId 补进了 BuildSnapshot，"提交自 X · 工作区 Y → runner" 这条线框已经能渲染。
// **镜像 tag 仍然拿不到**（契约里还是没有），继续不展示。
//
// 🔴 为什么这一条是"事故修复"而不是"信息补全"：project token 全项目共享，`forge jobs` 列出
// 所有人的 job 且不标归属；2026-09-03 有人因此挑错行、pull 了别人的产物（两个 job 的
// project/command 逐字相同，只差 29 秒），拿到不含本轮改动的包。他做了 dex 反向验证才发现。
// ⇒ 这一栏要回答的问题只有一个：**这个 job 是不是我提交的**。

import { useEffect, useState } from 'react'
import { useLocation, useNavigate, useParams } from 'react-router-dom'
import { useQuery, useQueryClient } from '@tanstack/react-query'
import { ChevronLeft, Copy } from 'lucide-react'
import { terminalJobStatuses } from '@schema'
import type { JobStatus } from '@schema'
import { api, ApiError } from '@/lib/api'
import { Localized, useLocale } from '@/lib/i18n'
import { classifyJobDetailState } from '@/lib/query-state'
import { resolveSameOriginPath } from '@/lib/safe-internal-path'
import { useJobEvents } from '@/lib/use-job-events'
import { useJobLogView } from '@/lib/use-job-log-view'
import { useSession } from '@/lib/use-session'
import { useManagerVersion } from '@/lib/use-manager-version'
import { WEB_BUILD_INFO } from '@/lib/web-build-info'
import { JobStatusBadge } from '@/components/job-status-badge'
import { LogViewer } from '@/components/log-viewer'
import { ComponentVersionsText } from '@/components/component-versions'
import { SyncFilesSection } from '@/components/sync-files-section'
import { AllocationSection } from '@/components/allocation-section'
import { ClientInfoSection } from '@/components/client-info-section'
import { ArtifactPullSection } from '@/components/artifact-pull-section'
import { ClientReportsSection } from '@/components/client-reports-section'
import { ConfirmDialog } from '@/components/confirm-dialog'
import { SyncStatsBadge } from '@/components/sync-stats-badge'
import { CancellationNote } from '@/components/cancellation'
import { Button } from '@/components/ui/button'
import { formatDurationMs, formatEtaSeconds, formatBytes, truncateHash } from '@/lib/format'

function isTerminal(status: JobStatus): boolean {
  return (terminalJobStatuses as readonly string[]).includes(status)
}

function copyToClipboard(text: string) {
  void navigator.clipboard?.writeText(text)
}

export default function JobDetail() {
  const { locale, t } = useLocale()
  const { id } = useParams<{ id: string }>()
  const jobId = id!
  const navigate = useNavigate()
  const location = useLocation()
  // 回来路（docs/design/31 §十四 批次 1）：进详情时 `jobs.tsx` 把当时的 query 塞进 navigate 的
  // state（`{ from: '/jobs?status=failed&page=2' }`），返回时原样回去。
  // 🔴 **不要用 `navigate(-1)`**：直接打开详情页时没有上一页，会退到浏览器之外。
  // ⚠️ state 可能被伪造/污染，只接受**同源路径**——**不要**手写 `startsWith('/')` /
  // `!startsWith('//')` 这类前缀判断，2026-09-10 reviewer 实测证明它能被 `/\evil.com`
  // （字面反斜杠）绕过：`.startsWith('/')` 为真、`.startsWith('//')` 为假，通过朴素校验，
  // 而 WHATWG URL 解析器把 `\` 当 `/` 处理，`new URL('/\\evil.com', location.origin).origin`
  // 是 `https://evil.com`；react-router 的 `navigate()` 在真实浏览器里对跨源 URL 会先抛
  // `SecurityError`，但它的 catch 分支吞掉该错误并回退到 `window.location.assign(url)`——
  // 端到端验证过最终 `page.url()` 真的变成 `http://evil.com/`。用同一套解析器判断
  // （`resolveSameOriginPath`，`lib/safe-internal-path.ts`），就不存在"手写判断漏想一种
  // 写法"的问题空间。
  const rawFrom = (location.state as { from?: unknown } | null)?.from
  // ⚠️ 这里的 `location`（上面 `useLocation()`）是 react-router 的 `Location`，没有
  // `.origin`——要判同源用的是**浏览器全局** `window.location.origin`，两者别混。
  const backTo = resolveSameOriginPath(rawFrom, window.location.origin, '/jobs')
  const qc = useQueryClient()
  const { isAdmin } = useSession()
  const managerVersion = useManagerVersion()
  const [canceling, setCanceling] = useState(false)
  const [copiedHash, setCopiedHash] = useState<number | null>(null)

  // 状态流与日志流是两条独立协议：前者仍由 useJobEvents 驱动 Query，后者走新 log-view
  // 有界快照/批次接口。历史浏览时日志流会主动暂停，不能继续复用旧的全文 /logs SSE。
  useJobEvents(jobId)

  const { data: snapshot, isLoading, error, refetch, isFetching } = useQuery({
    queryKey: ['job', jobId],
    queryFn: () => api.job(jobId),
    enabled: Boolean(jobId),
    // ⚠️ **不要在这里加 `retry: false`**（我加过一次、被 e2e 打红）：实测它让
    // `e2e/cancellation-source.spec.ts` 的 5 条用例失败——那些用例"建完 job 立刻打开详情页"，
    // 首次请求会偶发失败一次，QueryClient 的默认 `retry: 1` 把它救回来了，`retry: false`
    // 则直接渲染成错误页（`detailHeaderText` 找不到 header）。404/5xx 的判定不依赖重试次数
    // （`lib/query-state.ts` 只认最终的 error），多一次重试只是让"不存在/加载失败"晚约 1s
    // 出现。⇒ 保持 QueryClient 的默认策略，别在这里单独收紧。
  })

  const logView = useJobLogView(jobId, snapshot?.status)

  useEffect(() => {
    if (snapshot && isTerminal(snapshot.status)) setCanceling(false)
  }, [snapshot?.status])

  // 🔴 三态化（docs/design/31 §十四 批次 0.5 ①）：原实现是 `isLoading || !snapshot` ⇒
  // 404 之后 `isLoading=false, snapshot=undefined`，条件**仍然成立** ⇒ 页面永久停在
  // 「加载中…」——"id 打错"和"正在加载"完全同形（§㉟）。判定逻辑在 `lib/query-state.ts`，
  // 那里有单测钉住 404/5xx/正常三支。
  const errorStatus = error instanceof ApiError ? error.status : null
  const state = classifyJobDetailState({ isLoading, error, errorStatus, hasSnapshot: Boolean(snapshot) })

  if (state === 'loading') {
    return <div className="text-sm text-zinc-400">{t('loading')}</div>
  }

  if (state === 'not-found') {
    return (
      <div className="space-y-3">
        <p className="text-sm text-zinc-700">
          这个构建不存在——可能是旧链接，或者 id 输错了。
        </p>
        <p className="text-sm text-zinc-500">
          job id：<code className="rounded bg-zinc-100 px-1 py-0.5">{jobId}</code>
        </p>
        <Button variant="outline" size="sm" onClick={() => navigate(backTo)}>
          返回 Jobs 列表
        </Button>
      </div>
    )
  }

  if (state === 'error' || !snapshot) {
    return (
      <div className="space-y-3">
        <p className="text-sm text-red-600">
          ✕ 加载失败：{error instanceof ApiError ? error.message : String(error)}
        </p>
        <div className="flex gap-2">
          <Button variant="outline" size="sm" onClick={() => void refetch()} disabled={isFetching}>
            {isFetching ? '重试中…' : '重试'}
          </Button>
          <Button variant="outline" size="sm" onClick={() => navigate(backTo)}>
            <Localized zh="返回 Jobs 列表" en="Back to Jobs" />
          </Button>
        </div>
      </div>
    )
  }

  const timeline = snapshot.timeline
  const now = Date.now()

  const segments: { label: string; ms: number; color: string }[] = []
  if (timeline.readyAt !== null) {
    segments.push({ label: '同步', ms: Math.max(0, timeline.readyAt - timeline.createdAt), color: 'bg-emerald-500' })
    const queueEnd = timeline.assignedAt ?? (!isTerminal(snapshot.status) && timeline.startedAt === null ? now : null)
    if (queueEnd !== null && queueEnd > timeline.readyAt) {
      segments.push({ label: '排队', ms: queueEnd - timeline.readyAt, color: 'bg-zinc-400' })
    }
  }
  if (timeline.startedAt !== null) {
    const buildEnd = timeline.finishedAt ?? now
    segments.push({ label: '构建', ms: Math.max(0, buildEnd - timeline.startedAt), color: 'bg-sky-500' })
  }
  const totalMs = segments.reduce((sum, s) => sum + s.ms, 0) || 1

  const handleCancel = async () => {
    const result = await api.cancelJob(jobId)
    if (result.status === 'cancel_requested') setCanceling(true)
    qc.invalidateQueries({ queryKey: ['job', jobId] })
  }

  const handleForceRelease = async () => {
    await api.forceReleaseJob(jobId)
    qc.invalidateQueries({ queryKey: ['job', jobId] })
  }

  return (
    <div className="space-y-6">
      <button
        onClick={() => navigate(backTo)}
        className="inline-flex items-center gap-1 text-sm text-zinc-500 transition-colors hover:text-zinc-950"
      >
        <ChevronLeft className="size-4" aria-hidden="true" />
        <Localized zh="返回 Jobs" en="Back to Jobs" />
      </button>

      <header className="rounded-lg border border-zinc-200 bg-white p-6">
        <div className="flex items-start justify-between gap-6">
          <div>
            <div className="flex items-center gap-2">
              <JobStatusBadge status={snapshot.status} uncertain={snapshot.uncertainSince !== null} />
              <span className="text-zinc-300">/</span>
              <span className="font-mono text-xs text-zinc-500">{snapshot.jobId}</span>
            </div>
            <h1 className="mt-3 text-2xl font-semibold tracking-tight">{snapshot.project}</h1>
          </div>
          {isAdmin && !isTerminal(snapshot.status) && (
            <ConfirmDialog
              trigger={
                <Button variant="outline" disabled={canceling}>
                  {canceling ? '取消中…' : '取消构建'}
                </Button>
              }
              title={locale === 'en-US' ? 'Cancel this build?' : '取消这次构建？'}
              description={locale === 'en-US' ? 'A running build will be asked to stop; artifacts already produced will be discarded. This cannot be undone.' : '正在运行的构建会被要求停止；已经产生的产物会被丢弃。这个操作不可撤销。'}
              confirmLabel="取消构建"
              onConfirm={handleCancel}
            />
          )}
        </div>

        <div className="mt-5 rounded-md border border-zinc-200 bg-zinc-50 px-4 py-3 font-mono text-sm text-zinc-800">
          $ {formatJobCommand(snapshot)}
        </div>

        <p className="mt-4 flex flex-wrap items-baseline gap-x-2 gap-y-1 text-sm text-zinc-600">
          <Localized zh="提交自" en="Submitted from" />
          {/* 主显示 hostname + 工作区：两者都在提交时写入、**不被后续 pull 改写**，是页面上
              唯一能回答"这个 job 是不是我的"的两个字段。工作区（workspaceTag）尤其关键——
              事故当天两个 job 的 hostname 不同但可能是同一台机器换了网络名，只有 workspaceTag
              真的区分开了两个 worktree。null 一律显式写「未记录」，不留空白：空白跟"这台机器
              叫空字符串"在页面上同形，而这两列是后加的、旧 job 全是 null。 */}
          <strong className="font-medium text-zinc-800">{snapshot.submittedByHostname ?? '未记录'}</strong>
          <span className="text-zinc-300">·</span>
          <Localized zh="工作区" en="Workspace" />
          <strong
            className="font-mono font-medium text-zinc-800"
            title={locale === 'en-US' ? 'Workspace identity is the first 12 characters of sha256(the absolute workspace path at submission time).' : '工作区标识 = sha256(提交时的工作目录绝对路径) 前 12 位（本机 ~/.forge/state/ 里存着同一个值）。它区分的是「哪个工作目录」，不是「哪台机器」——不同机器上路径相同会撞。'}
          >
            {snapshot.workspaceTag ?? '未记录'}
          </strong>
          <span className="mx-1 text-zinc-300">→</span>
          <strong className="font-medium text-zinc-800">{snapshot.runner?.name ?? '尚未分配 runner'}</strong>
          {/* 版本徽章（2026-09-15 引入，2026-09-17 从"只有 manager"扩成"manager + web 两行"，
              还原设计稿 job 详情页头部那个 badge）。
              ⚠️ 设计稿同一处还画了"镜像 tag"，**这个不做**——`BuildSnapshot` 契约里根本没有
              这个字段（见本文件头部"契约缺口"那段），拿别的东西冒充只会造出第二个自证陷阱。
              位置：`ml-auto` 推到这一行的最右端，窄屏 wrap 后自成一行，不挤动"提交自/工作区/runner"
              这三个真正回答"这是我的构建吗"的字段。

              🔴 **契约变了：这里现在永远渲染**（以前是 `managerVersion && (...)` 整体不画）。
              web 那半是构建期常量，不存在"拿不到"这个状态。这条徽章最常被用来核对"这次
              升级有没有生效"——这时用户往往是已登录的旧 tab（`RequireAuth` 只在挂载时查一次
              `GET /api/session`，没有 `refetchInterval`，也没有任何地方对它主动 `refetch()`，
              session 校验不会因为 manager 重启而重新触发），而这次 `manager-health` 查询
              （`GET /healthz`）可能因为 manager 重启的窄窗口、或探针请求本身超时/被中断而
              **单独**失败；manager 真的整体不可达时，`/api/session` 与 `/healthz` 走同一条
              反代路径、同一个 backendHost（`web-server/server.mjs` 的 `isProxyPath`），会
              **同时**失败——用户会被 `RequireAuth` 挡在 `/login`，根本到不了这个徽章。
              manager 半边缺失时由 `ComponentVersionsText` 自己按 `null` 处理。 */}
          <span
            className="ml-auto inline-flex items-center rounded bg-zinc-100 px-1.5 py-0.5 text-[11px] text-zinc-500"
            title={t('buildVersionsTitle')}
          >
            <ComponentVersionsText manager={managerVersion} web={WEB_BUILD_INFO} />
          </span>
        </p>

        {/* 「是谁取消的」紧跟在提交来源后面：这两个字段合起来才回答"这次构建怎么没的"——
            谁提交的 → 被谁取消/被谁顶掉。只有 canceledByKind 非空、或状态已是 canceled 时
            才渲染（组件自己挡着，见 components/cancellation.tsx 文件头那条自守注释）。 */}
        <CancellationNote
          canceledByKind={snapshot.canceledByKind}
          canceledBy={snapshot.canceledBy}
          jobStatus={snapshot.status}
          projectName={snapshot.project}
        />

        {/* clientEndpointId 单独一行、次要位置、**标成它真实的语义**。它会被任何一次 pull
            覆盖成拉取方的值（capability 签发路径），所以它回答的是"最近谁碰过这个 job"，
            不是"谁提交的"——把它标成机器标识/提交者会造出一个自证陷阱：用户自己去看一眼，
            它就变成用户自己的值。不显示也是一种合理选择，这里选择显示但如实标注，因为
            排障时"别人拉过我的 job"本身是有用的信号。 */}
        {snapshot.clientEndpointId != null && (
          <p className="mt-1 text-xs text-zinc-400">
            最近为它申请过凭据的客户端{' '}
            <span
              className="font-mono"
              title={`完整值 ${snapshot.clientEndpointId}\n⚠️ 这个字段会被任何一次 forge pull 改写成拉取方的值，表示「最近谁申请过凭据」，不是「谁提交的」——不要用它判断 job 归属。`}
            >
              {snapshot.clientEndpointId.slice(0, 12)}…
            </span>
          </p>
        )}

        {snapshot.uncertainSince !== null && (
          <div className="mt-4 flex items-center justify-between gap-4 rounded-md border border-amber-200 bg-amber-50 px-4 py-3">
            <p className="text-sm text-amber-800">
              与 runner 失联 {formatDurationMs(now - snapshot.uncertainSince)} · 构建可能仍在进行
            </p>
            {isAdmin && (
              <ConfirmDialog
                trigger={<Button size="sm" variant="destructive"><Localized zh="强制释放" en="Force release" /></Button>}
                title={locale === 'en-US' ? 'Force-release this job?' : '强制释放这个 job？'}
                description={locale === 'en-US' ? 'If the container is still running, it will finish but its result will be ignored; this job will be marked canceled. Use only when you do not need to wait for the original result.' : '若容器实际还在跑，它会继续跑完，但结果会被忽略——这个 job 会被标记为已取消。仅在确认不需要等待原构建结果时使用。'}
                confirmLabel="强制释放"
                onConfirm={handleForceRelease}
              />
            )}
          </div>
        )}

        {(snapshot.status === 'waiting' || snapshot.status === 'queued') ? (
          <section className="mt-6 rounded-md border border-amber-200 bg-amber-50/60 px-4 py-4">
            {snapshot.status === 'waiting' ? (
              <>
                <p className="text-sm font-medium text-amber-800">
                  等待该开发机同工程的前序构建 · 前面 {snapshot.workspaceQueuePosition ?? '?'} 个 · 预计{formatEtaSeconds(snapshot.etaSeconds)}
                </p>
                <p className="mt-1 text-xs text-amber-700"><Localized zh="轮到时才会同步源码" en="Source will sync when this build reaches its turn" /></p>
              </>
            ) : (
              <p className="text-sm font-medium text-amber-800">
                等待 {snapshot.runner?.name ?? 'runner'} 空闲 · 前面 {snapshot.runnerQueuePosition ?? '?'} 个 · 预计{formatEtaSeconds(snapshot.etaSeconds)}
              </p>
            )}
          </section>
        ) : (
          segments.length > 0 && (
            <section className="mt-6" aria-labelledby="timeline-title">
              <div className="mb-2 flex items-center justify-between">
                <h2 id="timeline-title" className="text-sm font-medium"><Localized zh="本次耗时" en="Timing" /></h2>
                <span className="font-mono text-xs text-zinc-500">
                  {isTerminal(snapshot.status) ? snapshot.status : '运行中'} · {formatDurationMs(totalMs)}
                </span>
              </div>
              <div className="flex h-2 overflow-hidden rounded-full bg-zinc-100">
                {segments.map((s) => (
                  <div key={s.label} className={s.color} style={{ width: `${(s.ms / totalMs) * 100}%` }} title={`${locale === 'en-US' ? ({ 同步: 'Sync', 排队: 'Queue', 构建: 'Build' } as Record<string, string>)[s.label] ?? s.label : s.label} ${formatDurationMs(s.ms)}`} />
                ))}
              </div>
              <div className="mt-2 flex flex-wrap gap-5 text-xs text-zinc-500">
                {segments.map((s) => (
                  <span key={s.label}>
                    <i className={`mr-1 inline-block size-2 rounded-sm ${s.color}`} />
                    {(locale === 'en-US' ? ({ 同步: 'Sync', 排队: 'Queue', 构建: 'Build' } as Record<string, string>)[s.label] ?? s.label : s.label)} {formatDurationMs(s.ms)}
                  </span>
                ))}
              </div>
              {/* 源码同步 stats（mode/bytes/files）——设计 20 §8.2 的「源码同步」一行。同步耗时
                  已经在上面图例里（"同步 X"），这里补的是"为什么同步了这么久"的答案：是增量
                  3MB 还是全量 665MB。syncStats 在 ready→queued 落库，时间轴上只有走到同步完成
                  之后才非空；waiting/leased/syncing 时还是 null，不渲染（null 不是错误，见
                  common.ts::syncStats 的语义）。 */}
              {snapshot.syncStats !== null && (
                <div className="mt-3 flex flex-wrap items-center gap-2 text-xs">
                  <span className="font-medium text-zinc-500"><Localized zh="源码同步" en="Source sync" /></span>
                  <SyncStatsBadge stats={snapshot.syncStats} />
                </div>
              )}
            </section>
          )
        )}
      </header>

      {snapshot.status !== 'waiting' && snapshot.status !== 'queued' && (
        <LogViewer
          jobId={jobId}
          logs={logView.logs}
          windowTruncated={logView.windowTruncated}
          retentionTruncated={logView.retentionTruncated}
          unavailable={logView.logUnavailable}
          hasMoreBefore={logView.hasMoreBefore}
          loadingEarlier={logView.loadingEarlier}
          onLoadEarlier={logView.loadEarlier}
          historyPaused={logView.historyPaused}
          onReturnLatest={logView.returnLatest}
          retryExhausted={logView.retryExhausted}
          resetRetryExhausted={logView.resetRetryExhausted}
          logGap={logView.logGap}
          resetReason={logView.logResetReason}
        />
      )}

      {/* #52，reviewer 审出的可见性条件错误：`reserve`（真正生成 sync-files 数据的那一步）
          只会发生在 leased/syncing 阶段、且必须在 ready 之前完成——`ready` 是瞬态，
          reducer.ts 同一步直接落到 queued，不会作为一个真实停留过的状态被观察到。也就是说
          **到 queued 的那一刻，reserve 已经必然发生过**，数据已经就绪；反而是
          waiting/leased/syncing 这三个阶段大概率还没 reserve，请求了也只会拿到"还没有
          信息"。第一版写成 `status !== 'waiting' && status !== 'queued'`——字面上抄的是
          LogViewer 那条判断，但日志和同步文件是完全不同的两件事，抄错了：那条判断恰好把
          "已经有数据的 queued"藏起来、把"大概率还没数据的 leased/syncing"露出来，方向
          整个反了。这里必须自己按 reserve 真正发生的时间点判断，不能照抄日志的条件。 */}
      {snapshot.status !== 'waiting' && snapshot.status !== 'leased' && snapshot.status !== 'syncing' && <SyncFilesSection jobId={jobId} />}

      {/* 调度决策（2026-08-28 可观测性）：数据在 snapshot 里（分配时落库），不需要懒加载，
          折叠只是视觉收敛。跟 SyncFilesSection 的显隐条件不同：allocationStats 在分配那一刻
          就有（waiting 也可能有排队信息），但从 waiting 起显示"尚未分配"意义不大，跟随
          "非 waiting"显示即可。 */}
      {snapshot.status !== 'waiting' && <AllocationSection snapshot={snapshot} />}

      {/* 客户端信息（迁移 0032，2026-09-16）：提交方那台机器是什么环境——client 版本、平台、
          系统版本、本地代码干不干净、谁发起的、声明的哪条网络。**放在调度之后、产物拉取之前**：
          它与 AllocationSection 同属"这次构建的上下文"（一个讲派给谁、一个讲谁提交的、
          从什么环境提交的），而下面几块是 job 跑起来之后的产物/日志。
          ⚠️ **不按 job 状态隐藏**（照抄下面 ArtifactPullSection/ClientReportsSection 的理由）：
          这些字段在**提交那一刻**就落库了，waiting 时也有值；而"构建根本没跑起来"恰恰是最
          需要看客户端环境的场景，按状态过滤等于把它藏掉。
          默认收起（跟 SyncFilesSection 一致，与 AllocationSection 的 defaultOpen 相反——
          两者场景不同，见组件文件头那段）。 */}
      <ClientInfoSection snapshot={snapshot} />

      {/* 产物拉取（design/20 §8.1）：终态之后 0..N 次的客户端诊断观测，独立于 job 生命周期。
          跟 ClientReportsSection 同一个理由**不按 job 状态隐藏**——拉取恰恰发生在终态之后，
          按状态过滤会把它藏掉。 */}
      <ArtifactPullSection jobId={jobId} />

      {/* 客户端日志（2026-08-27）：跟上面的 LogViewer 是两份不同来源的日志——那份来自
          runner（构建本身），这份来自开发机（同步/拉产物/差量）。**任何状态下都渲染**，
          不像 LogViewer/SyncFilesSection 那样按 job 状态藏起来：客户端最可能上传日志的时刻
          恰恰是 job 根本没跑起来（甚至没有 job）的时候，按状态过滤等于在最需要它的场景把它
          藏掉。 */}
      <ClientReportsSection jobId={jobId} />

      <section className="rounded-lg border border-zinc-200 bg-white" aria-labelledby="artifact-title">
        <div className="border-b border-zinc-200 px-5 py-4">
          <h2 id="artifact-title" className="font-medium"><Localized zh="产物" en="Artifacts" /></h2>
          <p className="mt-1 text-xs text-zinc-500"><Localized zh="管理页面只显示产物元信息；下载由 CLI 完成。" en="The management page shows artifact metadata only; downloads are handled by the CLI." /></p>
        </div>
        <div className="px-5 py-5">
          {snapshot.artifacts.length === 0 ? (
            <p className="text-sm text-zinc-400">
              {isTerminal(snapshot.status) ? '这次构建没有产物' : '构建完成后可用'}
            </p>
          ) : (
            <div className="space-y-3">
              {snapshot.artifacts.map((a) => (
                <div key={a.index} className="flex items-center justify-between gap-6">
                  <div>
                    <p className="font-mono text-sm font-medium text-zinc-800">{a.name}</p>
                    <p className="mt-1 text-sm text-zinc-500">
                      {formatBytes(a.size)}
                      <span className="mx-1.5 text-zinc-300">·</span>
                      sha256{' '}
                      <button
                        className="rounded bg-zinc-100 px-1.5 py-0.5 font-mono text-xs text-zinc-700 hover:bg-zinc-200"
                        onClick={() => {
                          copyToClipboard(a.sha256)
                          setCopiedHash(a.index)
                          setTimeout(() => setCopiedHash((v) => (v === a.index ? null : v)), 1500)
                        }}
                        title={locale === 'en-US' ? 'Click to copy the full sha256' : '点击复制完整 sha256'}
                      >
                        {copiedHash === a.index ? (locale === 'en-US' ? 'Copied' : '已复制') : truncateHash(a.sha256)}
                      </button>
                    </p>
                  </div>
                </div>
              ))}
              <div className="mt-5 flex items-center justify-between rounded-md border border-zinc-200 bg-zinc-50 px-4 py-3">
                <div>
                  <p className="text-xs font-medium text-zinc-500"><Localized zh="通过 CLI 拉取产物" en="Pull artifact through the CLI" /></p>
                  <code className="mt-1 block font-mono text-sm text-zinc-800">forge pull {snapshot.jobId}</code>
                </div>
                <Button
                  variant="outline"
                  size="sm"
                  onClick={() => copyToClipboard(`forge pull ${snapshot.jobId}`)}
                >
                  <Copy className="size-3.5" aria-hidden="true" />
                  复制命令
                </Button>
              </div>
            </div>
          )}
        </div>
      </section>

      {snapshot.error && (
        <section className="rounded-lg border border-red-200 bg-red-50 px-5 py-4">
          <p className="text-sm font-medium text-red-800">{locale === 'en-US' ? 'Error' : '错误'}{snapshot.errorCode ? ` (${snapshot.errorCode})` : ''}</p>
          <p className="mt-1 text-sm text-red-700">{snapshot.error}</p>
        </section>
      )}

    </div>
  )
}
