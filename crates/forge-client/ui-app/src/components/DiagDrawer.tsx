import { useCallback, useEffect, useMemo, useRef, useState, type ReactNode } from 'react'
import { Activity, CloudUpload, Copy, X } from 'lucide-react'
import { Button } from '@/components/ui/button'
import { useCopy } from '@/components/useCopy'
import type { I18nKey } from '@/i18n'
import { useI18n } from '@/i18n-react'
import {
  fetchReportPreview,
  fetchReportTask,
  postCancelReport,
  postReport,
  postSelftest,
} from '@/lib/api'
import {
  diagnosisViewFromEnvelope,
  parseDiagnosisEnvelope,
  requestFailedView,
  unrecognizedView,
  type DiagnosisView,
  type Tone as NetTone,
} from '@/lib/network-check'
import {
  FAILURE_COPY,
  PRECHECK_FAILURE_COPY,
  failureKindOf,
  formatReportBytes,
  isTerminalPhase,
  parseReportPreview,
  parseReportTaskState,
  precheckFailureFrom,
  type PrecheckFailure,
  type ReportPreview,
  type ReportScopeKind,
  type ReportTaskState,
} from '@/lib/report'
import { parseSelftestReport, rowLabelText, selftestCopyText, type SelftestRow, type SelftestTone } from '@/lib/selftest'
import { RemoteHelpPanel } from './RemoteHelpPanel'

/**
 * 「排障」抽屉（设计稿 §11，2026-09-15）。
 *
 * ## 两块**互不依赖**的能力，同一个入口
 * - **上报诊断报告**：把本机日志打包上传，成功后给一个编号供复制；
 * - **本机自检**：只在本机读一遍，什么都不上传。
 *
 * 二者不做先后引导，也不把自检结果塞进上报按钮的前置条件（设计稿 §11 开头那句）。
 *
 * ## 入口三处、同一个抽屉
 * 顶栏「排障」（当前选中 job，可能没有）、详情 `⋯` 菜单（该 job）、失败卡按钮（该 job）。
 * 前两处传进来的 `jobId` 决定了上报的**预选范围**与自检要读哪个工程。
 *
 * ## Esc 与层级
 * 与 `RawEventsOverlay` 同一套（capture 阶段 + 对话框优先 + stopImmediatePropagation）：
 * 外壳的 Esc 链在冒泡阶段，capture 阶段**结构上**早于它，不依赖监听器注册顺序。
 *
 * ## 🔴 这一屏最容易做错的两件事
 * ① **失败不能压成一句话**：五种分型的下一步动作完全不同，各自有标题/说明/下一步
 *    （`lib/report.ts` 的 `FAILURE_COPY`）；
 * ② **"没做"不能渲染成"坏了"**：自检里 `proxy 未实现` 是 `muted` 不是 `warn`
 *    （`lib/selftest.ts` 的文件头写了这条判据）。
 */
export function DiagDrawer({
  open,
  variant = 'drawer',
  jobId,
  hostname,
  version,
  cwd,
  onClose,
  toast,
}: {
  open: boolean
  /**
   * `drawer` = 桌面：右侧 600px 抽屉（覆盖层 + Esc + 锁页面滚动）；
   * `page`   = 移动端：**独立整页**（设计稿 §11.1）——同一份内容，但没有覆盖层、不注册 Esc
   *            （返回键由移动外壳的顶栏负责），宽度交给外壳的单列布局。
   *
   * ⚠️ 两种形态共用**同一份卡片 markup**，不是在移动端另写一套：两套的话，"失败分型的文案"
   * 或"自检行的形状"迟早只改一处（§67）。
   */
  variant?: 'drawer' | 'page'
  /** 预选的那条构建（可能为 `null`——顶栏入口在没有选中任何构建时点开）。 */
  jobId: string | null
  /** `/api/health` 的主机名（best-effort，拿不到就是 `null`）。 */
  hostname: string | null
  version: string | null
  /** 预选那条构建的工作目录（自检要读的工程）。 */
  cwd: string | null
  onClose: () => void
  toast: (t: string, k?: 'info' | 'error') => void
}) {
  const { t, raw, locale } = useI18n()
  const { flash, copy } = useCopy()

  /* ── 上报：范围 + 预检 + 任务状态 ────────────────────────────────────────── */
  // 预选范围：有 jobId 就是"挂在这条构建上"，没有就是"整机"。
  // ⚠️ 它**只在打开那一刻跟着 jobId 走**，之后是用户自己的选择——把用户刚选的档位在每次
  // 渲染时重置回预选值，会让"点整机、输错、再点回来"变成bug（切换是显式动作，不是派生状态）。
  const [scope, setScope] = useState<ReportScopeKind>(jobId ? 'job' : 'machine')
  const [preview, setPreview] = useState<ReportPreview | null>(null)
  /**
   * 预检失败（`GET /api/report/preview`）。
   *
   * 🔴 **它是一个分型，不是一句话**（2026-09-15 真机验收抓到的缺陷）：这里原来存的是
   * `string`，而取值的来源是 `getJsonOrThrow` 抛出的 `new Error(响应体原文)` ⇒ 预检一失败，
   * 整个失败响应体（`{"ok":false,"errorCode":…}`）就被当人话摆进红框。现在存的是
   * `{kind, detail}`：分型决定标题/说明/下一步，`detail` 只放服务端原话。
   */
  const [precheckFailure, setPrecheckFailure] = useState<PrecheckFailure | null>(null)
  const [taskId, setTaskId] = useState<string | null>(null)
  const [task, setTask] = useState<ReportTaskState | null>(null)
  const [starting, setStarting] = useState(false)
  /** 启动上报那一步的失败——与预检**同一套分型与同一张卡**（同一族成因，只是时机差几秒）。 */
  const [startFailure, setStartFailure] = useState<PrecheckFailure | null>(null)

  /* ── 自检 ────────────────────────────────────────────────────────────────── */
  const [selftestPhase, setSelftestPhase] = useState<'idle' | 'running' | 'done' | 'error'>('idle')
  const [selftest, setSelftest] = useState<ReturnType<typeof parseSelftestReport>>(null)
  const [selftestError, setSelftestError] = useState<string | null>(null)

  // 打开时复位：上一次的 reportId / 自检结果属于上一次那个 job，留着会让人以为它们是当前的。
  // ⚠️ 复位的是**结果**，不是用户选的档位——范围在打开那一刻按预选值重置（见下）。
  const openedRef = useRef(false)
  useEffect(() => {
    if (!open) {
      openedRef.current = false
      return
    }
    if (openedRef.current) return
    openedRef.current = true
    setScope(jobId ? 'job' : 'machine')
    setPreview(null)
    setPrecheckFailure(null)
    setTaskId(null)
    setTask(null)
    setStartFailure(null)
    setStarting(false)
    setSelftestPhase('idle')
    setSelftest(null)
    setSelftestError(null)
  }, [open, jobId])

  // Esc 返回（capture 阶段，对话框优先）——理由与 `RawEventsOverlay` 逐字同源，见那边的注释。
  // ⚠️ **只对 drawer 形态生效**：移动端那个整页由顶栏的返回键退出，页内再抢一次 Esc 会把
  // "返回上一页"变成"关掉抽屉"（在手势返回的浏览器里两者可能同时发生）。
  useEffect(() => {
    if (!open || variant !== 'drawer') return
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== 'Escape') return
      if (document.querySelector('#ui-modal')) return
      e.stopImmediatePropagation()
      onClose()
    }
    window.addEventListener('keydown', onKey, true)
    return () => window.removeEventListener('keydown', onKey, true)
  }, [open, variant, onClose])

  // 打开期间锁页面滚动（与日志全屏 / 覆盖层同款）。
  useEffect(() => {
    if (!open || variant !== 'drawer') return
    const prev = document.body.style.overflow
    document.body.style.overflow = 'hidden'
    return () => {
      document.body.style.overflow = prev
    }
  }, [open, variant])

  // 预检：范围或 jobId 变了就重拉。**不依赖 jobId 存在与否去猜**——服务端才是范围的权威
  // （它决定读哪个日志、有没有 token），这里只把它的答案摊出来。
  useEffect(() => {
    if (!open) return
    let cancelled = false
    setPreview(null)
    setPrecheckFailure(null)
    const wanted = scope === 'job' ? jobId : null
    if (scope === 'job' && !wanted) {
      // 没有 jobId 就选不了"挂在这条构建上"（按钮本来就禁用），这里不给一次注定失败的请求。
      return
    }
    fetchReportPreview(wanted)
      .then((r) => {
        if (cancelled) return
        if (!r.ok) {
          // 🔴 **失败按服务端给的稳定码分档**（`PRECHECK_FAILURE_COPY`）——不猜 HTTP 状态码
          // （哪天有别的 409 就会静默说错），也不匹配它那句中文（那是把文案当协议用）。
          // 认不出的码走 `other`：标题/说明仍然是人话，服务端原话附在下面。
          setPrecheckFailure(precheckFailureFrom(r))
          return
        }
        const parsed = parseReportPreview(r.data)
        if (parsed) setPreview(parsed)
        // 成功体却认不出形状（前后端版本对不上）：走同一张卡的 `other` 档，
        // **至少不要把这坨 JSON 当人话直接摆在红框里**。
        else setPrecheckFailure({ kind: 'other', detail: raw(JSON.stringify(r.data)) })
      })
      .catch((e) => {
        // 请求本身没送到（daemon 退出了之类）：成因不在服务端给的码表里 ⇒ `other`，
        // 把浏览器报的原话带上（排查者手上只剩这一句）。
        if (!cancelled) setPrecheckFailure({ kind: 'other', detail: String((e as Error)?.message ?? e) })
      })
    return () => {
      cancelled = true
    }
  }, [open, scope, jobId, raw])

  // 轮询任务（只在有 taskId 且没到终态时跑）。250ms 是在"进度条看起来连续"与"不打爆 daemon"
  // 之间的取中——它只在几十秒的上传窗口里活着。
  useEffect(() => {
    if (!taskId) return
    if (task && isTerminalPhase(task.phase)) return
    let cancelled = false
    const timer = window.setInterval(() => {
      fetchReportTask(taskId)
        .then((data) => {
          if (cancelled) return
          const parsed = parseReportTaskState(data)
          if (parsed) setTask(parsed)
        })
        .catch(() => {
          // 单次轮询失败不结束任务（服务端可能正忙）；下一拍会重试。**不要在这里把状态改成失败**
          // ——那会把一次网络抖动说成"上传失败"，而它可能还在传。
        })
    }, 250)
    return () => {
      cancelled = true
      window.clearInterval(timer)
    }
  }, [taskId, task])

  const startReport = useCallback(async () => {
    if (starting) return
    setStarting(true)
    setStartFailure(null)
    try {
      const r = await postReport(scope === 'job' ? jobId : null)
      if (!r.ok) {
        // 与预检同一套分型：这一步的失败同样是"还没开始打包"，成因（没日志 / 没 token /
        // 服务端内部错）与预检那几档重合，**不该显示成"上传失败"**——那时一个字节都没发。
        setStartFailure(precheckFailureFrom(r))
        return
      }
      const id = typeof r.data.taskId === 'string' ? r.data.taskId : ''
      if (!id) {
        // 成功了却没有 taskId（契约被破坏）：没有"服务端原话"可用，把响应体原样交出去。
        setStartFailure({ kind: 'other', detail: raw(JSON.stringify(r.data)) })
        return
      }
      setTask(null)
      setTaskId(id)
    } catch (e) {
      setStartFailure({ kind: 'other', detail: String((e as Error)?.message ?? e) })
    } finally {
      setStarting(false)
    }
  }, [starting, scope, jobId, raw])

  const cancelReport = useCallback(async () => {
    if (!taskId) return
    try {
      const r = await postCancelReport(taskId)
      const data = r.ok ? parseReportTaskState(r.data) : null
      if (data) setTask(data)
      toast(t('已取消上传，本地日志没有改动'), r.ok ? 'info' : 'error')
    } catch (e) {
      toast(`${t('取消上传')}：${String((e as Error)?.message ?? e)}`, 'error')
    }
  }, [taskId, toast, t])

  const runSelftest = useCallback(async () => {
    setSelftestPhase('running')
    setSelftestError(null)
    try {
      const r = await postSelftest(jobId)
      if (!r.ok) {
        setSelftestPhase('error')
        setSelftestError(r.stderr ?? r.error)
        return
      }
      const parsed = parseSelftestReport(r.data)
      if (!parsed) {
        setSelftestPhase('error')
        setSelftestError(raw(JSON.stringify(r.data)))
        return
      }
      setSelftest(parsed)
      setSelftestPhase('done')
    } catch (e) {
      setSelftestPhase('error')
      setSelftestError(String((e as Error)?.message ?? e))
    }
  }, [jobId, raw])

  // 自检里网络那一行：**与其余行同一套解析**（`lib/network-check.ts` 的八档）——
  // 认不出形状时照原样显示（`unrecognizedView`），不当成"没有结论"。
  const networkView: DiagnosisView = useMemo(() => {
    if (!selftest) return requestFailedView('')
    const envelope = parseDiagnosisEnvelope(selftest.network)
    if (envelope) return diagnosisViewFromEnvelope(envelope)
    return unrecognizedView(selftest.network)
  }, [selftest])

  const copyAll = useCallback(() => {
    if (!selftest) return
    void copy(
      selftestCopyText(selftest, networkView, { jobId, cwd, hostname, version }, t, locale),
      { flash: '已复制自检结果', ok: t('已复制自检结果'), fail: t('复制失败') },
      toast,
    )
  }, [selftest, networkView, jobId, cwd, hostname, version, copy, t, locale, toast])

  if (!open) return null

  const phase = task?.phase ?? null
  const uploading = phase === 'packing' || phase === 'uploading'
  /**
   * 🔴 门禁认**服务端给的 `blockedReason`**，不是自己从 `hasToken` 推。
   *
   * 两者今天同源（`hasToken=false` ⇔ `blockedReason="no-token"`，后端 `probe_token` 一次探测
   * 出两个字段），所以拿哪个当判据，此刻的界面完全一样——**而这是最危险的一种一致**：
   * 哪天后端加了第二种阻断（比如"这次选中的构建没有日志文件"），`hasToken` 仍是 `true`，
   * 按钮照旧可点、点了才失败，而 `blockedReason` 已经把原因说出来了却没人看。
   * 判据：**界面上的"能不能按"应当由服务端说出的原因决定，不由界面自己推**。
   */
  const blocked = preview?.blockedReason ?? null
  const canUpload = !uploading && !starting && blocked == null && preview != null && !(scope === 'job' && !jobId)
  /** 进度条画不出百分比（还不知道总量）——打包阶段与服务端尚未报出 `totalBytes` 都是这一档。 */
  const indeterminate = phase === 'packing' || !task?.totalBytes

  return (
    <DiagShell variant={variant} onClose={onClose}>
          <section id="diag-card-report" className="overflow-hidden rounded-xl bg-card ring-1 ring-foreground/10">
            <div className="flex items-center gap-2 border-b border-border px-3.5 py-2.5">
              <CloudUpload className="size-4" />
              <b className="text-[13px]">{t('上报诊断报告')}</b>
              <code className="ml-auto font-mono text-[11px] text-muted-foreground">forge report</code>
            </div>
            <div className="flex flex-col gap-2.5 px-3.5 py-3 text-xs">
              <div className="flex flex-col gap-1.5">
                <span className="text-muted-foreground">{t('报告挂在哪里')}</span>
                <div className="flex flex-wrap gap-1.5">
                  <ScopeOption
                    id="diag-scope-job"
                    label={t('挂在这条构建上')}
                    meta={jobId ?? t('（未关联构建）')}
                    active={scope === 'job'}
                    disabled={!jobId}
                    onPick={() => setScope('job')}
                  />
                  <ScopeOption
                    id="diag-scope-machine"
                    label={t('不挂构建（整机）')}
                    meta={t('只能靠编号找回')}
                    active={scope === 'machine'}
                    onPick={() => setScope('machine')}
                  />
                </div>
              </div>

              {/* 🔴 预检失败**也是一张结构化的卡**（标题 + 码 chip + 说明 + 下一步 + 服务端原话），
                  不是一句红字。原先这里是 `{previewError}` —— 而它的值就是失败响应体的原文，
                  于是界面上摊着一段 `{"ok":false,"errorCode":…}`（2026-09-15 真机验收）。
                  ⚠️ id 保持 `#diag-preview-error` 不变：它是稳定的锚点，换名字只会让验收脚本
                  的"查不到元素"跟"元素没渲染"同形。 */}
              {precheckFailure ? (
                <FailureCard
                  id="diag-preview-error"
                  copy_={PRECHECK_FAILURE_COPY[precheckFailure.kind]}
                  detail={precheckFailure.detail}
                  detailId="diag-preview-detail"
                />
              ) : null}

              {preview ? (
                <div className="rounded-lg bg-muted px-2.5 py-2 leading-relaxed">
                  <div className="text-muted-foreground">
                    {t('这次会打包 · 预估')}{' '}
                    <b className="font-mono text-foreground">{formatReportBytes(preview.bytes)}</b>
                    {preview.limitBytes ? (
                      <span className="ml-1 font-mono">
                        （{t('上限')} {formatReportBytes(preview.limitBytes)}）
                      </span>
                    ) : null}
                  </div>
                  <div className="mt-1 grid gap-0.5 font-mono text-[11px]" id="diag-preview-files">
                    {preview.files.map((f) => (
                      <span key={f.name}>
                        {f.name}
                        <span className="font-sans text-muted-foreground"> · {f.note}</span>
                      </span>
                    ))}
                  </div>
                  <div className="mt-1.5 text-[11px] text-muted-foreground">
                    {t('内部排障工具，内容不脱敏：本地路径、工程配置原样上传。')}
                  </div>
                </div>
              ) : null}

              {preview && blocked ? (
                <div className="rounded-lg border border-warn-bd bg-warn-bg px-2.5 py-2 leading-relaxed text-warn" id="diag-no-token">
                  {blocked === 'no-token' ? (
                    <>
                      {t('当前工程没有配置 project token —— 上传接口要拿它鉴权，所以上报用不了。')}
                      <span className="block text-foreground">{t('让维护者下发 token 写进工程配置后重试；自检不受影响，可以先跑自检。')}</span>
                    </>
                  ) : (
                    /* 没见过的阻断原因：**原样显示服务端的码**，不套 `no-token` 的文案
                       ——那会让人去要一个自己已经有的 token（`lib/report.ts` 的 `unknown`
                       档同一条规则）。 */
                    <>
                      {t('上报被阻断：')}
                      <code className="font-mono">{blocked}</code>
                    </>
                  )}
                </div>
              ) : null}

              {/* idle：主按钮。上传中 / 成功 / 失败各有各的一块，**互斥**（同一时刻只有一个状态）。 */}
              {!uploading && !task && !startFailure ? (
                <div className="flex items-center gap-2.5">
                  <Button
                    type="button"
                    id="diag-upload"
                    disabled={!canUpload}
                    onClick={() => void startReport()}
                    className="h-8 rounded-lg px-3 text-[13px] font-medium"
                  >
                    {starting ? t('发起中…') : t('打包并上传')}
                  </Button>
                  <span className="text-muted-foreground">{t('上传中可以取消；页面其它地方照常用。')}</span>
                </div>
              ) : null}

              {uploading ? (
                <div className="rounded-lg border border-border px-2.5 py-2.5" id="diag-uploading">
                  <div className="flex items-center gap-2">
                    <span className="size-3 shrink-0 animate-spin rounded-full border-2 border-border border-t-primary" />
                    <b className="font-medium">{phase === 'packing' ? t('正在打包本机日志…') : t('正在上传到 manager…')}</b>
                    <span className="ml-auto font-mono text-[11px] tabular-nums text-muted-foreground">
                      {/* 已传字节：打包阶段还不知道总量 ⇒ **只写"打包中"，不写 0 / 0**（那是假数字）。 */}
                      {phase === 'uploading' && task?.totalBytes
                        ? `${formatReportBytes(task.sentBytes)} / ${formatReportBytes(task.totalBytes)}`
                        : ''}
                    </span>
                  </div>
                  <div className="mt-2 h-1.5 overflow-hidden rounded-full bg-border">
                    {/* 🔴 条形的两种形态：**知道总量才画宽度**。打包阶段、以及 `totalBytes === 0`
                        （服务端还没算出要发多少）都走"不确定"态——一条真正 0% 的进度条会被读成
                        "卡住了"，而它与"刚开始"在像素上完全一样（`lib/report.ts` 那条注释）。 */}
                    <div
                      id="diag-progress"
                      className={`h-full rounded-full bg-primary transition-[width] duration-200 ${indeterminate ? 'w-full animate-pulse' : ''}`}
                      style={indeterminate ? undefined : { width: `${percent(task)}%` }}
                    />
                  </div>
                  <div className="mt-2 flex items-center gap-2">
                    <span className="text-[11px] text-muted-foreground">{t('中途取消不会动本地日志。')}</span>
                    <Button
                      type="button"
                      id="diag-cancel-upload"
                      variant="outline"
                      onClick={() => void cancelReport()}
                      className="ml-auto h-6.5 rounded-md px-2 text-[11px]"
                    >
                      {t('取消上传')}
                    </Button>
                  </div>
                </div>
              ) : null}

              {phase === 'done' && task?.reportId ? (
                <div className="rounded-[10px] border border-ok/40 bg-ok/8 px-3 py-3" id="diag-upload-done">
                  <div className="flex items-center gap-1.5 font-semibold text-ok">
                    ✓ {t('已上传')}
                    <span className="text-[11px] font-normal text-muted-foreground">
                      · {formatReportBytes(task.bytes)}
                      {task.truncated ? ` · ${t('日志过大，已截断前面的内容')}` : ''}
                      {task.inProgress ? ` · ${t('这是一次仍在进行中的构建的快照')}` : ''}
                    </span>
                  </div>
                  <div className="mt-2 flex flex-wrap items-center gap-2">
                    <code
                      id="diag-report-id"
                      className="min-w-[160px] flex-1 overflow-hidden rounded-lg border border-border bg-background px-2.5 py-2 font-mono text-[17px] font-semibold tracking-[.04em] select-all text-ellipsis"
                    >
                      {task.reportId}
                    </code>
                    <Button
                      type="button"
                      id="diag-copy-report-id"
                      onClick={() =>
                        void copy(task.reportId as string, { flash: '已复制编号', ok: t('已复制编号'), fail: t('复制失败') }, toast)
                      }
                      className="h-9 rounded-lg px-3 text-[13px] font-medium"
                    >
                      <Copy className="size-3.5" />
                      {flash === '已复制编号' ? t('已复制编号') : t('复制编号')}
                    </Button>
                  </div>
                  <div className="mt-2 text-xs leading-relaxed">
                    {t('把这个编号发给排查问题的人，对方用')}{' '}
                    <code className="rounded bg-secondary px-1 py-px font-mono">{task.viewCommand ?? ''}</code> {t('打开')}
                  </div>
                  {task.orphan ? (
                    <div className="mt-2 rounded-lg border border-warn-bd bg-warn-bg px-2.5 py-2 text-[11px] leading-relaxed text-warn">
                      {t('这份报告没有挂在任何 jobId 上 —— 编号是唯一能找回它的钥匙，别关掉页面前先复制走。')}
                    </div>
                  ) : null}
                  <div className="mt-2 flex flex-wrap gap-2">
                    <Button
                      type="button"
                      id="diag-copy-view-command"
                      variant="outline"
                      onClick={() =>
                        void copy(task.viewCommand ?? '', { flash: '已复制查看命令', ok: t('已复制查看命令'), fail: t('复制失败') }, toast)
                      }
                      className="h-6.5 rounded-md px-2 text-[11px]"
                    >
                      {flash === '已复制查看命令' ? t('已复制查看命令') : t('复制查看命令')}
                    </Button>
                    <Button
                      type="button"
                      id="diag-again"
                      variant="outline"
                      onClick={() => {
                        setTask(null)
                        setTaskId(null)
                      }}
                      className="h-6.5 rounded-md px-2 text-[11px]"
                    >
                      {t('再上报一份')}
                    </Button>
                  </div>
                </div>
              ) : null}

              {phase === 'canceled' ? (
                <div className="rounded-lg border border-border px-2.5 py-2 text-muted-foreground" id="diag-upload-canceled">
                  {t('已取消上传，本地日志没有改动')}
                </div>
              ) : null}

              {phase === 'failed' && task ? <ReportFailureBox task={task} toast={toast} onRetry={() => void startReport()} /> : null}

              {startFailure ? (
                /* 与预检同一张卡（同族成因，只是时机差几秒）。标题不再写死"上传失败"——
                   走到这里时**一个字节都还没发出去**，说"上传失败"会把用户引去查网络。 */
                <FailureCard
                  id="diag-start-error"
                  copy_={PRECHECK_FAILURE_COPY[startFailure.kind]}
                  detail={startFailure.detail}
                  detailId="diag-start-detail"
                >
                  <div className="mt-2 flex flex-wrap gap-2">
                    <Button
                      type="button"
                      id="diag-start-retry"
                      variant="outline"
                      onClick={() => void startReport()}
                      className="h-7 rounded-md px-2.5 text-xs"
                    >
                      {t('重试上传')}
                    </Button>
                  </div>
                </FailureCard>
              ) : null}
            </div>
          </section>

          {/* ── 二、本机自检 ─────────────────────────────────────────────── */}
          <section id="diag-card-selftest" className="overflow-hidden rounded-xl bg-card ring-1 ring-foreground/10">
            <div className="flex flex-wrap items-center gap-2 border-b border-border px-3.5 py-2.5">
              <Activity className="size-4" />
              <b className="text-[13px]">{t('本机自检')}</b>
              <span className="text-[11px] text-muted-foreground">{t('只读本机 · 不上传任何内容')}</span>
              <code className="ml-auto font-mono text-[11px] text-muted-foreground">forge status</code>
            </div>
            <div className="flex flex-col gap-2.5 px-3.5 py-3 text-xs">
              {selftestPhase === 'idle' ? (
                <div className="flex items-center gap-2.5">
                  <Button
                    type="button"
                    id="diag-run-selftest"
                    variant="outline"
                    onClick={() => void runSelftest()}
                    className="h-8 rounded-lg px-3 text-[13px] font-medium"
                  >
                    {t('运行自检')}
                  </Button>
                  <span className="leading-relaxed text-muted-foreground">
                    {t('几秒钟跑完，结果全部摊开显示在这里，可以一键复制成纯文本。')}
                  </span>
                </div>
              ) : null}

              {selftestPhase === 'running' ? (
                <div id="diag-selftest-running">
                  <div className="flex items-center gap-2 text-muted-foreground">
                    <span className="size-3 animate-spin rounded-full border-2 border-border border-t-primary" />
                    {t('正在检查本机…')}（{t('通常 1–3 秒')}）
                  </div>
                  <div className="mt-1.5 grid gap-1.5">
                    {[1, 2, 3, 4, 5].map((k) => (
                      <div key={k} className="h-6.5 animate-pulse rounded-md bg-muted" />
                    ))}
                  </div>
                </div>
              ) : null}

              {selftestPhase === 'error' ? (
                <div className="rounded-lg border border-err-bd bg-err-bg px-2.5 py-2 leading-relaxed" id="diag-selftest-error">
                  <b className="text-destructive">✕ {t('这项诊断没能完成')}</b>
                  <div className="mt-1 font-mono text-[11px] break-all text-destructive">{selftestError}</div>
                  <Button
                    type="button"
                    id="diag-selftest-retry"
                    variant="outline"
                    onClick={() => void runSelftest()}
                    className="mt-2 h-7 rounded-md px-2.5 text-xs"
                  >
                    {t('重新运行')}
                  </Button>
                </div>
              ) : null}

              {selftestPhase === 'done' && selftest ? (
                <div id="diag-selftest-done" className="flex flex-col gap-2.5">
                  <div className="overflow-hidden rounded-lg border border-border">
                    {selftest.rows.map((row) => (
                      <SelfRow key={row.key} row={row} label={rowLabelText(row, t)} />
                    ))}
                    <NetworkRow view={networkView} label={t('网络连通性')} />
                  </div>
                  <div className="flex flex-wrap items-center gap-2">
                    <Button
                      type="button"
                      id="diag-copy-selftest"
                      onClick={copyAll}
                      className="h-7.5 rounded-lg px-2.5 text-[12.5px] font-medium"
                    >
                      <Copy className="size-3.5" />
                      {t('复制全部结果')}
                    </Button>
                    <Button
                      type="button"
                      id="diag-rerun-selftest"
                      variant="outline"
                      onClick={() => void runSelftest()}
                      className="h-7.5 rounded-lg px-2.5 text-[12.5px]"
                    >
                      {t('重新运行')}
                    </Button>
                    <span className="ml-auto font-mono text-[11px] tabular-nums text-muted-foreground">
                      {stamp(selftest.ranAt, locale)} {t('跑完 · 纯文本，直接贴给别人')}
                    </span>
                  </div>
                </div>
              ) : null}
            </div>
          </section>

          {/* ── 三、远程求助（docs/design/36 §9.4） ──────────────────────── */}
          {/*
            🔴 **它和上面两张卡互不依赖**（同 §11 开头那句）：不自检也能发起求助，
            求助着也能上报。所以它**不接进**上面那条 `blockedReason` 的推理链——
            那条链说的是"能不能打包上传"，与求助会话没有任何关系。

            ⚠️ 它自己管自己的取数（`GET /api/debug-sessions/current` + SSE），不从这里传
            `cwds` 进来：移动端那套 `useMobileModel` 没有这份派生数据，而"两个外壳各传一份"
            迟早只改一处。面板内那条 `fetchJobs()` 与外壳用的是同一个端点，不产生第二个真相源。
          */}
          <RemoteHelpPanel open={open} defaultCwd={cwd} toast={toast} />

          <div className="text-[11px] leading-relaxed text-muted-foreground">
            {t('自检只看本机，看不到 runner 和 manager 上发生了什么；那部分要靠上报后让排查者按编号取报告。两者没有先后依赖，也可以只做其中一件。')}
          </div>
    </DiagShell>
  )
}

/**
 * 抽屉 / 整页的**外壳**（同一个 `children`，两种版式）。
 *
 * 拆出来的唯一理由是让"桌面抽屉"与"移动整页"共用同一份卡片体：两套写的话，
 * 失败分型的文案或自检行的形状迟早只改一处，而两处各自看都正常（§67）。
 */
function DiagShell({
  variant,
  onClose,
  children,
}: {
  variant: 'drawer' | 'page'
  onClose: () => void
  children: ReactNode
}) {
  const { t } = useI18n()
  if (variant === 'page') {
    // 移动端整页：没有覆盖层、没有固定宽度（宽度交给外壳的单列布局）、不锁页面滚动
    //（滚动的是外壳那个 `#m-body`）。顶上那份标题与返回键由移动顶栏提供，这里不重复。
    return (
      <div id="diag-page" className="flex flex-col gap-3.5">
        {children}
      </div>
    )
  }
  return (
    <div id="diag-drawer-root">
      <div
        id="diag-overlay"
        onClick={onClose}
        style={{ position: 'fixed', inset: 0, zIndex: 55, background: 'rgb(0 0 0 / .45)' }}
      />
      <aside
        id="diag-drawer"
        className="bg-muted text-foreground"
        style={{
          position: 'fixed',
          top: 0,
          right: 0,
          bottom: 0,
          zIndex: 56,
          width: 600,
          maxWidth: '100%',
          overflow: 'auto',
          boxShadow: '0 20px 60px rgb(0 0 0 / .35)',
        }}
      >
        <div className="sticky top-0 z-[2] flex items-start gap-3 border-b border-border bg-background px-4 py-3">
          <div className="min-w-0 flex-1">
            <div className="text-sm font-semibold tracking-[-0.01em]">{t('排障')}</div>
            <div className="mt-0.5 text-xs leading-relaxed text-muted-foreground">
              {t('上报会把本机日志打包上传、给你一个编号；自检只在本机跑、什么都不上传。两件事各用各的，不用先后。')}
            </div>
          </div>
          <button
            type="button"
            id="diag-close"
            onClick={onClose}
            title={t('关闭（Esc）')}
            aria-label={t('关闭（Esc）')}
            className="grid size-[26px] shrink-0 cursor-pointer place-items-center rounded-lg border border-border bg-background"
          >
            <X className="size-3.5" />
          </button>
        </div>
        <div className="flex flex-col gap-3.5 px-4 py-3.5">{children}</div>
      </aside>
    </div>
  )
}

/** 一个范围选项（挂在这条构建上 / 不挂构建）。 */
function ScopeOption({
  id,
  label,
  meta,
  active,
  disabled,
  onPick,
}: {
  id: string
  label: string
  meta: string
  active: boolean
  disabled?: boolean
  onPick: () => void
}) {
  return (
    <button
      type="button"
      id={id}
      disabled={disabled}
      onClick={onPick}
      // 选中态进 `data-active`（约定 ③：颜色只是表现，断言的是语义）——否则验收只能去比 class 串。
      data-active={active ? 'true' : 'false'}
      className={[
        'flex min-w-[200px] flex-col items-start gap-0.5 rounded-lg border px-2.5 py-2 text-left',
        active ? 'border-ring bg-accent' : 'border-border',
        disabled ? 'cursor-not-allowed opacity-50' : 'cursor-pointer',
      ].join(' ')}
    >
      <b className="font-medium">{label}</b>
      <span className="font-mono text-[11px] text-muted-foreground">{meta}</span>
    </button>
  )
}

/**
 * 失败卡的**共用 markup**（上传失败 / 预检失败 / 启动失败三处同一份形态）。
 *
 * 结构固定四段：**标题 + 码 chip** / **说明** / **服务端原话** / **下一步**；尾部的动作区由
 * 调用方给（上传失败给"重试上传 + 复制本地日志路径"，预检失败不给——那时主按钮本来就禁用，
 * 下一步写在文案里）。
 *
 * ⚠️ 码 chip **只在有稳定码时出现**：`code: null` 的那一档只贴服务端原话，不编一个"看起来
 * 像码"的东西（`lib/report.ts` 两张表同一条规则）。
 *
 * 🔴 **为什么抽出来**（§67）：三处的失败卡如果各写一份 markup，"码 chip 什么时候出现""原话
 * 贴不贴"这类决定就会各自漂移，而漂移出来的差异不会有任何东西报错。抽成一份之后，形态一致
 * 是**由构造保证**的，不靠三处记得同步改。
 */
function FailureCard({
  id,
  copy_,
  detail,
  detailId,
  children,
}: {
  id: string
  copy_: { title: I18nKey; code: string | null; desc: I18nKey; next: I18nKey }
  detail: string | null
  /** 「服务端原话」那一行自己的 id——验收要按它定位（不是按整张卡的文字）。 */
  detailId: string
  children?: ReactNode
}) {
  const { t } = useI18n()
  return (
    <div className="rounded-[10px] border border-err-bd bg-err-bg px-3 py-3" id={id}>
      <div className="flex flex-wrap items-center gap-2">
        <b className="text-destructive">✕ {t(copy_.title)}</b>
        {copy_.code ? (
          <span className="inline-flex h-4.5 items-center rounded-4xl border border-err-bd px-1.5 font-mono text-[11px]">
            {copy_.code}
          </span>
        ) : null}
      </div>
      <div className="mt-1 text-xs leading-relaxed">{t(copy_.desc)}</div>
      {/* 服务端原话**照原样**贴出来（含它自己的码与描述）——这是排查者唯一能拿到的一手现场。
          ⚠️ 它不翻译，也不替换成我们那句更友好的说明：那句说明是"给人看的"，这句是"给查的人用的"。 */}
      {detail ? (
        <div className="mt-1.5 font-mono text-[11px] break-all text-muted-foreground" id={detailId}>
          {detail}
        </div>
      ) : null}
      <div className="mt-1.5 text-xs leading-relaxed">
        <b>{t('下一步：')}</b>
        {t(copy_.next)}
      </div>
      {children}
    </div>
  )
}

/** 上传失败卡：**五种分型分开写**（哪一句都不许合并）。 */
function ReportFailureBox({
  task,
  toast,
  onRetry,
}: {
  task: ReportTaskState
  toast: (t: string, k?: 'info' | 'error') => void
  onRetry: () => void
}) {
  const { t } = useI18n()
  const { flash, copy } = useCopy()
  const kind = failureKindOf(task.code)
  const copy_ = FAILURE_COPY[kind]
  return (
    <FailureCard id="diag-upload-failed" copy_={copy_} detail={task.detail ?? null} detailId="diag-upload-failure-detail">
      {task.localPath ? (
        <>
          <div className="mt-2 rounded-lg bg-card px-2.5 py-2 text-[11px] leading-relaxed text-muted-foreground">
            {t('日志还在本机')} <code className="font-mono text-foreground">{task.localPath}</code>
            {t('—— 上传失败不会丢内容，重试的是同一份。')}
          </div>
          <div className="mt-2 flex flex-wrap gap-2">
            <Button type="button" id="diag-upload-retry" onClick={onRetry} className="h-7 rounded-md px-2.5 text-xs font-medium">
              {t('重试上传')}
            </Button>
            <Button
              type="button"
              id="diag-copy-log-path"
              variant="outline"
              onClick={() =>
                void copy(task.localPath as string, { flash: '已复制本地日志路径', ok: t('已复制本地日志路径'), fail: t('复制失败') }, toast)
              }
              className="h-7 rounded-md px-2.5 text-xs"
            >
              {flash === '已复制本地日志路径' ? t('已复制本地日志路径') : t('复制本地日志路径')}
            </Button>
          </div>
        </>
      ) : (
        /* 🔴 服务端这次**说不出**日志在哪（例如还没走到挑日志那一步就挂了）：那就
           **一个字节都别承诺**。原先这两个按钮是无条件渲染的，而它们复制的是
           `task.localPath ?? ''` —— 点下去"复制成功"、粘出来是空的，用户拿到一片空白
           却以为已经复制到了东西（§㊽：错了但什么都不响）。重试入口不跟着消失。 */
        <div className="mt-2 flex flex-wrap gap-2">
          <Button type="button" id="diag-upload-retry" onClick={onRetry} className="h-7 rounded-md px-2.5 text-xs font-medium">
            {t('重试上传')}
          </Button>
        </div>
      )}
    </FailureCard>
  )
}

/**
 * 自检的一行（`标签 / 值` 两列）。**不为任何一项写死渲染**——形状由服务端给。
 *
 * 行的两个钩子（与 `[data-m-row]` / `[data-raw-row]` 同一套稳定属性约定）：
 * `data-selftest-row="<key>"`（认行）与 `data-tone`（认它被判成了哪一档）。
 * ⚠️ 基调**只进 `data-tone`**，不靠 class 名去认：`muted` 与 `warn` 在文案上只差一个色，
 * 而"没做"被渲染成"坏了"正是这一块最容易做错的地方——验收要能用一条断言把它分开。
 */
function SelfRow({ row, label }: { row: SelftestRow; label: string }) {
  return (
    <div
      data-selftest-row={row.key}
      data-tone={row.tone}
      className="grid grid-cols-[112px_minmax(0,1fr)] items-baseline gap-2.5 border-b border-border px-2.5 py-1.5"
    >
      <span className="text-muted-foreground">{label}</span>
      <span className="flex min-w-0 items-baseline gap-1.5">
        <span className={`mt-1.5 size-1.5 shrink-0 rounded-full ${TONE_DOT[row.tone]}`} />
        <span className={`min-w-0 font-mono text-[11.5px] [overflow-wrap:anywhere] ${row.tone === 'warn' ? 'text-warn' : 'text-foreground'}`}>
          {row.value}
        </span>
      </span>
      {row.detail ? (
        <span className="col-start-2 text-[11px] leading-relaxed text-muted-foreground">{row.detail}</span>
      ) : null}
    </div>
  )
}

/** 网络连通性那一行：**单独排版**（结论 chip + 解释段落 + 目标串），底色随结论淡染。 */
function NetworkRow({ view, label }: { view: DiagnosisView; label: string }) {
  const { t } = useI18n()
  return (
    <div
      id="diag-network-row"
      className={`grid grid-cols-[112px_minmax(0,1fr)] items-baseline gap-2.5 px-2.5 py-2 ${NET_BG[view.tone]}`}
    >
      <span className="text-muted-foreground">{label}</span>
      <span className="min-w-0">
        <span
          className={`inline-flex h-5 items-center gap-1.5 rounded-4xl border px-2 text-[11.5px] font-semibold ${NET_CHIP[view.tone]}`}
        >
          <span className="size-1.5 rounded-full bg-current" />
          {/* 八档标签：`lib` 给的是 i18n key，文案由这里取（英文界面因此不会漏出中文）。 */}
          {t(view.label)}
        </span>
        {view.text ? (
          <span className="mt-1.5 block text-xs leading-relaxed">{view.text}</span>
        ) : null}
        {view.targets.length ? (
          <span className="mt-1.5 block font-mono text-[11px] break-all text-muted-foreground">
            {view.targets.join(' · ')}
          </span>
        ) : null}
      </span>
    </div>
  )
}

/** 上传进度百分比。`totalBytes` 为 0（还不知道总量）时**不画百分比**——返回 0 但不渲染它。 */
function percent(task: ReportTaskState | null): number {
  if (!task?.totalBytes || !task.sentBytes) return 0
  return Math.max(0, Math.min(100, Math.round((task.sentBytes / task.totalBytes) * 100)))
}

const TONE_DOT: Record<SelftestTone, string> = {
  ok: 'bg-ok',
  warn: 'bg-warn',
  bad: 'bg-destructive',
  // `muted` 是"本来就没有这一项"（`proxy 未实现`），**不是**告警——用灰点，不用黄点。
  muted: 'bg-muted-foreground',
}

const NET_CHIP: Record<NetTone, string> = {
  ok: 'border-ok/50 text-ok',
  warn: 'border-warn-bd text-warn',
  bad: 'border-err-bd text-destructive',
  muted: 'border-border text-muted-foreground',
}

const NET_BG: Record<NetTone, string> = {
  ok: 'bg-transparent',
  warn: 'bg-warn-bg/40',
  bad: 'bg-err-bg/40',
  muted: 'bg-transparent',
}

/** 自检跑完的时刻（本地时区，与复制出去的文本同一格式）。 */
function stamp(ms: number, locale: 'zh-CN' | 'en-US'): string {
  const d = new Date(ms)
  if (Number.isNaN(d.getTime())) return locale === 'en-US' ? 'unknown' : '未知'
  const p = (n: number) => String(n).padStart(2, '0')
  return `${d.getFullYear()}-${p(d.getMonth() + 1)}-${p(d.getDate())} ${p(d.getHours())}:${p(d.getMinutes())}:${p(d.getSeconds())}`
}
