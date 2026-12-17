import { useCallback, useEffect, useMemo, useRef, useState } from 'react'
import { postBuild, postRerun } from '@/lib/api'
import { jobUrl, projectSeg, withViewFlags } from '@/lib/route'
import { countActive, succeededDurationMs, workspaceStats } from '@/lib/status'
import { folderCohort } from '@/lib/dur-compare'
import { TopBar } from '@/components/TopBar'
import { OfflineBanner } from '@/components/OfflineBanner'
import { useConnection } from '@/hooks/useConnection'
import { NO_CWD_WRITE_TITLE, OFFLINE_SUBMIT_TOAST, OFFLINE_WRITE_TITLE, RECONNECTED_TOAST } from '@/lib/connection'
import { HelpPanel } from '@/components/HelpPanel'
import { DiagDrawer } from '@/components/DiagDrawer'
import { Dashboard } from '@/components/Dashboard'
import { NewBuildDialog } from '@/components/NewBuildDialog'
import { CleanupDialog } from '@/components/CleanupDialog'
import { HiddenManageDialog } from '@/components/HiddenManageDialog'
import { TrashDialog } from '@/components/TrashDialog'
import { Header } from '@/components/Header'
import { Sidebar, SidebarResizer, useSidebarWidth } from '@/components/Sidebar'
import { usePrefs } from '@/hooks/usePrefs'
import { useDeleteJob } from '@/hooks/useDeleteJob'
import { JobDetail } from '@/components/detail/JobDetail'
import { useConfirm, useToast } from '@/components/Feedback'
import { initialSelectedJob, useRoute, useUrlFlag } from '@/hooks/useRoute'
import { useViewportShell } from '@/hooks/useViewportShell'
import { MobileApp } from '@/mobile/MobileApp'
import { jobsPhase, useHealth, useJobDetail, useJobs, useRefreshJobs } from '@/hooks/useJobs'
import { useJobEvents } from '@/hooks/useJobEvents'
import { initialLogOffset, useJobLog } from '@/hooks/useJobLog'
import { fmtRemoteCommand } from '@/lib/format'
import type { Job } from '@/lib/types'
import { useNow } from '@/hooks/useNow'
import { useNotify } from '@/hooks/useNotify'
import { useCancel } from '@/hooks/useCancel'
import { postAttach, toActionFailure, type ActionFailure } from '@/lib/api'
import { failureReasonFrom } from '@/lib/api'
import { fetchHistoryUsage } from '@/lib/api'
import type { HistoryUsage } from '@/lib/types'
import { useI18n } from '@/i18n-react'
import { useModalOverflowSelftest } from '@/selftest/modal-overflow'

/**
 * 本机构建观察台。
 *
 * 架构一句话：**数据源只有 `~/.forge/history/<jobId>/` 三件套，UI 是它的只读投影**。
 * 三条数据通道（都在 hooks/ 里）：
 * - `useJobs`    —— 3s 轮询 `/api/jobs`（meta.json 的投影）
 * - `useJobEvents` —— SSE `/events?exclude=log`（概览时间线）
 * - `useJobLog`  —— SSE `/log?offset=`（日志，按字节偏移续传）
 * 外加诊断页的 `useDiag`（raw 一次拉全 + `?after=` 尾随）。
 *
 * 唯一的写操作是「重跑」，且**命令只从 meta.json 读**（客户端不接受自由输入）。
 */
/**
 * 前端乐观插入的一行（提交中 → 有 runId 后与服务端记录合并；失败则留着）。
 *
 * ⚠️ `runId` 只有在**成功**响应里才有（失败体只有 `error`/`exitCode`）——
 * 所以失败的行**永远不会被合并掉**，它就该留在列表里（"少一行"和"没发生过"同形）。
 */
interface PendingRun {
  job: Job
  runId: string | null
  /** 提交失败的原因（成功时为 undefined）。 */
  error?: string
}

/**
 * 应用根部：**按视口在 PC 外壳与移动外壳之间二选一**（14 号 §三）。
 *
 * 🔴 判据只有一处（`hooks/useViewportShell`，纯函数在 `lib/viewport.ts`）。组件里
 * **不要**再散写 `innerWidth` / `matchMedia`——两处判据一旦不一致，同一屏会一半按窄屏排、
 * 一半按宽屏排，而两边各自看都正常（14 号 §三 点名了这条）。
 *
 * 分流的**位置**也是设计的一部分：判定在最外层，所以窄屏时 **PC 那套 hooks 一个都不跑**
 * （3 秒轮询、选中那条的 SSE、侧栏宽度…）。若把它们留在 `App` 里、算完再 return 移动外壳
 * （绕"hooks 不能条件调用"），也能跑——但那会让手机白开一堆长连接，
 * 而"手机上多开几条流"在界面上完全看不出来。
 *
 * ⚠️ 两侧共用的是**数据层（`hooks/`）与判据层（`lib/`）**，不是组件：
 * 两端的信息架构不同（三栏 ⇄ 单列两级、对话框 ⇄ 底部 sheet），见 14 号 §一 的对照表。
 */
export function App({ selftest }: { selftest: string | null }) {
  const { isDesktop } = useViewportShell()
  return isDesktop ? <DesktopShell selftest={selftest} /> : <MobileApp />
}

/**
 * PC 外壳（M0 之前它就是 `App` 本体）。
 *
 * ⚠️ **只是改了名字，函数体一行未动**：导出名 `App` 与文件名都不变
 * （`main.tsx` 与全部页面级测试都按 `App` 来），这里剥出去的是"选哪套外壳"这一层。
 */
function DesktopShell({ selftest }: { selftest: string | null }) {
  const { t, raw } = useI18n()
  const { route, navigate } = useRoute()
  // 🔴 启动顺序即正确性（旧页面 2026-09-02 的修复）：先按 path 选中、再用 `?job=` 覆盖。
  // 反过来（?job= 先选、applyRoute 后跑）会让 deselect 分支把刚选好的清掉——确定性失效。
  const [selected, setSelected] = useState<string | null>(initialSelectedJob)
  // 两个视图开关由 URL 承载（`?log=max` / `?view=raw`）——详情页的视图状态，写进 URL 才能分享深链。
  const [logMaximized, setLogMaximized] = useUrlFlag('log', 'max')
  const [rawOpen, setRawOpen] = useUrlFlag('view', 'raw')
  const [helpOpen, setHelpOpen] = useState(false)
  /**
   * 「排障」抽屉（设计稿 §11）。三个入口共用同一个 state：
   * 顶栏（当前选中 job，可能没有）、详情 `⋯` 菜单（该 job）、失败卡按钮（该 job）。
   *
   * 🔴 **`diagJobId` 与 `selected` 分开存**：抽屉里那份"预选范围"应该在**打开那一刻**定下来。
   * 直接读 `selected` 的话，用户在抽屉开着时点侧栏另一条构建，抽屉里的范围会跟着变——
   * 而用户此刻并没有在操作抽屉（他可能在等上传跑完）。
   */
  const [diagJobId, setDiagJobId] = useState<string | null>(null)
  const [diagOpen, setDiagOpen] = useState(false)
  const openDiag = useCallback(
    (id: string | null) => {
      setDiagJobId(id)
      setDiagOpen(true)
    },
    [],
  )
  // 对话框：**同一时刻只有一个**（`#ui-modal` 是唯一 id，两个并存会让 Esc 与
  // `RawEventsOverlay` 的"对话框优先"判断失准）。用单一状态而不是三个布尔量。
  // `hidden`/`trash` 是「管理构建历史」MVP v1 新增的两个（都走同一套 `ModalShell`/Esc 优先级）。
  const [dlg, setDlg] = useState<'new' | 'clean' | 'hidden' | 'trash' | null>(null)
  /** 底栏要的真实占用（`/api/history/usage`）。清空到拿不到时退化成"只显示条数"。 */
  const [usage, setUsage] = useState<HistoryUsage | null>(null)
  // 乐观插入的本地记录（提交中 / 提交失败）。见 `submitNewBuild`。
  const [pendingRuns, setPendingRuns] = useState<PendingRun[]>([])
  const [newBuildBusy, setNewBuildBusy] = useState(false)
  const [newBuildError, setNewBuildError] = useState<string | null>(null)
  /**
   * 发起构建失败时的**原始输出**（服务端字段名仍是 `stderr`，为空时是 stdout 兜底）。
   * 🔴 单独留一份的理由：`error` 是拼好的人话，而"为什么失败"的机器细节只在原始输出里
   * （visual-qa M15 报的就是这一半：原因只留在对话框里、**没有地方能看到原始输出**）。
   * 与详情页的 `ActionErrorBox` 同一条口径——人话进正文、原始输出进可展开的那块。
   */
  const [newBuildRaw, setNewBuildRaw] = useState<string | null>(null)
  /** 侧栏「新构建」点进来时指定的目录（没有则用当前选中那条的目录）。 */
  const [newBuildCwd, setNewBuildCwd] = useState<string | null>(null)
  const now = useNow(1000)
  const toast = useToast()
  const confirm = useConfirm()
  // `?selftest=modal`：用**真实的**确认框跑一次"横向不撑破卡片"的判据（真浏览器量几何，
  // jsdom 看不见——理由与判据都写在 src/selftest/modal-overflow.ts）。
  useModalOverflowSelftest(selftest, confirm.ask)
  const { jobs, loaded: jobsLoaded, error: jobsFailed } = useJobs()
  // 列表相位（'还没拉到' / '拉不到' / '可以信这个列表'）——**空态判据必须用它**，
  // 不能用 `jobs.length === 0`：首帧就是 `[]`，那会让侧栏/总览在真实有几百条记录的机器上
  // 说「还没有工作目录 / 还没有构建记录」（daemon 拉不到时还会一直挂着）。
  const listPhase = jobsPhase({ loaded: jobsLoaded, error: jobsFailed })
  const health = useHealth()
  /**
   * 「与本机 forge 断开」（设计稿 §5.2 / visual-qa B3）：**唯一判据**在 `useConnection`
   * （探活 `/api/health` + 指数退避），这里只取结论。
   * ⚠️ `connected === null`（还没探过）**不算断开**——首帧就挂横幅会误报一次。
   */
  const connection = useConnection()
  const offline = connection.connected === false
  const refreshJobs = useRefreshJobs()
  /**
   * 恢复连接：设计稿要求给一句 toast，并重新拉一次列表。
   * ⚠️ 判据用"上一次是断的、这一次连上了"这个**沿**，不是 `connected === true`——
   * 后者在挂载那一次就会为真（那会给每个刚打开页面的用户弹一句"已重新连上"，而他从没断过）。
   */
  const wasOfflineRef = useRef(false)
  useEffect(() => {
    if (offline) {
      wasOfflineRef.current = true
      return
    }
    if (connection.connected && wasOfflineRef.current) {
      wasOfflineRef.current = false
      toast.show(raw(RECONNECTED_TOAST))
      refreshJobs()
    }
  }, [offline, connection.connected, toast, refreshJobs])
  const detail = useJobDetail(selected)
  const envelopes = useJobEvents(selected)
  // 同步进度（`SyncPanel`）与诊断（`useDiag` / `RawEventsOverlay`）**都归详情组件自己**
  // （`components/detail/JobDetail.tsx`）：它们各自要开自己的数据通道，放进外壳会让外壳
  // 为一个关着的覆盖层去拉全量事件流。外壳只负责路由、选中、URL、Esc 优先级这些**跨组件的顺序问题**。
  const log = useJobLog(selected, detail ? initialLogOffset(detail.buildLogBytes) : null)
  const { width, setWidth } = useSidebarWidth()
  const rerunInflight = useRef(false)
  /**
   * M16：`onRerun` 的异步期间为 true ⇒ 详情页「重跑」按钮禁用 + 文案「发起中…」。
   * 用 state 而不是像 `rerunInflight` 那样只用 ref：ref 变化**不触发渲染**，
   * 按钮就永远是「重跑」——而那正是 visual-qa 报的那一格（"点了没反应"）。
   */
  const [rerunPending, setRerunPending] = useState(false)
  const newBuildInflight = useRef(false)
  const localSeqRef = useRef(0)

  /**
   * 对话框要的两份派生数据，都来自 `/api/jobs`（**不额外发请求**）：
   * 已知的工作目录、以及每个目录最近用过的命令。
   */
  const cwds = useMemo(() => {
    const seen = new Map<string, { cwd: string; project: string }>()
    for (const j of jobs) {
      const cwd = j.cwd || ''
      if (!cwd || seen.has(cwd)) continue
      seen.set(cwd, { cwd, project: j.project || '' })
    }
    return [...seen.values()]
  }, [jobs])

  const historyOf = useCallback(
    (cwd: string) => {
      const out: Array<{ id: string; command: string[]; status: string; startedAt?: number | null }> = []
      const seen = new Set<string>()
      for (const j of jobs) {
        if ((j.cwd || '') !== cwd) continue
        const command = j.command || []
        const key = fmtRemoteCommand(command)
        if (!command.length || seen.has(key)) continue
        seen.add(key)
        out.push({ id: j.id, command, status: j.status || '', startedAt: j.startedAt })
        if (out.length >= 5) break
      }
      return out
    },
    [jobs],
  )

  /**
   * C3「本次耗时 vs 该目录平均」的输入（设计稿 v2 `:332` / `:621`）。
   *
   * 🔴 **桶键必须与侧栏那张卡**完全一致**（`components/Sidebar.tsx` 用完整 `cwd` 分桶）：
   * 换成目录名的话，`/x/A1_1` 与 `/y/A1_1` 会被合起来算平均，于是详情页说
   * 「比该目录平均慢 1 分钟」而侧栏那张卡上写的是「平均 4 分 12 秒」——
   * 两个数字都对、来自两个不同的集合，谁也不报错。
   *
   * 取不到这条 job（提交阶段就失败的、`/api/jobs` 还没刷新到的）⇒ `null` ⇒ 整行不渲染。
   * 时长只用 `succeededDurationMs`（**不是 succeeded 就是 null**），
   * 平均与样本数只用 `workspaceStats`（只算成功的、且已按 `TREND_SIZE` 那一批截断）。
   *
   * ⚠️ 用 `jobs`（服务端那份）而不是 `displayJobs`（多了乐观插入行）：两者算出来的
   * **数字完全相同**——乐观行既不是 succeeded 也不在"已有结论"的那一批里，进不了平均；
   * 而 `displayJobs` 在本组件里声明得更晚，在这里引用它是 TDZ（渲染期直接抛）。
   * 代价只是"提交返回 → B5 认领到真 job"那一秒里不显示这一行——**那一秒本来也没有耗时可比**。
   */
  const durCompare = useMemo(() => {
    if (!selected) return null
    const job = jobs.find((j) => j.id === selected)
    if (!job) return null
    const stats = workspaceStats(folderCohort(jobs, job, (j) => j.cwd || ''))
    return {
      durationMs: succeededDurationMs(job),
      folderAvgMs: stats.avgDurationMs,
      folderAvgSamples: stats.avgSamples,
    }
  }, [jobs, selected])

  // 路由 → 选中。popstate 与 pushState 都经过这里（useRoute 会同步 route state）。
  //
  // 🔴 **挂载那一帧必须跳过**（`skipFirstRouteEffectRef` 不是优化，是修一个真缺陷）：
  // `initialSelectedJob()` 已经按「query 覆盖 path」定好了初值，而挂载时这个 effect 会立刻
  // 用**只由 pathname 推出的** route 覆盖它——旧格式链接 `/?job=X` 的 pathname 是 `/`
  // ⇒ `route.job === null` ⇒ 无条件 `setSelected(null)`，把 URL 带来的选中清掉。
  // 影响面不是"旧格式"：`crates/forge-client/src/cli/ui.rs` 的 `build_link(port, Some(jobId))`
  // —— 也就是 `forge run` 提交后打印给用户的那条链接 —— 正是这个格式，用户点进来什么都不选中。
  //
  // ⚠️ 这条**旧页面 2026-09-02 修过一次**（当时的修法是调整"先 applyRoute 再 selectJob"的顺序），
  // 迁到 React 时我又踩了一遍，而 `hooks/useRoute.test.ts` 只断言了纯函数 `initialSelectedJob`，
  // 全绿——**判据必须落在页面级行为上**（`App.test.tsx` 里那条 `?job=` 用例就是为此）。
  const skipFirstRouteEffectRef = useRef(true)
  useEffect(() => {
    if (skipFirstRouteEffectRef.current) {
      skipFirstRouteEffectRef.current = false
      return
    }
    if (route.job) setSelected((prev) => (prev === route.job ? prev : route.job))
    else setSelected(null)
  }, [route])

  // URL 自愈：选中时 jobs 可能还没加载（项目名未知，URL 保持不动）——拿到 jobs 后
  // 把 URL 纠正成真实项目段。用 replaceState（原地改写）：pushState 会在历史里塞一条
  // 用户没去过的记录，后退要按两次还像没反应。
  // ⚠️ 走 `withViewFlags`：`navigate` 传的是纯 pathname，会把 `?log=max` / `?view=raw`
  // 一起丢掉 ⇒ 从 `/?job=X&log=max` 这种链接进来时，自愈那一刻就静默退出了全屏。
  useEffect(() => {
    if (!selected) return
    const want = jobUrl(jobs, selected)
    if (want && window.location.pathname !== want) navigate(withViewFlags(want), { replace: true })
  }, [jobs, selected, navigate])

  // 离开详情页（回到总览）时把两个视图开关摘掉。
  // 理由：它们**只对某一条构建有意义**。留在总览页的 URL 里，用户下一次点开别的 job
  // 会莫名其妙地直接全屏 / 弹出原始事件流——而"URL 说全屏、屏幕上也确实全屏"，
  // 从两边看都不算错。所以要在**离开**这一刻清掉（不是等到下次点进去才发现）。
  useEffect(() => {
    if (selected) return
    if (logMaximized) setLogMaximized(false)
    if (rawOpen) setRawOpen(false)
  }, [selected, logMaximized, rawOpen, setLogMaximized, setRawOpen])

  // Esc 优先级：**先关对话框，再退日志全屏**（顺序反了要按两次才关得掉确认框）。
  // 🔴 中间还有一级「原始事件流覆盖层」，但它**不在这里**：`RawEventsOverlay` 自己在
  // **capture 阶段**注册监听器并用 `stopImmediatePropagation` 拦住本处理器，
  // 结构上早于这里的冒泡阶段 ⇒ 在这里加一个 `if (rawOpen) …` 分支是**不可达的死代码**。
  // （那条链有它自己的回归测试：`RawEventsOverlay.test.tsx` 里"拦住外壳那一层"两条。）
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== 'Escape') return
      if (confirm.isOpen) {
        confirm.cancel()
        return
      }
      // 🔴 其它对话框（发起构建等）开着时**直接返回**：它们各自的 `ModalShell`
      // 靠 radix 的 `onOpenChange` 处理 Esc。不返回的话一次 Esc 会**同时**关掉对话框
      // 和退出日志全屏——两层一起动，用户看到的是"按一下退了两级"。
      if (dlg !== null) return
      // 抽屉自己那一层是 capture 阶段（`DiagDrawer` 内），走到这里说明它没开着。
      if (logMaximized) setLogMaximized(false)
    }
    window.addEventListener('keydown', onKey)
    return () => window.removeEventListener('keydown', onKey)
  }, [confirm.isOpen, confirm.cancel, dlg, logMaximized, setLogMaximized])

  const selectJob = useCallback(
    (id: string) => {
      if (selected === id) return
      setSelected(id)
      // 项目名未知时**不动 URL**——不落语义含糊的 `-/` 占位（refreshJobs 会自愈）。
      const u = jobUrl(jobs, id)
      // 保留视图开关：全屏看日志时点侧栏另一条构建，不该被静默踢出全屏。
      if (u) navigate(withViewFlags(u))
    },
    [selected, jobs, navigate],
  )

  const onRerun = async () => {
    if (!selected || rerunInflight.current) return
    rerunInflight.current = true
    try {
      const ok = await confirm.ask({ title: t('重跑构建'), message: t('用原命令在原目录重跑这次构建？'), confirmLabel: t('确认重跑') })
      if (!ok) return
      // 「发起中…」在**确认之后**才亮（与 `GroupBuildButton` 一致）：确认框还开着的时候
      // 什么都没发出，亮着会让人以为已经提交了。
      setRerunPending(true)
      const r = await postRerun(selected)
      if (r.ok) {
        toast.show(t('已拉起重跑，新的构建会出现在左侧列表'))
        refreshJobs()
      } else {
        // 🔴 **理由只能从服务端读，而且要按形态读**（2026-09-12 修的真缺陷）：
        // 这里原来是 `(await r.text())` 直接贴进 toast —— 而 `rerun` 的 409 有**两种体**：
        // `CwdMissing`（cwd 被删/移走）是 **JSON** `{"ok":false,"error":…}`，另两档是纯文本。
        // 原样贴的结果是把 `{"ok":false,…}` 展示给用户（visual-qa M16 复现的就是这条路径）。
        // 共享 reader `failureReasonFrom` 同时吃两种形态，与另两个消费点同一份实现。
        const reason = failureReasonFrom(r.status, await r.text())
        toast.show(`${t('重跑失败')}：${reason}`, 'error')
      }
    } catch (e) {
      toast.show(`${t('重跑失败')}：${e}`, 'error')
    } finally {
      rerunInflight.current = false
      setRerunPending(false)
    }
  }

  /**
   * 把「服务端列表」与「本地乐观插入的行」合起来。
   *
   * ⚠️ **不能让乐观行盖住服务端行**：同 id 时以服务端为准（那正是"被服务端记录覆盖"），
   * 所以合并规则是「服务端在前、乐观行里去掉与它同 id 的」。
   * 排序按 `startedAt` 倒序（乐观行的 startedAt 是提交那一刻，天然在最前）。
   *
   * 🔴 **这里的过滤与下面那条 effect 是两处重叠的防线**（§107）：随便去掉哪一个，
   * `App.test.tsx` 那条「乐观行被覆盖」的用例**都还是绿的**——另一个会顶上；
   * **两个一起去掉才红**（实测）。所以别把其中任何一个当"冗余"删掉：
   * 过滤管"渲染上不重复"，effect 管"状态不越积越多、且服务端记录消失后不会把旧乐观行翻出来"。
   */
  const displayJobs = useMemo(() => {
    const serverIds = new Set(jobs.map((j) => j.id))
    const extra = pendingRuns.filter((p) => !serverIds.has(p.job.id)).map((p) => p.job)
    return [...extra, ...jobs].sort((a, b) => (b.startedAt || 0) - (a.startedAt || 0))
  }, [jobs, pendingRuns])

  /** 「管理构建历史」MVP v1：隐藏偏好 + 单条删除/回收站/撤销——都只作用于侧栏（Dashboard
   * 总览页本轮未接，见 `HiddenManageDialog`/`useDeleteJob` 的范围说明）。 */
  const prefsApi = usePrefs()
  const deleteApi = useDeleteJob({ jobs: displayJobs, ask: confirm.ask, toast: toast.show, refreshJobs })

  /**
   * **写操作不可用的原因**（`null` = 可用）。一处算、往下传——三个消费者
   * （页头「发起构建」/ 侧栏「新构建·上次命令·清理」/ 两个对话框的提交键）各判一次，
   * 迟早会出现"按钮是灰的、对话框里却还能提交"这种自相矛盾，而这不会报任何错。
   *
   * 两种来源（设计稿 §5.2 的两个状态都要求"写按钮禁用"）：
   * 1. **与本机 forge 断开**——写端点必然失败，让用户点只会得到一句"daemon 不可达"；
   * 2. **这台机器上一条记录都没有**——发起构建要先选一个**已知的工作目录**，
   *    而 `cwds` 就是从记录里聚合来的 ⇒ 那时候对话框里一个目录都没有
   *    （`NewBuildDialog` 的 `#nb-no-cwd` 说的就是这个）。空态的三步引导第一步是命令行，正是为此。
   */
  const noHistory = listPhase === 'ready' && displayJobs.length === 0
  /** 断连时写按钮的 `title`（**设计稿原文**，逐字）。`null` = 写操作可用。 */
  /**
   * 🔴 m18：选中的这条**还没认领到真实 job**（详情头部据此说「提交中」，与侧栏一致）。
   *
   * **两个来源都要看**——只用一个会漏掉后半段窗口（qa 第三轮复验抓到的正是它）：
   * ```
   * ① pendingRuns 里还有它   → POST 刚回来、服务端列表还没那条记录
   * ② 列表里那条 pending=true → 响应已回来、URL 已是 sess_…、但还没 promote
   * ```
   * ⚠️ 为什么 ② 不能靠 `detail.meta.pending` 兜：**`pending` 是 `list_jobs` 现加的字段**，
   * 而 `job_detail` 返回的是 meta.json **原文**（里面没有它）⇒ 到了详情页那一边，
   * 这个事实**根本不存在**。而外壳手上正好有列表（每 3 秒轮询），所以由外壳补这一刀。
   */
  const selectedPending =
    pendingRuns.some((p) => p.job.id === selected) || (!!selected && jobs.some((j) => j.id === selected && j.pending))

  const writeBlockTitle: string | null = offline ? OFFLINE_WRITE_TITLE : noHistory ? NO_CWD_WRITE_TITLE : null
  /**
   * 对话框里**可见**的那行说明（比 title 长一点：那里有位置说清"为什么"与"下一步"）。
   * ⚠️ 与 `writeBlockTitle` 分开：title 是设计稿钉死的短句，塞不进解释；反过来对话框里
   * 只放一句"暂时不可用"也没告诉用户该做什么。
   */
  const writeBlockNote: string | null = offline
    ? '与本机 forge 断开——写操作现在发不出去。顶部横幅里有「forge ui」按钮，可以复制命令把它重新拉起来。'
    : noHistory
      ? '这台机器上还没有构建记录——先在任意工程目录跑一次 forge run，之后这里就能发起构建了。'
      : null

  /**
   * 合并：服务端出现同 id 的记录 ⇒ 丢掉本地那一行（**以服务端为准**）。
   * 提交失败的乐观行**没有 runId**（失败体里没有这个字段），永远不会被合并掉——
   * 它按设计留在列表里（少一行和没发生过同形）。
   *
   * 🔴 与 `displayJobs` 里那条过滤**重叠**（§107），别单独删：只去掉这一条，
   * 那条用例仍然绿（渲染层的过滤会顶上），而去掉两条才会红。两条各有各的活：
   * 这条防止 `pendingRuns` 越积越多，也防止"服务端记录消失后把旧乐观行翻出来"。
   */
  useEffect(() => {
    setPendingRuns((prev) => {
      if (!prev.length) return prev
      const ids = new Set(jobs.map((j) => j.id))
      // 🔴 除了"同 id"，还要认 `invocationId`：pending 目录被 promote 之后目录名从
      // `sess_…` 变成 `job_…` —— 只按 id 比的话，本地那一行会**永远留着**（屏幕上两行同一次构建）。
      const invocations = new Set(jobs.map((j) => j.invocationId).filter((v): v is string => !!v))
      const kept = prev.filter((p) => !(p.runId && (ids.has(p.runId) || invocations.has(p.runId))))
      return kept.length === prev.length ? prev : kept
    })
  }, [jobs])

  /**
   * 🔴 **B5：把预分配 runId 的选中认领到真实 jobId 上**（visual-qa 真机复现的 blocker）。
   *
   * 提交成功后我们立刻用 `POST /api/builds` 返回的 **runId（`sess_…`）** 选中详情页——
   * 那是 pending 目录的名字。构建 promote 之后服务端把它挪进 `history/<job_…>/`，
   * 那条记录的 id 就变成真 jobId，**而 `sess_…` 与 `job_…` 之间唯一的桥梁是 `meta.invocationId`**。
   * 没有这一步：详情页永远停在 `sess_…` 上——`useJobDetail` 是一次性拉取（不轮询），
   * 于是徽标停在「无状态」、日志永远空的，而侧栏那行早已变绿；用户只能自己点侧栏切过去。
   * ⚠️ 判据用 `id !== selected` 排掉"本来就选中真 job"的情形（否则会自己覆盖自己）。
   */
  useEffect(() => {
    if (!selected) return
    const promoted = jobs.find((j) => j.id !== selected && j.invocationId === selected)
    if (promoted) setSelected(promoted.id)
  }, [jobs, selected])

  /** 发起构建：乐观插入 → POST → 按 runId 就位（成功）或改「提交失败」（失败）。 */
  const submitNewBuild = async (body: { cwd: string; command?: string[]; task?: string }) => {
    if (newBuildInflight.current) return
    // 断连时的兜底（设计稿：toast「本机 forge 未连接，暂时不能发起」）。
    // 正常路径上按钮已禁用；这条防的是"禁用之前的那一瞬间"与程序化触发——
    // 那时候发出去只会得到一个 ECONNREFUSED，用户看到的是一句他无法理解的报错。
    if (offline) {
      toast.show(raw(OFFLINE_SUBMIT_TOAST), 'error')
      return
    }
    newBuildInflight.current = true
    setNewBuildBusy(true)
    setNewBuildError(null)

    const localId = `local_${++localSeqRef.current}`
    const project = cwds.find((c) => c.cwd === body.cwd)?.project || null
    const optimistic: Job = {
      id: localId,
      optimistic: true,
      // `pending: true` + 没有 status ⇒ `statusVisual` 给「提交中」（阶段 1 就铺好的语义）。
      pending: true,
      cwd: body.cwd,
      project,
      command: body.command ?? null,
      startedAt: Date.now(),
      lastEventAt: Date.now(),
    }
    setPendingRuns((prev) => [{ job: optimistic, runId: null }, ...prev])
    setSelected(localId)

    try {
      const r = await postBuild(body)
      if (r.ok) {
        const runId = typeof r.data.runId === 'string' ? r.data.runId : ''
        setPendingRuns((prev) =>
          prev.map((p) => (p.job.id === localId ? { ...p, runId, job: { ...p.job, id: runId || p.job.id } } : p)),
        )
        if (runId) setSelected((cur) => (cur === localId ? runId : cur))
        setDlg(null)
        toast.show(t('已提交，新记录会出现在左栏并自动选中'))
        refreshJobs()
      } else {
        // 该行改成「提交失败」**保留**；原因同时进 toast 与对话框（用户要就地改）。
        setPendingRuns((prev) =>
          prev.map((p) => (p.job.id === localId ? { ...p, error: r.error, job: { ...p.job, status: 'failed' } } : p)),
        )
        setNewBuildError(r.error)
        setNewBuildRaw(r.stderr ?? null)
        toast.show(`${t('发起失败')}：${r.error}`, 'error')
      }
    } catch (e) {
      const reason = String((e as Error)?.message ?? e)
      setPendingRuns((prev) =>
        prev.map((p) => (p.job.id === localId ? { ...p, error: reason, job: { ...p.job, status: 'failed' } } : p)),
      )
      setNewBuildError(reason)
      setNewBuildRaw(null)
        toast.show(`${t('发起失败（daemon 不可达？）')}：${reason}`, 'error')
    } finally {
      newBuildInflight.current = false
      setNewBuildBusy(false)
    }
  }

  /**
   * 完成通知。`onOpenJob` 直接复用 `selectJob`——点通知就回到那条构建的深链。
   * ⚠️ 只在**页面不可见**时发（见 `useNotify` 的注释）。
   */
  const notify = useNotify({
    jobs: displayJobs,
    // ⚠️ 传的是**服务端列表**的加载标志（`displayJobs` 里还混着本地乐观行）：
    // 它回答的正是"我们已经看过一次真实列表了吗"——首帧的 `[]` 不算看过。
    loaded: jobsLoaded,
    onOpenJob: selectJob,
    toast: toast.show,
  })

  /**
   * 取消 / 重新接上。
   * ⚠️ `cancel` 只管**按钮**：`cancelPending` 不会把任何 job 的状态改成 canceled
   * （那条路的唯一来源是服务端终态），所以"中间态不伪造"在这里是结构性的。
   */
  /**
   * 上一次「取消 / 重新接上」的失败，**常驻**在详情页里（toast 1.8 秒就消失，而
   * `stderr` 那种原始机器码必须有个能停留、**可发现**的入口——见 `api.ActionFailure`）。
   * 下一次成功、切换 job、或用户点关闭时清掉。
   */
  const [actionError, setActionError] = useState<ActionFailure | null>(null)
  // 换 job 就清掉：那条错误属于上一个构建，留着会让人以为当前这条也出了问题。
  useEffect(() => {
    setActionError(null)
  }, [selected])

  const cancel = useCancel({
    jobs: displayJobs,
    nowMs: now,
    ask: confirm.ask,
    toast: toast.show,
    onOutcome: setActionError,
  })

  const onAttach = useCallback(async () => {
    if (!selected) return
    const r = await postAttach(selected)
    if (r.ok) {
      setActionError(null)
      toast.show(t('已发起重新接上，后续输出会继续写到这条记录里'))
    }
    // ⚠️ attach 一个**已取消/已失败**的构建时，命令会跑起来并自己报 `RemoteFailure`——
    // 那时 `exitCode` 有值，文案要说明"是它拒绝了这个操作"，而不是笼统的"失败"。
    // 原始 `stderr` 交给常驻框（toast 1.8 秒就没了）。
    else {
      const f = toActionFailure(r, '接上')
      setActionError(f)
      toast.show(f.error, 'error')
    }
  }, [selected, toast])

  // 历史占用：进页面拉一次、清理之后刷新。拉不到就保持 null（底栏退化成只显示条数，
  // **不显示 0**——"占用 0"和"没查到"在界面上长得一样，而前者会让用户以为不用清理）。
  const reloadUsage = useCallback(() => {
    fetchHistoryUsage()
      .then(setUsage)
      .catch(() => setUsage(null))
  }, [])
  useEffect(() => {
    reloadUsage()
  }, [reloadUsage])

  // 顶部「最后一条事件」：取信封 recvAtMs 与列表里 lastEventAt 的较大者（见 Header 注释）。
  const lastEnv = envelopes.length ? envelopes[envelopes.length - 1] : null
  const snap = jobs.find((j) => j.id === selected)?.lastEventAt || 0
  const lastEventAt = Math.max(lastEnv?.recvAtMs || 0, snap as number)

  // 版式分层（照 manager/web 的 `src/components/layout.tsx:61`：页面 `bg-zinc-50` + 面板 `bg-white`）：
  // 页面底 `bg-muted`、面板（Header/侧栏/命令行条/标签栏/卡片）留白。shadcn 中性灰下
  // `--background` 与 `--card` 同为纯白，只靠描边分层会让"页面底/面板"糊成一片
  // （识图反馈"信息层级略糊"）。⚠️ 用 `bg-muted` 满值，别用 `bg-muted/30`——
  // 那是 97% 亮度色叠 30% 到白底上 ≈ 99%，肉眼等于没改。
  // 顶栏「N 个构建进行中 · M 个排队」。口径（含三个刻意排除）在 lib/status.ts 的 countActive。
  const { running, queued } = countActive(displayJobs, now)

  return (
    <div className="flex h-screen flex-col bg-muted text-foreground">
      <TopBar
        hostname={health.hostname}
        running={running}
        queued={queued}
        countsReady={listPhase === 'ready'}
        helpOpen={helpOpen}
        onToggleHelp={() => setHelpOpen((v) => !v)}
        // 顶栏入口：**不依赖具体记录也能用**，带上当前选中那条（可能为 null）。
        onOpenDiag={() => openDiag(selected)}
      />
      {/* 断开横幅：放在顶栏与页头之间（设计稿的"顶部横幅"）。
          数据**不清空**——`useJobs` 的粘性 `loaded` 就是为此，横幅负责说明"这些是断开前的"。 */}
      <Header
        version={health.version}
        lastEventAt={lastEventAt}
        now={now}
        offline={offline}
        writesDisabled={writeBlockTitle != null}
        writeTitle={writeBlockTitle}
        active={running + queued}
        listEmpty={noHistory}
        onHome={() => navigate('/')}
        // 只 navigate 就够了：标签页已经删掉，「总览」= 回到 `/`（选中由路由 effect 清空，
        // 两个视图开关由上面那条"离开详情页"的 effect 摘掉）。
        onOverview={() => navigate('/')}
        overviewActive={!selected}
        onNewBuild={() => {
          setNewBuildError(null)
          setNewBuildRaw(null)
          setDlg('new')
        }}
        notifyEnabled={notify.enabled}
        onToggleNotify={() => void notify.toggle()}
      />
      {/* 横幅在**页头正下方**（设计稿原文）。放 Header 之前会盖住"最后一条事件"那枚徽标，
          而断连时那枚徽标正好改说「离线 · 数据截至 …」——两条信息要在同一屏上都被看到。 */}
      {offline ? (
        <OfflineBanner
          nextProbeMs={connection.nextProbeMs}
          probing={connection.probing}
          onRetry={connection.probeNow}
          toast={toast.show}
        />
      ) : null}
      <div className="flex min-h-0 flex-1">
        <Sidebar
          jobs={displayJobs}
          phase={listPhase}
          routeProject={route.project}
          selected={selected}
          width={width}
          now={now}
          onSelect={selectJob}
          onProject={(p) => navigate(`/${projectSeg(p)}`)}
          ask={confirm.ask}
          toast={toast.show}
          refreshJobs={refreshJobs}
          onNewBuild={(cwd) => {
            setNewBuildError(null)
            setNewBuildRaw(null)
            setNewBuildCwd(cwd)
            setDlg('new')
          }}
          usage={usage}
          onCleanup={() => setDlg('clean')}
          writesDisabled={writeBlockTitle != null}
          writeBlockReason={writeBlockTitle}
          prefsApi={prefsApi}
          deletedIds={deleteApi.deletedIds}
          onDeleteJob={deleteApi.confirmAndDelete}
          onOpenHidden={() => setDlg('hidden')}
          onOpenTrash={() => setDlg('trash')}
        />
        <SidebarResizer width={width} setWidth={setWidth} />
        {/* 路由分流（设计稿 §1）：`/` 是总览页，`/:project/:jobId` 是详情页。
            判据用 `selected`（而不是 pathname）：`/?job=<id>` 这种旧格式的 pathname 就是 `/`，
            按 pathname 分流会让 `forge run` 打印的那条链接落进总览页——**「选中了但显示总览」
            看起来完全正常**，只有真正点进去的人才知道坏了。
            详情页整体是 `components/detail/JobDetail.tsx`（无标签页版式：日志是主体、
            阶段条与检查器在右侧；同步面板与原始事件流覆盖层都在它内部）。 */}
        {selected ? (
          <section id="detail" className="flex min-h-0 min-w-0 flex-1 flex-col">
            <JobDetail
              selected={selected}
              detail={detail}
              envelopes={envelopes}
              log={log}
              now={now}
              logMaximized={logMaximized}
              onToggleLogMaximized={setLogMaximized}
              rawOpen={rawOpen}
              onToggleRaw={setRawOpen}
              pendingRun={selectedPending}
              onRerun={onRerun}
              rerunPending={rerunPending}
              writesDisabled={writeBlockTitle != null}
              writeBlockReason={writeBlockTitle}
              // 「改命令重跑」= 打开发起构建对话框。**不需要传目录**：对话框的 `defaultCwd`
              // 本来就是「当前选中那条的 cwd」（见下面 NewBuildDialog 的 props），
              // 命令则由 `historyOf(cwd)` 预填 —— 与「改命令重跑」要的语义正好同一个。
              onCustomRerun={() => setDlg('new')}
              onOpenDiag={() => openDiag(selected)}
              cancelPending={selected ? cancel.isPending(selected) : false}
              cancelUnconfirmed={selected ? cancel.isUnconfirmed(selected) : false}
              onCancel={() => void cancel.request(selected as string)}
              onAttach={() => void onAttach()}
              actionError={actionError}
              onDismissActionError={() => setActionError(null)}
              toast={toast.show}
              selftest={selftest}
              durCompare={durCompare}
              // 删掉「当前正看着的这条」之后要离开详情页——它马上就不存在了，留在
              // 这个 URL 上只会看到一条读不到详情的记录。只有**真的删成了**（未取消、
              // 未失败）才导航，`confirmAndDelete` 的返回值就是为这个存在的。
              onDeleteJob={() => {
                const job = displayJobs.find((j) => j.id === selected)
                if (!job) return
                void deleteApi.confirmAndDelete(job).then((deleted) => {
                  if (deleted) navigate('/')
                })
              }}
            />
          </section>
        ) : (
          <Dashboard jobs={displayJobs} phase={listPhase} now={now} onSelect={selectJob} usage={usage} toast={toast.show} />
        )}
        {/* 使用说明是**右侧一栏**（设计稿的 aside），不是覆盖层：开着它的时候日志/详情
            都还能看，用户是"边看说明边操作"，不是"读完再回来"。 */}
        <HelpPanel open={helpOpen} onClose={() => setHelpOpen(false)} />
      </div>
      <NewBuildDialog
        open={dlg === 'new'}
        onClose={() => setDlg(null)}
        cwds={cwds}
        defaultCwd={newBuildCwd ?? jobs.find((j) => j.id === selected)?.cwd ?? null}
        // 🔴 传**函数**而不是算好的数组（2026-09-12 真机复核发现预填恒为空：
        // 没选中任何构建时 `newBuildCwd ?? selectedJob.cwd` 是空 ⇒ 按空目录查历史必然是空）。
        // 目录是对话框自己的状态，"哪个目录 → 哪段历史"必须在它那里算。
        historyOf={historyOf}
        submitting={newBuildBusy}
        submitError={newBuildError}
        submitRaw={newBuildRaw}
        onSubmit={submitNewBuild}
        disabledReason={writeBlockNote}
      />
      <CleanupDialog
        open={dlg === 'clean'}
        onClose={() => setDlg(null)}
        onDone={() => reloadUsage()}
        toast={toast.show}
        disabledReason={writeBlockNote}
      />
      <HiddenManageDialog open={dlg === 'hidden'} onClose={() => setDlg(null)} prefsApi={prefsApi} />
      <TrashDialog open={dlg === 'trash'} onClose={() => setDlg(null)} toast={toast.show} refreshJobs={refreshJobs} />
      {/* 排障抽屉：读它要的那条记录的工作目录（自检要读的工程），来自列表而不是详情快照
          ——抽屉可能在详情页没打开时被点开（顶栏入口）。 */}
      <DiagDrawer
        open={diagOpen}
        jobId={diagJobId}
        hostname={health.hostname ?? null}
        version={health.version ?? null}
        cwd={jobs.find((j) => j.id === diagJobId)?.cwd ?? null}
        onClose={() => setDiagOpen(false)}
        toast={toast.show}
      />
      {toast.node}
      {confirm.node}
    </div>
  )
}
