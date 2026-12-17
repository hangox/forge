import { useMemo, useState } from 'react'
import { activeSyncProgress } from '@/lib/network'
import { stageBar } from '@/lib/stages'
import { isTerminalStatus } from '@/lib/log-view'
import { useDiag } from '@/hooks/useDiag'
import type { ActionFailure } from '@/lib/api'
import type { Envelope, JobDetail as JobDetailData } from '@/lib/types'
import type { JobLog } from '@/hooks/useJobLog'
import { LogPane } from '@/components/LogPane'
import { DetailHeader } from './DetailHeader'
import { StageBar } from './StageBar'
import { StatusCards } from './StatusCards'
import { ActionErrorBox } from './ActionErrorBox'
import { Inspector } from './Inspector'
import { RawEventsOverlay } from './RawEventsOverlay'
import { jobStatusOf, lastEventAtMs, mergeArtifacts, staleOf } from './derive'
import type { DurCompareInputs } from '@/lib/dur-compare'

/**
 * 构建详情（无标签页版式）：**日志是主体，概览信息收进右侧信息栏**。
 *
 * ## 为什么去掉了标签页
 * 旧版式把「概览 / 日志 / 诊断」做成三个平级标签，用户为了看一次构建要在标签间来回切，
 * 而这三者描述的是**同一件事的三个侧面**——切页只是把它们分开藏起来。设计稿
 * （`Client-Web-新设计-v2.dc.html` 的「日志：与概览合一」段）把它们合成一屏：
 * 左主区是日志，右侧 300px 信息栏是阶段时间线 / 产物 / 同步进度。
 *
 * ## 数据全部由 props 进来，本组件不自己开流
 * 三条数据通道（`useJobDetail` / `useJobEvents` / `useJobLog`）都由外壳持有并传入——
 * 这样切 job 时的清理、URL 同步、Esc 优先级这些**跨组件的顺序问题**只有一处
 * （外壳），不会在这一层再多出一份需要同步的生命周期。
 *
 * ## 派生只做一遍
 * `syncProgress` / `bar`（阶段条 + 五段耗时）都在这层算好往下传：它们各自有多个消费者
 * （阶段条、状态卡、耗时卡、同步面板），每处各算一遍迟早会出现"两个数字对不上"。
 * ⚠️ `isStale` 也在这层算（复用 `lib/status.ts` 的口径）——**不在这里重定义"什么算卡住"**。
 */
export interface JobDetailProps {
  /** jobId 或 runId（提交阶段就失败的记录用后者）。 */
  selected: string
  /** `useJobDetail(selected)`。 */
  detail: JobDetailData | null
  /** `useJobEvents(selected)`。 */
  envelopes: Envelope[]
  /** `useJobLog(...)` 的整份返回（buffer + version + enqueue）。 */
  log: JobLog
  /** `useNow(1000)`——同步面板与耗时段靠它走字。 */
  now: number
  /** 日志全屏（URL `?log=max`，由外壳维护）。 */
  logMaximized: boolean
  onToggleLogMaximized: (next: boolean) => void
  /** 原始事件流覆盖层（URL `?view=raw`，由外壳维护；覆盖层本体见 D5）。 */
  rawOpen: boolean
  onToggleRaw: (next: boolean) => void
  onRerun: () => void
  /** 「改命令重跑」：打开发起构建对话框并预填当前目录与命令（设计稿头部第三个按钮）。 */
  onCustomRerun: () => void
  /** 打开排障抽屉（预选这条构建）——详情 ⋯ 菜单与失败卡两个入口都走它。 */
  onOpenDiag: () => void
  /**
   * M16：`onRerun` 的异步期间为 true ⇒ 「重跑」按钮禁用 + 文案「发起中…」（图标旋转）。
   * ⚠️ 与 `cancelPending` 同款纪律：**只影响按钮**，不伪造任何终态。
   */
  rerunPending?: boolean
  /**
   * B3/B4：与本机 forge 断开、或这台机器从来没有构建记录 ⇒ **所有写操作按钮**禁用
   * （取消 / 重跑 / 改命令重跑 / forge attach 重新接上）。只读操作不受影响。
   */
  writesDisabled?: boolean
  /** 禁用的原因（进按钮 title）。没有就不写 title——不编措辞。 */
  writeBlockReason?: string | null
  /**
   * 取消：是否正在等 manager 确认。**只影响按钮**——"已取消"的唯一来源是服务端的终态
   * （这条由 `useCancel` 的接口面结构性保证，见那边的注释）。
   */
  /**
   * m18：**这一条是前端乐观插入的、还没认领到真实 job**（`App` 的 `pendingRuns` 里还在）。
   * 那段时间 `useJobDetail` 拿不到记录（服务端还没有这条）⇒ `meta.pending` 是 undefined，
   * 于是头部徽标说「无状态」——**而侧栏同一行说的是「提交中」**（它吃的是乐观行本身）。
   * ⇒ 同一个事实两个说法，窗口约 1 秒（提交返回 → B5 认领到真 job）。
   */
  pendingRun?: boolean
  cancelPending: boolean
  /** 取消：超过 30 秒仍无终态（按钮恢复可点、可重试）。 */
  cancelUnconfirmed: boolean
  onCancel: () => void
  onAttach: () => void
  /**
   * 上一次「取消 / 重新接上」的失败（`App` 持有）。`null` = 没有 ⇒ **整块不渲染**。
   * 放它是因为 toast 1.8 秒就消失，而失败体里的 `stderr` 是原始机器码、必须能停留并被找到。
   */
  actionError: ActionFailure | null
  onDismissActionError: () => void
  toast: (t: string, k?: 'info' | 'error') => void
  /** 「删除这条记录…」（详情头「⋯」菜单，「管理构建历史」MVP v1）：外壳的 `useDeleteJob.confirmAndDelete`
   * 已经绑好了当前这条 job；本组件只负责在合适的地方放一个入口，禁用逻辑（是否终态）自己算。 */
  onDeleteJob: () => void
  /** `?selftest=render` 的透传（探针的判据与解释在 LogPane 里）。 */
  selftest: string | null
  /**
   * C3：「本次耗时 vs 该目录平均」的**数字部分**（外壳算好，见 `App.tsx` 的同名 memo）。
   * `null` = 取不到这条 job ⇒ 整行不渲染。
   * ⚠️ 只传数字、不传文案：那句文案的**状态依赖**（进行中/成功/其余）在这里才有——
   * `status` 是本组件用 `jobStatusOf` 算的，外壳拿不到同一个口径。
   */
  durCompare?: DurCompareInputs | null
}


export function JobDetail({
  selected,
  detail,
  envelopes,
  log,
  now,
  logMaximized,
  onToggleLogMaximized,
  rawOpen,
  onToggleRaw,
  onRerun,
  onCustomRerun,
  onOpenDiag,
  pendingRun = false,
  rerunPending = false,
  writesDisabled = false,
  writeBlockReason = null,
  cancelPending,
  cancelUnconfirmed,
  onCancel,
  onAttach,
  actionError,
  onDismissActionError,
  toast,
  selftest,
  durCompare = null,
  onDeleteJob,
}: JobDetailProps) {
  const [jumpTick, setJumpTick] = useState(0)

  // 🔴 这里是唯一一处**本组件自己开数据通道**（其余三条都由外壳传入）。
  // 理由：原始事件流一次要拉全量（实测一个溢出 job 78,628 条），而它只属于详情页、
  // 且**只在覆盖层打开时才有价值**——放进外壳会让外壳为一个关着的覆盖层去拉全量。
  // 惰性由 `useDiag` 的第二个参数保证（关闭时既不拉也不扫）。
  const diag = useDiag(selected, rawOpen)

  // ⚠️ 第二个参数是「本地看到这条进度的时刻」，`useMemo` 只在信封数组变化时重算
  // ⇒ 正好是新事件到达的那一刻。别换成 `now`，那会让 elapsed 每秒重算时归零
  // （理由见 lib/network.ts `activeSyncProgress` 的注释）。
  const syncProgress = useMemo(() => activeSyncProgress(envelopes, Date.now()), [envelopes])

  // 🔴 **事件流优先于 meta**（口径见 `derive.ts` 的 `jobStatusOf`：`meta` 是选中那一刻的快照）。
  const status = jobStatusOf(detail, envelopes)
  const live = !isTerminalStatus(status)
  // 「疑似中断」：判定仍只用 lib/status.ts 的 `isStale`，但**状态必须取事件流**
  //（传 `meta` 快照会让一条已成功的构建在 10 分钟后长出中断卡——见 `derive.staleOf`）。
  const stale = staleOf(detail, envelopes, now)
  const lastEventAt = lastEventAtMs(detail?.lastEventAt, envelopes)
  // 🔴 产物**也从事件流走**（服务端那份 `artifacts` 就是同一批事件的投影）——只读快照的话，
  // 选中之后才拉完的产物不会出现，而同一屏的耗时条已经在说「拉产物 3.2s」了。
  const artifacts = useMemo(() => mergeArtifacts(detail?.artifacts, envelopes), [detail, envelopes])

  const bar = useMemo(
    () => stageBar({ envelopes, status, nowMs: now, stale, finishedAtMs: detail?.meta?.finishedAt }),
    // `now` **必须在依赖里**：进行中的那一段以 `nowMs` 收尾，缺了它耗时条就不会每秒走字
    // （信封流是稀疏的，不重算就只能等下一条事件才更新）。信封已 `exclude=log`，量很小。
    [envelopes, status, stale, now, detail?.meta?.finishedAt],
  )

  return (
    // 🔴 `@container`：下面所有断点都按**主区宽度**判定，不是视口宽度（M4）。
    // 主区 = 这个元素（详情区，已经排除了侧栏），所以它的 inline-size 就是设计稿说的"主区宽度"。
    // 用容器查询而不是 JS 测宽度：不需要监听 resize、不需要 ResizeObserver，纯 CSS，且**侧栏被拖宽时
    // 折叠时机会自己跟着变**——这正是 M4 抓的那个偏差（原先用 `min-[960px]` 量的是视口）。
    <div className="@container flex min-h-0 flex-1 flex-col">
      <DetailHeader
        selected={selected}
        detail={detail}
        envelopes={envelopes}
        live={live}
        stale={stale}
        pending={!!detail?.meta?.pending || pendingRun}
        onRerun={onRerun}
        onCustomRerun={onCustomRerun}
        onOpenDiag={onOpenDiag}
        rerunPending={rerunPending}
        writesDisabled={writesDisabled}
        writeBlockReason={writeBlockReason}
        cancelPending={cancelPending}
        cancelUnconfirmed={cancelUnconfirmed}
        onCancel={onCancel}
        toast={toast}
        onDeleteJob={onDeleteJob}
      />
      <div className="pt-3">
        {/* `now` / `lastEventAt` 是给疑似中断的副行用的（「无事件 N 分钟」）。 */}
        <StageBar bar={bar} envelopes={envelopes} artifacts={artifacts} now={now} lastEventAt={lastEventAt} />
      </div>
      {/* 主区窄于 960px 时右栏折到日志下方——**按主区宽度**判定（见上面 `@container` 的注释）。
          折叠后**整列可以纵向滚动**：否则信息栏那几张卡会把日志列挤扁。
          实测（视口 900 折叠态）日志盒子被压到 178px **可见**高度（它自己 min-height 320 是对的，
          是祖先被挤扁后裁掉了），低于规格的 320px —— 这是 M4 的第二半。
          主列在折叠态给 `min-h-[420px]`（设计稿原型给日志列的正是 `min-height:420px`）。 */}
      <div className="flex min-h-0 flex-1 flex-col @max-[960px]:overflow-y-auto @min-[960px]:flex-row">
        <div className="flex min-h-0 min-w-0 flex-1 flex-col gap-2 px-5 pt-1 pb-3 @max-[960px]:min-h-[420px]">
          <StatusCards
            detail={detail}
            envelopes={envelopes}
            now={now}
            lastEventAt={lastEventAt}
            stale={stale}
            onRerun={onRerun}
            onJumpError={() => setJumpTick((v) => v + 1)}
            rerunPending={rerunPending}
            writesDisabled={writesDisabled}
            writeBlockReason={writeBlockReason}
            cancelPending={cancelPending}
            cancelUnconfirmed={cancelUnconfirmed}
            onCancel={onCancel}
            onAttach={onAttach}
            toast={toast}
            onOpenDiag={onOpenDiag}
          />
          {/* 上一次「取消 / 重新接上」的失败：常驻，且原始输出可展开（toast 会消失）。 */}
          <ActionErrorBox failure={actionError} onDismiss={onDismissActionError} />
          <LogPane
            buffer={log.buffer}
            version={log.version}
            detail={detail}
            envelopes={envelopes}
            visible
            maximized={logMaximized}
            onToggleMaximize={onToggleLogMaximized}
            enqueue={log.enqueue}
            selftest={selftest}
            toast={toast}
            jumpSignal={jumpTick}
          />
        </div>
        <aside
          className="w-full shrink-0 @min-[960px]:w-[300px] @min-[960px]:overflow-auto"
          aria-label="构建信息"
        >
          <Inspector
            selected={selected}
            detail={detail}
            envelopes={envelopes}
            artifacts={artifacts}
            timings={bar.timings}
            syncProgress={syncProgress}
            now={now}
            onToggleRaw={onToggleRaw}
            toast={toast}
            durCompare={durCompare}
          />
        </aside>
      </div>
      {rawOpen ? (
        <RawEventsOverlay jobId={selected} detail={detail} diag={diag} onClose={() => onToggleRaw(false)} toast={toast} />
      ) : null}
    </div>
  )
}
