import { useCallback, useEffect, useMemo, useRef, useState } from 'react'
import {
  eventsUrl,
  fetchPresets,
  fetchTrash,
  failureReasonFrom,
  postBuild,
  postRerun,
  restoreJob,
  type TrashItem,
} from '@/lib/api'
import { connBadge, NO_CWD_WRITE_TITLE, OFFLINE_SUBMIT_TOAST, OFFLINE_WRITE_TITLE } from '@/lib/connection'
import { fmtAgo, fmtBytes, fmtDuration, fmtRemoteCommand } from '@/lib/format'
import { getLocale } from '@/i18n'
import { hiddenCount, isHiddenJob } from '@/lib/hidden'
import { initialLogOffset, isTerminalStatus } from '@/lib/log-view'
import { activeSyncProgress, lastOfKind, networkPathSummary, timelineRows } from '@/lib/network'
import { jobUrl, UNKNOWN_PROJECT_LABEL, writeQueryParam } from '@/lib/route'
import {
  folderKey,
  groupByProject,
  isBorderlessRow,
  orderedWorkspaces,
  readSideSort,
  showsGroupHead,
  showsProjectLine,
  writeSideSort,
  type SideSort,
} from '@/lib/side-sort'
import {
  activeJobs,
  countActive,
  isStale,
  jobVisual,
  statusOf,
  statusVisual,
  TERMINAL,
  workspaceStats,
} from '@/lib/status'
import { STAGE_SEGMENT_LABEL, stageBar, type StageTiming } from '@/lib/stages'
import { logTruncationInfo } from '@/lib/viewport'
import {
  failureInfo,
  fmtStageDuration,
  jobStatusOf,
  mergeArtifacts,
  queueInfo,
  runnerLine,
  staleOf,
  syncCompletedInfo,
  syncModeLabel,
  syncOpVisual,
  syncSummaryLine,
  type FailureInfo,
  type SyncCompletedInfo,
} from '@/components/detail/derive'
import { segmentColor } from '@/components/detail/StageBar'
import { useSyncFiles, type SyncFilesResult } from '@/components/detail/useSyncFiles'
import { useCopy } from '@/components/useCopy'
import type { ConfirmOptions } from '@/components/Feedback'
import { useCancel } from '@/hooks/useCancel'
import { useConnection } from '@/hooks/useConnection'
import { useDeleteJob } from '@/hooks/useDeleteJob'
import { usePrefs } from '@/hooks/usePrefs'
import { jobsPhase, useHealth, useJobDetail, useJobs, useRefreshJobs } from '@/hooks/useJobs'
import { useJobEvents } from '@/hooks/useJobEvents'
import { useJobLog } from '@/hooks/useJobLog'
import { useNotify } from '@/hooks/useNotify'
import { useNow } from '@/hooks/useNow'
import { initialSelectedJob, useRoute, useUrlFlag } from '@/hooks/useRoute'
import type { Artifact, Envelope, Job, Presets } from '@/lib/types'
import type {
  ActionSheetItem,
  ActionSheetMProps,
  ActiveCardProps,
  ConfirmSheetMProps,
  CwdOption,
  HistoryLayerMProps,
  HomeListsMProps,
  JobPageMProps,
  MobileCmdOption,
  MobileModel,
  MobileSection,
  MobileSectionRow,
  ProjectGroup,
  RecentRow,
  StatusCardsMProps,
  ToastMProps,
  WsRow,
} from './contracts'
import { buildWsPageProps, latestJobOf } from './ws-model'

/**
 * M11 · 数据接线层（14 号 §4.3 / §五 5.11）。产出 `MobileModel`——契约里**全部** props。
 *
 * ## 这一层与 PC 版的关系：同一批判据，两套排布
 * 状态 / 阶段 / 同步 / 失败 / 队列 / 产物**全部走 PC 侧已在用的纯函数**（`lib/*`、
 * `components/detail/derive.ts`），移动侧一个新判据都没有。这条是刻意的：同一件事两端
 * 给不同结论时，用户看到的是"手机说失败、电脑说成功"，而两边各自看都正常。
 *
 * ## 这里才说得清的三件事
 * ① **路由与选中归本层**：`view` / `showBack` / `onSelect` / `onBack` 全由 `useRoute` 驱动
 *    ⇒「同一条深链在两端都能直接打开」在移动侧不需要另写一套。
 * ② **`optimistic` 记录不得拿 id 去请求服务端**（§5.11 点名）：本地那行的 id 是 `local_<n>`，
 *    服务端没有它 ⇒ 详情 / 事件 / 日志三条通道一起传 `null`，而不是让它们去撞 404
 *    （404 与"这条记录有问题"在界面上同形）。
 * ③ **首页每张进行中卡各开一条 SSE**（§七 Q3 裁定 (a)，R2 因此取消）。
 *
 * ## 判据都抽成了导出的纯函数
 * `mobileSubtitle` / `progressLineOf` / `buildStatusCards` / `buildSections` 都是纯的、
 * 能直接喂假数据断言——不必为了验一条文案去挂载整个 hook（那会让"这条文案对不对"与
 * "十几个 hook 接得对不对"耦合在一起，坏了分不清是谁的错）。
 */

/** 移动端 toast 的停留时长（§5.10 逐字「2 秒后淡出」；PC 侧 `useToast` 是 1800ms）。 */
export const MOBILE_TOAST_MS = 2000

/**
 * 趋势条渲染几格（§七 Q4 裁定：**同一批 10 条里的最近 6 格**，成功率仍按那 10 条算）。
 * ⚠️ 只截渲染、**不动 `stats` 的口径**——`successRate` / `concluded` 仍是那 10 条的结论。
 * ⚠️ 卡上**不得出现「10 条」这个分母**（Q4 明写）——这是 M3 渲染时的约束，契约里也写了。
 */
export const TREND_RENDER_SIZE = 6

/** 「最近」列表最多给几行（设计稿是滚动列表；给一个有界的窗口，免得几百条一次性进 DOM）。 */
export const RECENT_SIZE = 30

/**
 * 引导卡里那条命令的**兜底**（一条记录都没有时用）。
 * ⚠️ 它是**设计稿的原文**（`lastCmd = 'forge run ' + (jobs[0] ? jobs[0].cmd : './gradlew :app:assembleDebug')`），
 * 不是我们编的占位值——§5.11 禁止的是"编造数据"，而这是设计稿给出的示例命令。
 */
export const DEFAULT_GUIDE_CMD: readonly string[] = ['./gradlew', ':app:assembleDebug']

/* ════════════════════════════════════════════════════════════════════════════
 * 首页：每条进行中的 job 一条 SSE（Q3 裁定 (a)）
 * ════════════════════════════════════════════════════════════════════════════ */

/**
 * 一批 job 的概览事件流（`?exclude=log`，与 `useJobEvents` 同一个端点、同一套语义）。
 *
 * 🔴 **为什么是"池"而不是对每条调一次 `useJobEvents`**：hooks 不能在循环里调用，而首页
 * 进行中的条数**每 3 秒都可能变**（`useJobs` 轮询）——N 变了 hook 调用数就变了，
 * React 会当场报"渲染的 hook 数比上次多"。所以这里固定只调一次，内部按 id 维护连接。
 *
 * 两条刻意的行为（都有代价，写在这里免得被当成 bug 修）：
 * - **已经在连的 id 不重建**：keys 变化时只做"补缺 + 撤多余"。整体重建会把已收到的信封
 *   丢掉，现象是列表每隔几秒闪回空白——而"闪一下"很容易被当成网络抖动。
 * - **不带日志**：长构建的事件流 99% 是 log 行（实测某溢出 job 78,628 条 / 5.2MB），
 *   不 `exclude` 会让首页为每条进行中的构建下载整份日志。
 *   ⚠️ 代价：**首页拿不到日志行数**（见 `progressLineOf` 的注释）。
 *
 * ⚠️ 连接数 = 1 + 进行中条数（详情页自己还有一条）。§七 Q3 / §六 E7 要求"留意实际峰值"，
 * 峰值就体现在调用方传进来的 `ids.length` 上。
 */
export function useActiveEnvelopes(ids: string[]): Record<string, Envelope[]> {
  const [map, setMap] = useState<Record<string, Envelope[]>>({})
  const sourcesRef = useRef(new Map<string, EventSource>())
  // 依赖用**排序后的 id 串**：调用方每渲染都会新建数组，直接依赖数组本身会让 effect 每次都跑。
  const key = [...ids].sort().join(',')

  useEffect(() => {
    const wantSet = new Set(key ? key.split(',') : [])
    for (const [id, src] of sourcesRef.current) {
      if (!wantSet.has(id)) {
        src.close()
        sourcesRef.current.delete(id)
      }
    }
    for (const id of wantSet) {
      if (sourcesRef.current.has(id)) continue
      const source = new EventSource(eventsUrl(id))
      source.addEventListener('envelope', (e) => {
        const msg = e as MessageEvent<string>
        try {
          const env = JSON.parse(msg.data) as Envelope
          setMap((prev) => ({ ...prev, [id]: [...(prev[id] ?? []), env] }))
        } catch {
          /* 单条坏信封不该拖垮整条流（与 `useJobEvents` 同一条兜底） */
        }
      })
      source.onerror = () => {
        /* EventSource 自动重连（`Last-Event-ID` 从 localSeq 续），不在这里做退避 */
      }
      sourcesRef.current.set(id, source)
    }
    // ⚠️ 这里**不清理**：清理会在每次 ids 变化时把连接全关掉重建。
  }, [key])

  // 卸载才统一断流（否则关掉页面后还有一堆长连接挂着）。
  const sources = sourcesRef
  useEffect(
    () => () => {
      for (const src of sources.current.values()) src.close()
      sources.current.clear()
    },
    [sources],
  )

  return map
}

/* ════════════════════════════════════════════════════════════════════════════
 * toast（§5.10）
 * ════════════════════════════════════════════════════════════════════════════ */

/**
 * 移动端的 toast 状态（`{text, visible}`，喂给 M10）。
 *
 * ⚠️ **没有复用 PC 的 `useToast`**，理由写在 `mobile/ToastM.tsx` 文件头：它只暴露一个
 * 已经定好位的 PC 节点、且把 1800ms 写死在内部；移动侧要的是 2 秒 + 另一套皮肤。
 * 真要统一，方向是把时长做成参数，而不是在移动侧套用 PC 的节点。
 */
export function useMobileToast(): { toast: ToastMProps; show: (text: string) => void } {
  const [state, setState] = useState<ToastMProps>({ text: '', visible: false })
  const timerRef = useRef<number | null>(null)

  const show = useCallback((text: string) => {
    setState({ text, visible: true })
    if (timerRef.current != null) window.clearTimeout(timerRef.current)
    timerRef.current = window.setTimeout(() => setState((s) => ({ ...s, visible: false })), MOBILE_TOAST_MS)
  }, [])

  useEffect(
    () => () => {
      if (timerRef.current != null) window.clearTimeout(timerRef.current)
    },
    [],
  )

  return { toast: state, show }
}

/* ════════════════════════════════════════════════════════════════════════════
 * 纯判据
 * ════════════════════════════════════════════════════════════════════════════ */

/** `cwd` → 目录名（契约文件头那条统一口径）。 */
export function folderOf(cwd: string | null | undefined): string {
  return (cwd || '').replace(/\/+$/, '').split('/').pop() || (cwd || '')
}

export interface MobileSubtitleInput {
  /** 当前是不是进度页。 */
  onJob: boolean
  /** 首页时为空。 */
  jobId: string | null
  offline: boolean
  /** 进行中的条数（`countActive` 的 running + queued）。 */
  active: number
  /** 最后一条事件的时刻（0 = 还没有过）。 */
  lastEventAtMs: number
  nowMs: number
}

/**
 * 顶栏副行文案（§5.1 的三态 + 一条**必要的补充**）。
 *
 * §5.1 给了三态：进度页 = `jobId` / 有进行中 = `SSE 已连接 · N 个进行中` /
 * 空闲 = `最后一条事件 N 分钟前`。它默认"已连上"——而**断连时那三句都会说错**
 * （最刺眼的是断着还写「SSE 已连接」）。§㉞ 的纪律：说了但说错了比不说更糟。
 * ⇒ 断连时改用 PC 侧同一份文案（`lib/connection.ts` 的 `connBadge`，设计稿原文），
 * 且**优先于**另外两态——那时"最后一条事件 X 分钟前"是对的但没用。
 */
export function mobileSubtitle(i: MobileSubtitleInput): string {
  const en = getLocale() === 'en-US'
  if (i.offline) {
    return connBadge({ offline: true, empty: false, active: i.active, lastEventAtMs: i.lastEventAtMs, nowMs: i.nowMs }).label
  }
  if (i.onJob && i.jobId) return i.jobId
  if (i.active > 0) return en ? `SSE connected · ${i.active} in progress` : `SSE 已连接 · ${i.active} 个进行中`
  // 有记录但 meta 里没有时刻（旧数据）⇒ 说「未知」，**不编一个时间**
  // （`nowMs - 0` 会算出"55 年 8 个月前"，看起来像个真读数）。
  if (!i.lastEventAtMs) return en ? 'Last event —' : '最后一条事件 —'
  const ago = fmtAgo(Math.max(0, Math.round((i.nowMs - i.lastEventAtMs) / 1000)))
  return en ? `Last event ${ago}` : `最后一条事件 ${ago}`
}

/**
 * 「正在进行」卡底部那行进度文案（§5.2 的三态 + 一个**如实降级**）。
 *
 * - 排队 ⇒ `排队第 N 位 · <预计>`；同步中 ⇒ `同步 N%`（有 ETA 才带 ` · ETA x`）；
 *   还没有 jobId ⇒ `等待 manager 返回 jobId`；其余 ⇒ `构建中 · N 行日志`。
 *
 * 🔴 **`· N 行日志` 只在拿得到时才写**（`logLines == null` ⇒ 只写「构建中」）。
 * 原因：首页那条事件流是 `?exclude=log` 的（不这么开的话每条进行中的构建都要下载整份日志，
 * 实测有 78,628 条 / 5.2MB 的样本），所以**日志行数对非选中的卡片没有廉价来源**。
 * §5.2 自己也写了这条口径：「拿不到的量不要用 0 冒充；该有的数据拿不到时，产出方应当在
 * 那一态里省略它，而不是编一个」。⇒ 选中那一条能拿到（详情页本来就开着日志流），
 * 其余省略那一半——**不是漏做，是拒绝编数**。
 * （要让它一直有，得给每条进行中的 job 再开一条日志流——那就是 Q3/E7 标的并发代价。）
 */
export function progressLineOf(job: Job, envelopes: Envelope[], nowMs: number, logLines: number | null): string {
  const en = getLocale() === 'en-US'
  const q = queueInfo(envelopes)
  if (q && q.position != null) {
    return en ? `Queued at position ${q.position}${q.etaMs != null ? ` · ${fmtDuration(q.etaMs)}` : ''}` : `排队第 ${q.position} 位${q.etaMs != null ? ` · ${fmtDuration(q.etaMs)}` : ''}`
  }
  const sync = activeSyncProgress(envelopes, nowMs)
  if (sync) {
    const sent = Number(sync.bytesSent || 0)
    const total = Number(sync.bytesTotal || 0)
    const pct = total > 0 ? Math.min(100, Math.floor((sent * 100) / total)) : null
    const eta = sync.etaMs != null ? ` · ETA ${fmtDuration(Number(sync.etaMs))}` : ''
    return pct == null ? (en ? 'Syncing' : '同步中') : en ? `Syncing ${pct}%${eta}` : `同步 ${pct}%${eta}`
  }
  // 还没有 jobId（刚提交、manager 还没回）——本地乐观行就是这一档。
  if (job.optimistic || !job.status) return en ? 'Waiting for manager to return a job ID' : '等待 manager 返回 jobId'
  return logLines != null ? (en ? `Building · ${logLines} log lines` : `构建中 · ${logLines} 行日志`) : en ? 'Building' : '构建中'
}

/**
 * 「下一步：」前缀归一（**有就不重复、没有才补**）。
 *
 * 🔴 规则与 PC 侧 `components/detail/StatusCards.tsx` 的 `hintBody()` **逐字相同**，
 * 但这里是**第二份副本**——M0 没把它抽到公共层（那个文件属 PC 侧，14 号 §八 明写移动端
 * 只新增文件）。集成阶段应当把它 hoist 成一处（两边各一份的代价是：哪天服务端去掉前缀，
 * 只改一处会让两个外壳显示不同的东西，而各自看都正常）。
 * ⚠️ 为什么必须归一：`meta.actionHint` 由服务端 `ide/hints.rs` 写出、**自带**前缀
 * （`hints.rs` 里有断言强制每个提示都以它开头），组件无条件再加一次就成了
 * 「下一步：下一步：…」——PC 侧 visual-qa 的 m15 就是这个。
 */
export function hintBody(hint: string): string {
  const NEXT = '下一步：'
  return hint.startsWith(NEXT) ? hint.slice(NEXT.length) : hint
}

/* ════════════════════════════════════════════════════════════════════════════
 * M5 的四张卡（纯函数：喂假数据就能断言）
 * ════════════════════════════════════════════════════════════════════════════ */

export interface StatusCardsInput {
  envelopes: Envelope[]
  artifacts: Artifact[]
  sync: SyncFilesResult
  now: number
  /** `meta.actionHint`（服务端原话，可能自带「下一步：」前缀）；没有 = null。 */
  actionHint: string | null
  onJumpErr: () => void
  onCopyErr: () => void
  onCopyPath: (a: Artifact) => void
  onCopyAdb: (a: Artifact) => void
  onDownload: (a: Artifact) => void
}

/** 错误摘要的文本（与 PC 侧 `StatusCards` 里那份**逐字相同**：`stage=… code=… message`）。 */
export function errorSummary(f: FailureInfo): string {
  return [f.stage && `stage=${f.stage}`, f.code && `code=${f.code}`, f.message].filter(Boolean).join(' ')
}

/** 把队列 / 同步 / 失败三类**事件事实**翻译成 M5 的四个 props。 */
export function buildStatusCards(i: StatusCardsInput): StatusCardsMProps {
  const q = queueInfo(i.envelopes)
  const sync = activeSyncProgress(i.envelopes, i.now)
  const f = failureInfo(i.envelopes)
  const total = sync ? Number(sync.bytesTotal || 0) : 0
  const sent = sync ? Number(sync.bytesSent || 0) : 0

  return {
    sync: sync
      ? {
          state: i.sync.state,
          manifest: i.sync.manifest,
          pct: total > 0 ? Math.min(100, Math.floor((sent * 100) / total)) : null,
          sentBytes: sync.bytesSent != null ? sent : null,
          totalBytes: sync.bytesTotal != null ? total : null,
          speed: null,
          etaMs: sync.etaMs != null ? Number(sync.etaMs) : null,
        }
      : null,
    queue: q ? { position: q.position, etaMs: q.etaMs, note: null } : null,
    err: f
      ? {
          ...f,
          hint: i.actionHint ? hintBody(i.actionHint) : null,
        }
      : null,
    artifacts: i.artifacts,
    onJumpErr: i.onJumpErr,
    onCopyErr: i.onCopyErr,
    onCopyPath: i.onCopyPath,
    onCopyAdb: i.onCopyAdb,
    onDownload: i.onDownload,
  }
}

/* ════════════════════════════════════════════════════════════════════════════
 * M9 的四段（纯函数）
 * ════════════════════════════════════════════════════════════════════════════ */

export interface SectionsInput {
  timings: StageTiming[]
  sync: SyncCompletedInfo | null
  syncFiles: SyncFilesResult
  envelopes: Envelope[]
  /** `meta.runnerName`（`runnerLine` 认它）。 */
  runnerName: unknown
  /** 这一条的 jobId（「记录」那一行拼 `~/.forge/history/<id>` 用）。 */
  jobId: string
  open: Record<string, boolean>
  onToggle: (key: string) => void
}

/**
 * 四段：耗时分段 / 同步文件 / 环境 / 事件（§5.9）。
 *
 * ⚠️ **算不出来的段整段不出现**（不是"渲染一个标题下面空着的段"）——后者看起来像加载失败。
 * 同样，段内某一行拿不到就少那一行（PC 侧 `Inspector` 同一条口径）。
 */
export function buildSections(i: SectionsInput): MobileSection[] {
  const out: MobileSection[] = []

  const segs = i.timings.filter((t) => t.durationMs != null)
  if (segs.length) {
    const total = segs.reduce((a, t) => a + (t.durationMs ?? 0), 0)
    out.push({
      key: 'dur',
      title: '耗时分段',
      summary: fmtStageDuration(total),
      rows: segs.map((t) => ({
        label: '■',
        labelClass: segmentColor(t.key),
        labelWidth: 12,
        value: STAGE_SEGMENT_LABEL[t.key],
        right: fmtStageDuration(t.durationMs),
      })),
      open: !!i.open.dur,
      onToggle: () => i.onToggle('dur'),
    })
  }

  const files = i.syncFiles.state === 'ready' ? (i.syncFiles.manifest?.entries ?? []) : []
  if (i.sync || files.length) {
    const summary = i.sync
      ? syncSummaryLine(i.sync)
      : `${files.length} 文件${i.syncFiles.state === 'ready' && !files.length ? '（这次没有需要同步的文件）' : ''}`
    const rows: MobileSectionRow[] = files.map((e) => {
      const v = syncOpVisual(e.op)
      return { label: v.label, labelClass: v.className, labelWidth: 12, value: e.path, right: fmtBytes(e.bytes), mono: true }
    })
    out.push({ key: 'files', title: '同步文件', summary, rows, open: !!i.open.files, onToggle: () => i.onToggle('files') })
  }

  // 环境：runner / 网络 / 记录（§5.9 逐字的三行）。拿不到的行不出现（不写「—」占位）。
  const runner = runnerLine(i.runnerName)
  const net = lastOfKind(i.envelopes, 'network_path_reported')
  // ⚠️ 中间那一层 `envRowsRaw` 不是多余的：注解写在 `const x: T[] = [...].filter(...)` 上时，
  // 上下文类型只作用到**整个表达式**、传不进 `.filter` 的接收者——数组字面量于是按自己的
  // 推断出一个"各元素形状的联合"，而谓词 `r is MobileSectionRow` 对它不成立（TS2677）。
  const envRowsRaw: Array<MobileSectionRow | null> = [
    runner ? { label: 'runner', labelWidth: 52, value: runner.replace(/^runner /, ''), mono: false } : null,
    net ? { label: '网络', labelWidth: 52, value: networkPathSummary(net), mono: false } : null,
    i.sync ? { label: '同步', labelWidth: 52, value: `${syncModeLabel(i.sync.mode)} ${i.sync.speed === '—' ? '' : i.sync.speed}`.trim() } : null,
    { label: '记录', labelWidth: 52, value: `~/.forge/history/${i.jobId}`, mono: true },
  ]
  const envRows: MobileSectionRow[] = envRowsRaw.filter((r): r is MobileSectionRow => r !== null)
  out.push({
    key: 'env',
    title: '环境',
    summary: runner ? runner.replace(/^runner /, '') : '未知',
    rows: envRows,
    open: !!i.open.env,
    onToggle: () => i.onToggle('env'),
  })

  out.push({
    key: 'ev',
    title: '事件',
    summary: `${i.envelopes.length} 条`,
    rows: timelineRows(i.envelopes).map((r) => ({
      label: r.t,
      labelWidth: 56,
      value: r.extra ? `${r.phase} · ${r.extra}` : r.phase,
    })),
    open: !!i.open.ev,
    onToggle: () => i.onToggle('ev'),
  })

  return out
}

/* ════════════════════════════════════════════════════════════════════════════
 * 乐观插入（§5.11：与 PC 版一致）
 * ════════════════════════════════════════════════════════════════════════════ */

interface PendingRun {
  job: Job
  runId: string | null
  /** 提交失败的原因（成功时为 undefined）——失败那一行**按设计留在列表里**。 */
  error?: string
}

/** 本地乐观行的 id 计数器（模块级：多个实例之间也不会撞）。 */
let localSeq = 0

/** 建一条乐观记录。**`pending: true` 是「提交中」视觉的唯一来源**（见契约里 m18 那条）。 */
export function optimisticJob(body: { cwd: string; command?: string[] }, project: string | null): Job {
  return {
    id: `local_${++localSeq}`,
    optimistic: true,
    pending: true,
    cwd: body.cwd,
    project,
    command: body.command ?? null,
    startedAt: Date.now(),
    lastEventAt: Date.now(),
  }
}

/**
 * 读 `?ws=<folder>`：**工作目录详情页的选中**（设计稿原型 `:384` 的 `wsSel`）。
 *
 * 与 `?job=` / `?log=max` 同一条先例：**只从 URL 来**（可分享深链）。三点理由：
 * - **为什么是 query 不是 path 段**（`/ws/<folder>`）：`lib/route.ts` 的 `Route { project, job }`
 *   由**首个 path 段**判别 ⇒ 用 `ws` 当段名等于让一个叫 `ws` 的项目被误判（PC 侧同样受影响）。
 * - **为什么不用 `useUrlFlag`**：那个只表达布尔开关（`?log=max`），值不是字符串。
 * - **为什么不 `useState` 一次读完就算**：见下面那个挂在 `route` 上的 `useEffect`。
 */
function readWsParam(): string | null {
  return new URLSearchParams(window.location.search).get('ws')
}

/* ════════════════════════════════════════════════════════════════════════════
 * 主 hook
 * ════════════════════════════════════════════════════════════════════════════ */

/**
 * 底部 sheet 当前在展示什么（`null` = 不渲染）。
 *
 * 存**规格**而不是拼好的 props：菜单项里的 `busy` / `disabled` 会随后续状态变化
 * （「还原中…」），把 props 冻在 state 里会让那一格永远停在打开那一刻的样子。
 */
type HistorySheetSpec =
  | { kind: 'ws'; from: 'home' | 'wsPage'; folder: string; cwd: string }
  | { kind: 'job'; id: string }
  | { kind: 'hidden' }
  | { kind: 'trash' }

export function useMobileModel(): MobileModel {
  const en = getLocale() === 'en-US'
  const { route, navigate } = useRoute()
  const now = useNow(1000)
  const { jobs, loaded: jobsLoaded, error: jobsFailed } = useJobs()
  const listPhase = jobsPhase({ loaded: jobsLoaded, error: jobsFailed })
  const connection = useConnection()
  const offline = connection.connected === false
  const refreshJobs = useRefreshJobs()
  const { toast, show: showToast } = useMobileToast()
  const { copy } = useCopy()
  /** `/api/health` 的 hostname / version —— 只给排障页用（自检里「本机」那两行）。 */
  const health = useHealth()

  // 视图状态：全屏态进 URL（可分享深链），其余是本地态。
  const [logMax, setLogMax] = useUrlFlag('log', 'max')
  const [filter, setFilter] = useState('')
  const [follow, setFollow] = useState(true)
  const [wrapLines, setWrapLines] = useState(true)
  const [cmdOpen, setCmdOpen] = useState(false)
  /** 排序模式（设计稿 v2 `:362`）。判据与持久化都在 `lib/side-sort.ts`，与 PC 共用。 */
  const [sideSort, setSideSortState] = useState<SideSort>(readSideSort)
  const setSideSort = (m: SideSort) => {
    setSideSortState(m)
    writeSideSort(m)
  }
  const [sectionOpen, setSectionOpen] = useState<Record<string, boolean>>({})

  // ── 选中与路由 ────────────────────────────────────────────────────────────
  // 启动顺序与 PC 侧一致（`?job=` 覆盖 path），之后由 path 驱动。
  const [selected, setSelected] = useState<string | null>(initialSelectedJob)
  useEffect(() => {
    setSelected(route.job)
  }, [route.job])

  /**
   * 工作目录详情页的选中。
   *
   * 🔴 **就地重读，而不是让每个导航点自己去清它**：`navigate()` 走 `pushState/replaceState`，
   * **不会**触发 `popstate` ⇒ "URL 里 `?ws=` 已经没了"与"界面还停在这一页"可以同时成立
   * （`lib/route.ts:62-65` 记过同一类的分叉事故）。而 `useRoute` 的 `navigate` 每次都会
   * `setRoute(parseRoute(...))` ⇒ **把重读挂在 `route` 上，就等于挂在"URL 变了"上**：
   * 返回、点记录行进 job、终端提交后跳 job、通知点进去——全都自动生效，
   * 以后新增的导航点也自动生效（逐个枚举调用点的写法一定会漏一个）。
   */
  const [wsSel, setWsSelState] = useState<string | null>(readWsParam)
  /**
   * 进出工作目录页。**写 URL 用 `replaceState`**——与 `?log=max` 同一条理由（`useUrlFlag`
   * 的注释：它是视图状态，不是「用户去过的新位置」；走 `pushState` 会让后退键变成「退出这一页」
   * 而不是「回上一页」）。设计稿原型的 `pick` 也是纯 setState、不进历史。
   */
  const setWsSel = useCallback((folder: string | null) => {
    writeQueryParam('ws', folder)
    setWsSelState(folder)
  }, [])
  useEffect(() => {
    // ⚠️ 这里必须用**原始 setter**（`setWsSelState`）：若调 `setWsSel`，会把刚被导航清掉的
    // `?ws=` 又写回 URL ⇒「离开这一页」被自己的同步逻辑撤销，而两边各自看都正常。
    setWsSelState(readWsParam())
  }, [route])

  // ── 乐观插入 ─────────────────────────────────────────────────────────────
  const [pendingRuns, setPendingRuns] = useState<PendingRun[]>([])
  /** 服务端列表 ∪ 本地乐观行（同 id 以服务端为准，按 `startedAt` 倒序）。 */
  const displayJobs = useMemo(() => {
    const serverIds = new Set(jobs.map((j) => j.id))
    const extra = pendingRuns.filter((p) => !serverIds.has(p.job.id)).map((p) => p.job)
    return [...extra, ...jobs].sort((a, b) => (b.startedAt || 0) - (a.startedAt || 0))
  }, [jobs, pendingRuns])

  /**
   * `jobId` → 那条记录的工作目录。**给排障整页用**（自检要读哪个工程）。
   *
   * 读 `displayJobs`（含本地乐观行）而不是 `selectedJob`：本地刚发起、服务端还没回的那条
   * 也可能被拿去排障，而它的 cwd 就在乐观行里。找不到（id 是 null，或那条已经从列表里
   * 消失）⇒ `null`，`DiagDrawer` 那边会退化成"读最新一份记录"。
   */
  const cwdOfJob = useCallback(
    (jobId: string | null) => (jobId ? (displayJobs.find((j) => j.id === jobId)?.cwd ?? null) : null),
    [displayJobs],
  )

  /** 服务端已经出现这条（凭 `runId` 或 `invocationId` 认出）⇒ 丢掉本地那行。 */
  useEffect(() => {
    setPendingRuns((prev) => {
      if (!prev.length) return prev
      const ids = new Set(jobs.map((j) => j.id))
      const invocations = new Set(jobs.map((j) => j.invocationId).filter((v): v is string => !!v))
      const kept = prev.filter((p) => !(p.runId && (ids.has(p.runId) || invocations.has(p.runId))))
      return kept.length === prev.length ? prev : kept
    })
  }, [jobs])

  /** B5：预分配 runId 被 promote 成真 jobId 之后把选中跟过去（唯一桥梁是 `invocationId`）。 */
  useEffect(() => {
    if (!selected) return
    const promoted = jobs.find((j) => j.id !== selected && j.invocationId === selected)
    if (promoted) setSelected(promoted.id)
  }, [jobs, selected])

  const selectedJob = useMemo(() => displayJobs.find((j) => j.id === selected) ?? null, [displayJobs, selected])
  /**
   * 🔴 `optimistic` 记录**不得拿 id 去请求服务端**（§5.11）：id 是 `local_<n>`，
   * 服务端没有这条记录，请求只会 404——而 404 与"这条记录有问题"在界面上同形。
   */
  const optimistic = !!selectedJob?.optimistic
  const detail = useJobDetail(optimistic ? null : selected)
  const envelopes = useJobEvents(optimistic ? null : selected)
  const log = useJobLog(optimistic ? null : selected, detail ? initialLogOffset(detail.buildLogBytes) : null)
  const syncFiles = useSyncFiles(optimistic ? null : selected)

  // 状态口径**唯一来源**：事件流优先、meta 兜底（`jobStatusOf`）；疑似中断同理（`staleOf`）。
  const status = jobStatusOf(detail, envelopes)
  const stale = staleOf(detail, envelopes, now)
  const bar = stageBar({ envelopes, status, nowMs: now, stale, finishedAtMs: detail?.meta?.finishedAt ?? selectedJob?.finishedAt })
  const terminal = isTerminalStatus(status)

  // ── 「管理构建历史」：隐藏 / 删除 / 回收站/撤销（2026-09-15）─────────────────
  //
  // 🔴 **与 PC 侧同一套 hook**（`hooks/usePrefs` / `hooks/useDeleteJob`），移动端只换外壳
  // （14 号 §一：两端同一套数据、另一套外壳）。判据一条都不在移动侧重写——
  // 「谁能删」「隐藏写哪个键」「删掉的记录还算不算在列表里」各写一遍的结果是两端给出
  // 不同结论，而两边各自看都正常。
  const prefsApi = usePrefs()

  /**
   * 删除确认走**自己的** ask 适配器（不是 `useCancel` 那个）。
   *
   * 🔴 理由：`useDeleteJob` 会带上它自己的标题/正文/确认键文案（`ConfirmOptions`），
   * 而 `CancelSheet` 那套文案是**写死的**（「取消这次构建？」/「继续等」/「取消构建」，M7 的
   * 验收基线）。把取消那条通路的 `ask` 原样复用，用户会在一个写着"取消构建"的框里按下"删除"
   * ——CLAUDE.md §㉞「不是不说话，是说了但说错了」。⇒ 两个消费方各配一个适配器。
   * （解决权交给 sheet 上那两颗按钮这条写法，与 `useCancel` 那处**逐字同构**。）
   */
  const [deleteConfirm, setDeleteConfirm] = useState<ConfirmOptions | null>(null)
  const deleteAnswerRef = useRef<((ok: boolean) => void) | null>(null)
  const deleteAsk = useCallback(
    (opts: ConfirmOptions) =>
      new Promise<boolean>((resolve) => {
        deleteAnswerRef.current = resolve
        setDeleteConfirm(opts)
      }),
    [],
  )
  const settleDelete = useCallback((ok: boolean) => {
    deleteAnswerRef.current?.(ok)
    deleteAnswerRef.current = null
    setDeleteConfirm(null)
  }, [])

  /**
   * 🔴 **`undoable: false`——移动端给不出"撤销"，这一条同时管住两处文案**（2026-09-15）。
   *
   * `ToastM` 按 §5.10 是**纯展示**（2 秒淡出、`pointer-events-none`），放不下按钮、也塞不进
   * 10 秒窗口 ⇒ 这里没有撤销入口，能走的只有**回收站**那条路。
   *
   * 原先的做法是在这一层写一个 `deleteToast` 适配器、按 `opts.onAction` 把那句文案换成真话
   * ——**它只修好了 toast**：确认框正文（那句「10 秒内可撤销」）是从 `useDeleteJob` 里直出的，
   * 同一处承诺**漏了同一个处理**，用户会去找一个不存在的按钮（qa 实测：删除后 3 秒内采样
   * 10 次，可点的「撤销」数全程为 0）。CLAUDE.md §㉞：**不是不说话，是说了但说错了**。
   *
   * ⇒ 现在把那两处收在**同一个参数**上（`useDeleteJob` 的 `undoable`），适配器随之删掉：
   * 「承诺了却给不出」在调用点就写不出来了。`showToast` 直接传进去即可——它是
   * `(text: string) => void`，本来就不渲染 `opts`（这正是要传 `false` 的原因）。
   */
  const deleteApi = useDeleteJob({
    jobs: displayJobs,
    ask: deleteAsk,
    toast: showToast,
    refreshJobs,
    undoable: false,
  })

  /**
   * **列表用的那一份**：去掉已隐藏 + 已删除。
   *
   * ⚠️ 过滤只作用于**列表**（首页的项目/目录/最近 + ws 页的记录行），与 PC 侧完全一致
   * （PC 过滤 `Sidebar`，`Dashboard` 总览页不过滤——那也是 `HiddenManageDialog` 范围说明里
   * 写着的"总览页本轮未接"）。所以 `activeCards`（进行中）与 `cwds`（终端弹层的目录候选）
   * **仍用 `displayJobs`**：一条正在跑的构建被隐藏之后从"进行中"里消失，会让人以为它没了。
   */
  const visibleJobs = useMemo(() => {
    const notHidden =
      hiddenCount(prefsApi.prefs) > 0 ? displayJobs.filter((j) => !isHiddenJob(j, prefsApi.prefs)) : displayJobs
    return deleteApi.deletedIds.size ? notHidden.filter((j) => !deleteApi.deletedIds.has(j.id)) : notHidden
  }, [displayJobs, prefsApi.prefs, deleteApi.deletedIds])

  /**
   * 底部 sheet 现在在展示什么（`null` = **不渲染**，不是隐藏——见 `HistoryLayerMProps`）。
   *
   * 存的是**规格**而不是拼好的 props：菜单项的 `busy` / `disabled` 会随后续状态变化
   * （例如「还原中…」），把 props 冻在 state 里会让那一格永远停在打开那一刻的样子。
   */
  const [sheetSpec, setSheetSpec] = useState<HistorySheetSpec | null>(null)
  const closeSheet = useCallback(() => setSheetSpec(null), [])

  /** 回收站的数据（打开时才拉——与 PC 侧 `TrashDialog` 同一条：不常驻轮询）。 */
  const [trash, setTrash] = useState<{ loading: boolean; items: TrashItem[]; bytes: number; error: string | null }>({
    loading: false,
    items: [],
    bytes: 0,
    error: null,
  })
  const [restoringId, setRestoringId] = useState<string | null>(null)
  useEffect(() => {
    if (sheetSpec?.kind !== 'trash') return
    let alive = true
    setTrash({ loading: true, items: [], bytes: 0, error: null })
    fetchTrash()
      .then((r) => {
        if (alive) setTrash({ loading: false, items: r.items, bytes: r.bytes, error: null })
      })
      .catch((e: unknown) => {
        // 失败要**看得见**：静默留一个"回收站是空的"会把一次读失败说成"你没有东西"。
        if (alive) setTrash({ loading: false, items: [], bytes: 0, error: String((e as Error)?.message ?? e) })
      })
    return () => {
      alive = false
    }
  }, [sheetSpec])

  /**
   * 「隐藏此目录」。写的是**完整 cwd**（`prefs.hiddenCwds`），不是 basename——
   * 行里显示的是 basename，但两个同名目录在不同路径下是两个目录（与 PC 侧
   * `Sidebar` 的 `prefsApi.hideCwd(cwd)` 同一个入参）。
   *
   * `leave`：隐藏的正是**当前打开的那个目录**时，这一页已经不该在了（它的记录全被隐藏）
   * ——与 PC 侧"删掉当前正看着的那条 → 离开详情页"是同一条处置。
   */
  const hideCwd = useCallback(
    (cwd: string, label: string, leave: boolean) => {
      closeSheet()
      if (!cwd) {
        showToast('这条记录没有 cwd，无法隐藏')
        return
      }
      prefsApi.hideCwd(cwd)
      showToast(`已隐藏：${label}`)
      if (leave) navigate('/')
    },
    [closeSheet, navigate, prefsApi, showToast],
  )

  /**
   * 「删除这条记录…」。删的是**当前详情页那条**时，成功之后离开这一页——它马上就不存在了，
   * 留在原地只会看到一条读不到详情的记录（PC 侧 `App.tsx` 的同一处置）。
   * ⚠️ **只有真的删成了才导航**：`confirmAndDelete` 的返回值就是为这个存在的
   * （取消确认框、请求失败都是 `false`）。
   */
  const deleteJobAndLeave = useCallback(
    (job: Job) => {
      void deleteApi.confirmAndDelete(job).then((deleted) => {
        if (deleted && job.id === selectedJob?.id) navigate('/')
      })
    },
    [deleteApi, navigate, selectedJob],
  )

  const openWsMenu = useCallback((row: Pick<WsRow, 'folder' | 'cwd'>) => {
    setSheetSpec({ kind: 'ws', from: 'home', folder: row.folder, cwd: row.cwd })
  }, [])
  const openWsPageMenu = useCallback(() => {
    // cwd 取**与 `#m-ws-cwd` 同一个来源**（`buildWsPageProps` 里的 `last?.cwd ?? ''`）——
    // 两处各取一次会让"菜单隐藏的目录"与"页上显示的那条路径"可能不是同一个。
    const cwd = wsSel ? (latestJobOf(visibleJobs, wsSel)?.cwd ?? '') : ''
    setSheetSpec({ kind: 'ws', from: 'wsPage', folder: wsSel ?? '', cwd })
  }, [visibleJobs, wsSel])
  const openJobMenu = useCallback(() => {
    if (selectedJob) setSheetSpec({ kind: 'job', id: selectedJob.id })
  }, [selectedJob])

  const openJob = useCallback(
    (id: string) => {
      const url = jobUrl(displayJobs, id)
      // ⚠️ `jobUrl` 返回 null 是语义的一部分（"列表里还没有这条"）——那时**不动 URL**，
      // 等轮询把记录带进来再自愈（`lib/route.ts` 的注释）。
      if (url) navigate(url)
    },
    [displayJobs, navigate],
  )

  // ── 首页：进行中 ─────────────────────────────────────────────────────────
  const activeList = useMemo(() => {
    const { running, queued } = activeJobs(displayJobs, now)
    return [...running, ...queued]
  }, [displayJobs, now])
  const activeIds = useMemo(() => activeList.map((j) => j.id), [activeList])
  const activeEnvelopes = useActiveEnvelopes(activeIds)

  const activeCards: ActiveCardProps[] = activeList.map((j) => {
    const envs = activeEnvelopes[j.id] ?? []
    return {
      job: j,
      // 🔴 v2 的 m18：乐观行带 `pending: true`（`optimisticJob` 建的），`statusVisual` 因此
      // 给「提交中」而不是「无状态」。这里**不要**另写一份文案。
      visual: jobVisual(j, now),
      miniSteps: stageBar({ envelopes: envs, status: statusOf(j), nowMs: now, stale: isStale(j, now), finishedAtMs: j.finishedAt }).steps,
      progressLine: progressLineOf(j, envs, now, j.id === selected ? log.buffer.lines.length : null),
      now,
      onSelect: openJob,
    }
  })

  // ── 首页：项目 / 目录 / 最近 ──────────────────────────────────────────────
  /**
   * 目录分组 + 排序（设计稿 v2 `:359-361`）。
   *
   * 🔴 **判据全部来自 `lib/side-sort.ts`**（与 PC 侧**共用同一份**）：分桶、目录顺序、
   * 平铺时"所有目录进一个组"、行内项目名、组内首行不画上边框。这里只负责把桶映射成要渲染的行。
   *
   * ⚠️ 判据里那两处与 PC 的差别是**设计稿本身就这么写的**，不是我漏抄：
   * - 移动端按 `folder`（basename）分桶、PC 按完整 `cwd`（同名目录在不同路径下要分开）；
   * - 移动端的顺序取自**全量** `displayJobs`、PC 取自**当前筛选后**的 `visible`
   *   （移动端没有状态筛选 chips）。
   */
  const projects: ProjectGroup[] = useMemo(() => {
    const buckets = orderedWorkspaces(visibleJobs, folderKey)
    for (const b of buckets) b.jobs.sort((a, b2) => (b2.startedAt || 0) - (a.startedAt || 0))
    const groups = groupByProject(buckets, (j) => j.project || UNKNOWN_PROJECT_LABEL, sideSort, UNKNOWN_PROJECT_LABEL)
    const showHead = showsGroupHead(sideSort)
    const showProject = showsProjectLine(sideSort)
    return groups.map((g) => {
      const rows: WsRow[] = g.buckets.map((b, i) => {
        const stats = workspaceStats(b.jobs)
        const latest = b.jobs[0]
        return {
          folder: b.key,
          cwd: latest.cwd || '',
          // 🔴 Q4：趋势条渲染**同一批 10 条里的最近 6 格**，而 successRate 仍按那 10 条算
          // ⇒ 只截 `trend` 的渲染长度，**不动** stats 里任何数字。
          stats: { ...stats, trend: stats.trend.slice(0, TREND_RENDER_SIZE) },
          visual: jobVisual(latest, now),
          lastAt: latest.lastEventAt ?? latest.lastEventAtMs ?? null,
          project: showProject ? g.project : null,
          borderless: isBorderlessRow(sideSort, i),
        }
      })
      return { project: g.project, showHead, count: g.buckets.reduce((n, b) => n + b.jobs.length, 0), rows }
    })
      // 🔴 丢掉**没有行**的组。平铺模式下 `groupByProject` 对空输入也会给出一个合成组
      // （`project: '__recent'`、`rows: []`），而 `HomeLists` 的判据是 `projects.length > 0`
      // ⇒ 那个空组会让首页渲染出「项目 · 工作目录 1 个项目」+ 一张空卡片。
      // 2026-09-15 之前到不了这里（`displayJobs` 要有内容才有组）；本轮「隐藏/删除」让
      // 它变成**一次点击就能到达**的状态（把唯一的那个项目隐藏掉即可），所以必须在这里收口
      // ——"空标题下面空着会被读成加载失败"是 `HomeLists` 文件头早就写下的判据。
      .filter((g) => g.rows.length > 0)
  }, [visibleJobs, now, sideSort])

  const recent: RecentRow[] = useMemo(() => {
    // ⚠️ 第二轮之前这里会先按 `wsFilter` 过滤一遍（点目录行 = 只看它）——已随那条链删除。
    // 现在「最近」= `visibleJobs`（已隐藏/已删除的都不在里面）的前 `RECENT_SIZE` 条。
    return visibleJobs.slice(0, RECENT_SIZE).map((j) => ({ job: j, visual: jobVisual(j, now) }))
  }, [visibleJobs, now])

  /**
   * 引导卡（B3）：**没有进行中的构建**时出现（§5.2 的设计稿条件是 `noActive`，
   * 不是"没有任何记录"——有历史、只是此刻没在跑，也要教用户怎么发起下一轮）。
   * 命令 = 最近一条记录的 `command` + ` --open`；一条记录都没有时用设计稿的示例命令。
   */
  const guideCommand = `forge run ${(displayJobs.find((j) => (j.command?.length ?? 0) > 0)?.command ?? DEFAULT_GUIDE_CMD).join(' ')} --open`
  const guide =
    activeList.length === 0
      ? {
          command: guideCommand,
          onCopy: () =>
            void copy(guideCommand, { flash: '已复制', ok: '已复制命令', fail: '复制失败，请检查浏览器权限' }, showToast),
        }
      : null

  const lists: HomeListsMProps = {
    projects,
    sortMode: sideSort,
    onSort: setSideSort,
    recent,
    now,
    // 点目录行 = **进那一页**（设计稿 `:362` 的 `pick` 就是 setState 到 ws 视图 + `wsSel`）。
    // 旧契约里「再点一次取消过滤」的 toggle 语义整条删除——所以这里**没有**取反那一步。
    onPickWs: setWsSel,
    onSelect: openJob,
    onOpenWsMenu: openWsMenu,
    // 计数与「已隐藏」名单**同一个源**（`lib/hidden.ts` 的 `hiddenCount`）——与 PC 侧底栏
    // 那个数逐字同源，不是各算一遍。
    hiddenCount: hiddenCount(prefsApi.prefs),
    onOpenHidden: () => setSheetSpec({ kind: 'hidden' }),
    onOpenTrash: () => setSheetSpec({ kind: 'trash' }),
  }

  // ── 顶栏 ─────────────────────────────────────────────────────────────────
  const counts = countActive(displayJobs, now)
  const activeCount = counts.running + counts.queued
  const lastEventAtMs = useMemo(
    () => displayJobs.reduce((m, j) => Math.max(m, j.lastEventAt ?? j.lastEventAtMs ?? 0), 0),
    [displayJobs],
  )
  const onJob = route.job != null
  const notify = useNotify({ jobs: displayJobs, loaded: jobsLoaded, onOpenJob: openJob, toast: showToast })

  // ── 写操作可用性（与 PC 侧同一处判据；两份文案都是设计稿原文）──────────────
  const noHistory = listPhase === 'ready' && displayJobs.length === 0
  const writeBlockTitle: string | null = offline ? OFFLINE_WRITE_TITLE : noHistory ? NO_CWD_WRITE_TITLE : null
  const writeBlockNote: string | null = offline
    ? '与本机 forge 断开——写操作现在发不出去。请先在终端里重新跑一次 forge ui。'
    : noHistory
      ? '这台机器上还没有构建记录——先在任意工程目录跑一次 forge run，之后这里就能发起构建了。'
      : null

  // ── 取消：复用 `useCancel`（它带 30 秒未确认的重试提示与防重记账）───────────
  const [cancelOpen, setCancelOpen] = useState(false)
  const cancelAnswerRef = useRef<((ok: boolean) => void) | null>(null)
  /**
   * 把 PC 的"居中确认框"换成移动端的底部 sheet：`useCancel` 通过 `ask` 问
   * 「用户确认了吗」，这里把这个 promise 的**解决权交给 sheet 上那两颗按钮**。
   * ⇒ 30 秒未确认的重试提示、防重、失败后的常驻框全部照旧生效，不必在移动侧重写一遍。
   */
  const ask = useCallback(
    (_opts: ConfirmOptions) =>
      new Promise<boolean>((resolve) => {
        cancelAnswerRef.current = resolve
        setCancelOpen(true)
      }),
    [],
  )
  const cancel = useCancel({
    jobs: displayJobs,
    nowMs: now,
    ask,
    toast: showToast,
    onOutcome: (f) => {
      if (f) showToast(f.error)
    },
  })
  const [rerunBusy, setRerunBusy] = useState(false)

  // ── APK 一键安装：底部 sheet 只记"给哪个产物开的"，数据/提交都在 `InstallSheetM`
  //    自己的 `useInstallFlow` 里（同 PC 侧 `InstallDialog`，见该 hook 头部注释）────────
  const [installArtifact, setInstallArtifact] = useState<Artifact | null>(null)

  // ── 终端弹层 ─────────────────────────────────────────────────────────────
  const [term, setTerm] = useState<{ open: boolean; cwd: string; cmd: string; submitting: boolean; error: string | null }>(
    { open: false, cwd: '', cmd: '', submitting: false, error: null },
  )
  const [presets, setPresets] = useState<Presets | null>(null)
  useEffect(() => {
    if (!term.open || !term.cwd) return
    let alive = true
    fetchPresets(term.cwd)
      .then((p) => {
        if (alive) setPresets(p)
      })
      .catch((e: unknown) => {
        // 服务端那句话（"这个目录没有 .forge/config.toml"）**原样给用户**——它就是指引。
        if (alive) setTerm((t) => ({ ...t, error: String((e as Error)?.message ?? e) }))
      })
    return () => {
      alive = false
    }
  }, [term.open, term.cwd])

  const cwds: CwdOption[] = useMemo(() => {
    const seen = new Map<string, string>()
    for (const j of displayJobs) {
      if (j.cwd && !seen.has(j.cwd)) seen.set(j.cwd, j.project || UNKNOWN_PROJECT_LABEL)
    }
    return [...seen].map(([cwd, project]) => ({ cwd, project }))
  }, [displayJobs])

  const cmds: MobileCmdOption[] = useMemo(() => {
    const history: MobileCmdOption[] = displayJobs
      .filter((j) => j.cwd === term.cwd && (j.command?.length ?? 0) > 0)
      .slice(0, 5)
      .map((j) => ({
        kind: 'history',
        id: j.id,
        command: j.command as string[],
        at: j.startedAt ?? null,
        durationMs: j.startedAt && j.finishedAt ? j.finishedAt - j.startedAt : null,
      }))
    const tasks: MobileCmdOption[] =
      presets && presets.cwd === term.cwd ? presets.tasks.map((t) => ({ kind: 'preset', id: t.name, task: t })) : []
    return [...history, ...tasks]
  }, [displayJobs, term.cwd, presets])

  // ── 动作 ─────────────────────────────────────────────────────────────────
  const submit = useCallback(
    async (body: { cwd: string; command?: string[]; task?: string }) => {
      if (writeBlockTitle != null) return
      if (offline) {
        showToast(OFFLINE_SUBMIT_TOAST)
        return
      }
      const row = optimisticJob(body, cwds.find((c) => c.cwd === body.cwd)?.project ?? null)
      setPendingRuns((prev) => [{ job: row, runId: null }, ...prev])
      setTerm((t) => ({ ...t, submitting: true, error: null }))
      setSelected(row.id)
      try {
        const r = await postBuild(body)
        if (r.ok) {
          const runId = typeof r.data.runId === 'string' ? r.data.runId : ''
          setPendingRuns((prev) => prev.map((p) => (p.job.id === row.id ? { ...p, runId, job: { ...p.job, id: runId || p.job.id } } : p)))
          setTerm({ open: false, cwd: body.cwd, cmd: '', submitting: false, error: null })
          if (runId) {
            const url = jobUrl([{ ...row, id: runId }, ...jobs], runId)
            if (url) navigate(url)
          }
          refreshJobs()
        } else {
          // 与 PC 侧逐字一致（`App.tsx` 的 `submitNewBuild`）：
          // ① 本地那行**保留**并标成失败（`status:'failed'` ⇒ 徽标说「提交失败」，不是"消失了"）；
          // ② 原因**原样**进框（框还开着，用户改完能再发）；③ 同时给一条 toast。
          // ⚠️ 用 `r.error` 而不是 `failureReasonFrom(r.status, …)`：`WriteResult` 的失败体
          // 已经被服务端解好成 `error`（人话）+ `stderr`（原始输出）两个字段，
          // 再拿 `text()` 去解一次只会把已经解好的东西重新拼错。
          setPendingRuns((prev) => prev.map((x) => (x.job.id === row.id ? { ...x, error: r.error, job: { ...x.job, status: 'failed' } } : x)))
          setTerm((t) => ({ ...t, submitting: false, error: r.error }))
          showToast('发起失败：' + r.error)
        }
      } catch (e) {
        const reason = String((e as Error)?.message ?? e)
        setPendingRuns((prev) => prev.map((x) => (x.job.id === row.id ? { ...x, error: reason, job: { ...x.job, status: 'failed' } } : x)))
        setTerm((t) => ({ ...t, submitting: false, error: `daemon 不可达：${reason}` }))
      }
    },
    [cwds, jobs, navigate, offline, refreshJobs, showToast, writeBlockTitle],
  )

  /** 重跑：命令只从 meta.json 读（前端不接受自由输入）。 */
  const rerun = useCallback(
    async (j: Job) => {
      if (writeBlockTitle != null || rerunBusy) return
      setRerunBusy(true)
      try {
        const r = await postRerun(j.id)
        if (r.ok) {
          showToast('已拉起，等列表刷新')
          refreshJobs()
        } else {
          showToast('发起失败：' + failureReasonFrom(r.status, await r.text()))
        }
      } catch (e) {
        showToast('发起失败（daemon 不可达？）：' + String((e as Error)?.message ?? e))
      } finally {
        setRerunBusy(false)
      }
    },
    [refreshJobs, rerunBusy, showToast, writeBlockTitle],
  )

  const openTermFor = useCallback(
    (j: Job | null) => {
      setTerm({
        open: true,
        cwd: j?.cwd || cwds[0]?.cwd || '',
        cmd: (j?.command ?? []).join(' '),
        submitting: false,
        error: null,
      })
    },
    [cwds],
  )

  const copyArtifactPath = useCallback(
    (a: Artifact) =>
      copy(a.localPath || '', { flash: '已复制', ok: '已复制产物路径', fail: '复制失败，请检查浏览器权限' }, showToast),
    [copy, showToast],
  )
  // 🔴 2026-09-20 待办把它从"只复制命令"升级成了真的执行 `adb install`——打开安装 sheet。
  // prop 名字/data-属性仍叫 `onCopyAdb`/`m-artifact-adb`（14 号 §5.5 验收基线钉的 id），
  // 名字保持不变是为了不打断那份历史 spec 与实现之间的可追溯性，但行为已经不是"复制"了。
  const openInstall = useCallback((a: Artifact) => setInstallArtifact(a), [])
  const downloadArtifact = useCallback((id: string, a: Artifact) => {
    // 下载端点的真相源是 `Artifact.index`（事件自身的 index，**不是数组下标**）。
    if (a.index == null) return
    // 用 `location.assign` 而不是 `window.open`：服务端对产物响应带 attachment，
    // 浏览器会**就地下载而不离开本页**；弹新窗在手机上容易被拦截器吞掉（点了没反应）。
    window.location.assign(`/api/jobs/${encodeURIComponent(id)}/artifacts/${a.index}`)
  }, [])

  const buildJobPage = (): JobPageMProps | null => {
    if (!selectedJob) return null
    return {
      head: {
        sel: selectedJob,
        // 徽标口径与 PC 侧一致：**事件流优先**（`meta` 是选中那一刻的快照，
        // 拿它会在构建进行中显示"没走完 + 还在脉冲"——2026-09-12 真构建实测）。
        visual: statusVisualOf(selectedJob, detail, envelopes),
        command: selectedJob.command ?? null,
        cmdOpen,
        now,
        steps: bar.steps,
        timings: bar.timings,
        // 失败段的错误码：**事件流优先**（`meta.errorCode` 是选中那一刻的快照，
        // 构建进行中时往往是空的），meta 兜底。两个都没有 ⇒ undefined（组件显示耗时，不编码）。
        errCode: failureInfo(envelopes)?.code || (typeof detail?.meta?.errorCode === 'string' ? detail.meta.errorCode : undefined),
        onToggleCmd: () => setCmdOpen((v) => !v),
      },
      cards: buildStatusCards({
        envelopes,
        artifacts: mergeArtifacts(detail?.artifacts, envelopes),
        sync: syncFiles,
        now,
        actionHint: typeof detail?.meta?.actionHint === 'string' ? detail.meta.actionHint : null,
        onJumpErr: () => {
          setFilter('e: ')
          setLogMax(true)
        },
        onCopyErr: () => {
          const f = failureInfo(envelopes)
          if (f) void copy(errorSummary(f), { flash: '已复制', ok: '已复制错误摘要', fail: '复制失败' }, showToast)
        },
        onCopyPath: (a) => void copyArtifactPath(a),
        onCopyAdb: (a) => openInstall(a),
        onDownload: (a) => downloadArtifact(selectedJob.id, a),
      }),
      log: {
        lines: log.buffer.lines,
        filter,
        follow,
        wrap: wrapLines,
        max: logMax,
        live: !terminal,
        // N2：空态文案要用的两个入参（`logEmptyText` 的四态必须四者不混）。
        // `status` 走 `jobStatusOf(...)`（**不是** `meta.status`——那是终态快照）；
        // `detailLoaded` 就是"详情拿到没"，构建刚提交时它还是个真实窗口。
        status: status,
        detailLoaded: !!detail,
        truncation: logTruncationInfo(Boolean(detail?.meta?.truncated), log.buffer.bufferTruncated),
        onFilter: setFilter,
        onToggleFollow: setFollow,
        onToggleWrap: setWrapLines,
        onToggleMax: setLogMax,
      },
      action: {
        canCancel: !terminal && !optimistic,
        cancelBusy: cancel.isPending(selectedJob.id),
        rerunBusy,
        writesDisabled: writeBlockTitle != null,
        writeBlockReason: writeBlockTitle,
        onCancel: () => void cancel.request(selectedJob.id),
        onRerun: () => void rerun(selectedJob),
        onTermHere: () => openTermFor(selectedJob),
        onOpenMenu: openJobMenu,
      },
      sections: buildSections({
        timings: bar.timings,
        sync: syncCompletedInfo(envelopes),
        syncFiles,
        envelopes,
        runnerName: selectedJob.runnerName,
        jobId: selectedJob.id,
        open: sectionOpen,
        onToggle: (key: string) => setSectionOpen((s) => ({ ...s, [key]: !s[key] })),
      }),
      cancelSheet: {
        open: cancelOpen,
        command: selectedJob.command ?? null,
        busy: cancel.isPending(selectedJob.id),
        onDismiss: () => {
          cancelAnswerRef.current?.(false)
          cancelAnswerRef.current = null
          setCancelOpen(false)
        },
        onConfirm: () => {
          cancelAnswerRef.current?.(true)
          cancelAnswerRef.current = null
          setCancelOpen(false)
        },
      },
      installSheet: {
        open: installArtifact != null,
        jobId: installArtifact != null ? selectedJob.id : null,
        artifact: installArtifact,
        onDismiss: () => setInstallArtifact(null),
        toast: showToast,
      },
    }
  }

  /**
   * ws 页的整份数据（**不在这一页时是 `null`**，不是"给个空对象"——那样外壳还得再判一次
   * "这个对象是不是真的在指某一页"）。判据全部在 `mobile/ws-model.ts`，这里是纯接线。
   *
   * ⚠️ 传 `visibleJobs`（已隐藏/已删除的不在里面）——这一页的记录行与首页列表行必须
   * **同一批**，否则会出现"首页说这个目录有 3 条、点进去只有 2 条"。
   */
  const ws =
    wsSel == null
      ? null
      : buildWsPageProps(visibleJobs, wsSel, now, {
          // 🔴 空守卫归**外壳**（设计稿 `:363` 的 `toast('没有可重打的记录')`）：
          // `buildWsPageProps` 只负责把"最近一条"交出来，不让它决定怎么提示用户。
          onRerun: (last) => {
            if (last) void rerun(last)
            else showToast('没有可重跑的记录')
          },
          // 「新构建」= 复用 job 页「在终端重跑」那同一个动作（`openTermFor` 自己处理 `null`：
          // 回退到 `cwds[0]`）⇒ cwd 与**上次命令**都被预填（设计稿 `:363` 的 `termCwd` + `termCmd`）。
          onNewBuild: openTermFor,
          onPickJob: openJob,
          onOpenMenu: openWsPageMenu,
        })

  // ── 「管理构建历史」的两层浮层（`HistoryLayerMProps`）────────────────────────
  //
  // 五处入口（首页目录行 / ws 页头 / 详情底栏 / 已隐藏 / 回收站）**共用一个 `ActionSheetM`**，
  // 差异只在这两个函数里收口（CLAUDE.md §67：同一个动作的 N 个调用点，形态必须一致——
  // 五份各写一遍的后果是"某个入口的触控高度/语义色和别处不一样"，而那没人会发现）。

  /** 回收站里还原一条（流程与那句话与 PC 侧 `TrashDialog.onRestore` 同一份）。 */
  const restoreFromTrash = useCallback(
    async (it: TrashItem) => {
      if (restoringId) return
      setRestoringId(it.id)
      try {
        const r = await restoreJob(it.id)
        if (r.ok) {
          // 🔴 **同时扣掉 `bytes`**：PC 上真机走查发现过这个缺陷——只摘 `items` 不扣总数，
          // 还原到"回收站是空的"之后脚注仍然写着上一条的体积，两个数字互相矛盾
          // （`TrashDialog` 那次修复的注释里记着）。
          setTrash((prev) => ({
            ...prev,
            items: prev.items.filter((x) => x.id !== it.id),
            bytes: Math.max(0, prev.bytes - it.bytes),
          }))
          showToast('已还原，记录重新出现在列表里')
          refreshJobs()
        } else {
          showToast('还原失败：' + r.error)
        }
      } finally {
        setRestoringId(null)
      }
    },
    [refreshJobs, restoringId, showToast],
  )

  const buildHistorySheet = (): ActionSheetMProps | null => {
    if (sheetSpec == null) return null

    if (sheetSpec.kind === 'ws') {
      const { folder, cwd, from } = sheetSpec
      return {
        // 标题只有目录名，完整 cwd 在下面那行 note 里——**两者都要**：只给 basename
        // 分不清同名目录，只给 cwd 又对不上用户点的那一行。
        title: folder || '这个目录',
        note: cwd || null,
        items: [
          {
            key: 'hide-cwd',
            label: '隐藏此目录',
            icon: 'hide',
            onSelect: () => hideCwd(cwd, folder, from === 'wsPage'),
          },
          {
            key: 'copy-path',
            label: '复制路径',
            icon: 'copy',
            // 没有 cwd 就明说，不做静默空操作：复制一个空串比复制失败更糟（用户以为复制到了）。
            disabled: !cwd,
            disabledReason: cwd ? null : '这条记录没有 cwd',
            onSelect: () => {
              closeSheet()
              void copy(cwd, { flash: '已复制路径', ok: '已复制路径', fail: '复制失败，请检查浏览器权限' }, showToast)
            },
          },
        ],
        onDismiss: closeSheet,
      }
    }

    if (sheetSpec.kind === 'job') {
      const job = displayJobs.find((j) => j.id === sheetSpec.id) ?? null
      if (!job) {
        // 菜单开着的时候这条被别处删掉了（另一个标签页/CLI）——如实说一句并关掉，
        // 而不是渲染一组点下去没有任何反应的键。
        return { title: null, note: '这条记录已经不在了', items: [], onDismiss: closeSheet }
      }
      // 状态口径与页面一致：选中的那条走**事件流优先**的 `status`（`meta` 是快照，
      // 拿它会让一条刚走完的构建看起来还在跑）；菜单本来就只为选中的那条开。
      const st = job.id === selectedJob?.id ? (status ?? statusOf(job)) : statusOf(job)
      // 🔴 判据是 `TERMINAL`（4 值）而**不是** `CONCLUDED_STATUSES`（5 值，多一个 `uncertain`）
      // ——后端 `is_terminal_status` 对 `uncertain` 回 false，用 5 值那套会让界面给一个
      // 服务端一定会 409 的删除键。PC 侧 `DetailHeader` 用的是同一个 `TERMINAL`。
      const canDelete = !job.optimistic && TERMINAL.has(st)
      const writesBlocked = writeBlockTitle != null
      return {
        title: '更多操作',
        items: [
          {
            key: 'copy-job-id',
            label: '复制 jobId',
            icon: 'copy',
            onSelect: () => {
              closeSheet()
              void copy(job.id, { flash: '已复制', ok: '已复制 jobId', fail: '复制失败' }, showToast)
            },
          },
          {
            key: 'copy-link',
            label: '复制进度链接',
            icon: 'copy',
            onSelect: () => {
              closeSheet()
              // 与 PC 侧 `DetailHeader` 的「复制此页链接」**同一个取值**（`window.location.href`）
              // ——此刻这一页就是这条构建的进度页，URL 里带着 jobId 与视图开关。
              void copy(
                window.location.href,
                { flash: '已复制链接', ok: '已复制此页链接', fail: '复制失败，请检查浏览器权限' },
                showToast,
              )
            },
          },
          {
            key: 'delete',
            label: '删除这条记录…',
            icon: 'delete',
            destructive: true,
            // 🔴 比 PC 侧**多**一条 `writesBlocked`：PC 那颗菜单长在页头，而移动端底部栏是
            // **唯一的写入口**（`ActionBarM` 契约里写死的那条不变量："断连时写操作不可用，
            // 且必须说明原因"）。少了它，断连时点删除只会得到一句"daemon 不可达"。
            disabled: writesBlocked || !canDelete,
            disabledReason: writesBlocked ? writeBlockTitle : canDelete ? null : '还在进行中，先取消再删',
            onSelect: () => {
              closeSheet()
              deleteJobAndLeave(job)
            },
          },
        ],
        onDismiss: closeSheet,
      }
    }

    if (sheetSpec.kind === 'hidden') {
      const { hiddenProjects, hiddenCwds } = prefsApi.prefs
      const items: ActionSheetItem[] = [
        ...hiddenProjects.map((p) => ({
          key: `project:${p}`,
          label: p,
          hint: '项目 · 恢复显示',
          onSelect: () => {
            prefsApi.unhideProject(p)
            showToast(`已恢复显示：${p}`)
          },
        })),
        ...hiddenCwds.map((c) => ({
          key: `cwd:${c}`,
          label: c,
          hint: '目录 · 恢复显示',
          onSelect: () => {
            prefsApi.unhideCwd(c)
            showToast(`已恢复显示：${c}`)
          },
        })),
      ]
      return {
        title: '已隐藏的项目与目录',
        // 空态必须**说出来**：什么都不写会与"这条列表没加载出来"同形。
        note: items.length === 0 ? '没有隐藏任何东西' : '点一行就恢复它',
        items,
        onDismiss: closeSheet,
      }
    }

    // 回收站：三种"没有内容"的原因分开说，不合并成一句"没有"（读失败 ≠ 真的空）。
    const note = trash.error
      ? `读取失败：${trash.error}`
      : trash.loading
        ? '正在读回收站…'
        : trash.items.length === 0
          ? '回收站是空的'
          : `${trash.items.length} 条 · 共 ${fmtBytes(trash.bytes)}`
    return {
      title: '回收站',
      note,
      items: trash.items.map((it) => ({
        key: `job:${it.id}`,
        label: fmtRemoteCommand(it.command ?? undefined) || it.id,
        hint: '恢复',
        icon: 'restore',
        busy: restoringId === it.id,
        onSelect: () => void restoreFromTrash(it),
      })),
      onDismiss: closeSheet,
    }
  }

  /** 删除确认。**文案全部来自 `useDeleteJob` 传进来的 `ConfirmOptions`**，这里只做搬运。 */
  const buildHistoryConfirm = (): ConfirmSheetMProps | null => {
    if (!deleteConfirm) return null
    return {
      title: deleteConfirm.title ?? '确认操作',
      message: deleteConfirm.message ?? '',
      confirmLabel: deleteConfirm.confirmLabel ?? '确定',
      cancelLabel: deleteConfirm.cancelLabel ?? null,
      tone: deleteConfirm.tone === 'destructive' ? 'destructive' : 'default',
      onDismiss: () => settleDelete(false),
      onConfirm: () => settleDelete(true),
    }
  }

  const history: HistoryLayerMProps = { sheet: buildHistorySheet(), confirm: buildHistoryConfirm() }

  return {
    // ws 优先于 job：两者同时成立只可能来自手写 URL（`?ws=` 只在 query 上、job 在 path 上），
    // 而设计稿的列表行点击是**显式** `setState({ view:'ws', wsSel })`（`:362`）⇒ 以 ws 为准。
    view: wsSel != null ? 'ws' : (onJob && selectedJob ? 'job' : 'home'),
    top: {
      title:
        onJob && selectedJob
          ? `${selectedJob.project || UNKNOWN_PROJECT_LABEL} · ${folderOf(selectedJob.cwd)}`
          : wsSel != null
            // 设计稿 `:389` 逐字：`isJob ? PROJ[j.folder]+' · '+j.folder : isWs ? … : 'forge 构建'`
            // ⇒ 与 job 页同一个形态。项目名取 `latestJobOf`，与页内顶部**同一个答案**，
            // 所以标题里的项目与页里记录的所属项目不可能打架。
            ? `${latestJobOf(displayJobs, wsSel)?.project || UNKNOWN_PROJECT_LABEL} · ${wsSel}`
            : en ? 'forge Build' : 'forge 构建',
      subtitle: mobileSubtitle({
        onJob,
        jobId: selectedJob?.id ?? null,
        offline,
        active: activeCount,
        lastEventAtMs,
        nowMs: now,
      }),
      live: activeCount > 0 || (onJob && !terminal),
      showBack: onJob || wsSel != null, // 设计稿 `:389`：`showBack: isJob || isWs`
      notifyOn: notify.enabled,
      onBack: () => navigate('/'),
      onToggleNotify: () => void notify.toggle(),
      onOpenTerm: () => openTermFor(selectedJob),
    },
    home: { active: activeCards, guide, lists },
    job: buildJobPage(),
    ws,
    term: {
      open: term.open,
      cwds,
      cmds,
      cwd: term.cwd,
      cmd: term.cmd,
      disabledReason: writeBlockNote,
      submitting: term.submitting,
      error: term.error,
      onClose: () => setTerm((t) => ({ ...t, open: false })),
      onPickCwd: (cwd: string) => setTerm((t) => ({ ...t, cwd, error: null })),
      onPickCmd: (opt: MobileCmdOption) =>
        setTerm((t) => ({ ...t, cmd: opt.kind === 'history' ? opt.command.join(' ') : opt.task.name })),
      onCopy: () => {
        void copy(
          `cd ${term.cwd} && forge run ${term.cmd} --open`,
          { flash: '已复制', ok: '已复制命令', fail: '复制失败，请检查浏览器权限' },
          showToast,
        )
      },
      onSubmit: (body) => void submit(body),
    },
    toast,
    history,
    // 排障整页要的三样（设计稿 §11.1 的移动端入口）。**只服务那一页**，与当前视图无关
    // ——首页顶栏点开时没有选中任何构建，进度页点开时那条就在列表里。
    hostname: health.hostname,
    version: health.version,
    cwdOfJob,
    /** `showToast` 是 `(text: string) => void`，而 `DiagDrawer` 要的形态多一个可选语气 —— 少参数可赋值，无需适配器。 */
    showToast,
  }
}

/**
 * 进度页徽标的口径（与 PC 侧 `JobHeadM` 的注释同源）。
 *
 * ⚠️ 这里**不能**直接用 `jobVisual(selectedJob)`：`selectedJob` 是**列表里**那条，
 * 它的 `status` 是 3 秒轮询的快照；而事件流晚 4~6 秒到达（真构建实测 +434.0s vs +439.7s），
 * 于是已经成功的构建会显示"还没走完 + 还在脉冲"。⇒ 用 `jobStatusOf`（事件流优先、meta 兜底）
 * 的事实配 `statusVisual` 的配色，`stale` 用 `staleOf` 的结论。
 */
function statusVisualOf(job: Job, detail: ReturnType<typeof useJobDetail>, envelopes: Envelope[]) {
  return statusVisual(jobStatusOf(detail, envelopes) ?? statusOf(job), { pending: !!job.pending, stale: false })
}
