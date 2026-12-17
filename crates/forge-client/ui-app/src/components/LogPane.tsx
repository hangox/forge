import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react'
import { ArrowDown, Maximize2, Minimize2, Search } from 'lucide-react'
import { ansiStats, highlightAnsiHtml } from '@/lib/ansi'
import { logTruncationInfo, shouldAutoScroll } from '@/lib/viewport'
import { decorateLogLine, firstErrorLineIndex, LOG_COLORS } from '@/lib/log-color'
import {
  domIndexUnderFilter,
  isTerminalStatus,
  jumpToBottomLabel,
  logCountLabel,
  logEmptyText,
  logTailOnlyInfo,
  matchLogLine,
} from '@/lib/log-view'
import type { LogBuffer } from '@/lib/log-buffer'
import type { Envelope, JobDetail } from '@/lib/types'
import { useI18n } from '@/i18n-react'
import { getLocale } from '@/i18n'
import { jobStatusOf } from '@/components/detail/derive'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { Switch } from '@/components/ui/switch'
import { useCopy } from './useCopy'

/**
 * 日志查看器（详情页主体）。
 *
 * ## 🔴 为什么这个组件**故意**不走 React 渲染日志行
 * 旧实现的教训写在案：1800 行突发时「每收一行 join 全量 + 全量 ANSI 解析 + 重建整个
 * DOM」是 O(n²)，页面 >90s 无响应（qa 实测）。React 的等价写法（每帧 diff 5000 个
 * 子元素）能不能扛住是另一场赌博，**而这里的判据是「主线程不卡」不是「能渲染完」**。
 *
 * 所以内容区由 React 只渲染一个空壳（`#log-lines`，**不传 children**），行由 effect 通过
 * `insertAdjacentHTML` 增量追加；只有三种情况做整体重绘：
 * ① 首次有内容（清掉占位符）；② 过滤条件变化；③ 缓冲发生裁剪（`trimSeq` 变化——
 * 否则增量 append 会从错的位移继续，日志"对了但少一段"且不报错）。
 * **过滤开启时也只追加命中的新行**（旧实现用 `|| filter` 把每一帧都变成整体重绘）。
 *
 * ## 🔴 滚动容器是 `#log-box` 本身（不是外层 `#pane-log`，也不是内容元素）
 * 旧缺陷：事件/几何全绑在内容元素上 ⇒ 用户滚离底部 120px，复选框仍是勾选态、暂停从未生效。
 * 换版式后又发现第二个形态：外层容器滚动时，"跳到底部"要把外层滚到底，而内容高度由内层决定
 * ——两层的 `scrollHeight` 不是一个数。现在**只有 `#log-box` 会滚**，`#pane-log` 只是布局容器
 * （`overflow-hidden`）。⚠️ 这条判据在 `App.test.tsx` 里钉着，改回去会红。
 *
 * ## `「实时接收中…」` 为什么不在命令式追加区里
 * 它由 React 渲染。若把它放进 `#log-lines`（命令式 append 的目标），
 * `insertAdjacentHTML('beforeend')` 会**追加到它后面**，指示器就跑到日志中间去了。
 * 所以它挂在 `#log-lines` 的**兄弟位置**（`#log-box` 的第二个孩子）。
 */
export function LogPane({
  buffer,
  version,
  detail,
  envelopes,
  visible,
  maximized,
  onToggleMaximize,
  enqueue,
  selftest,
  toast,
  jumpSignal = 0,
}: {
  buffer: LogBuffer
  version: number
  detail: JobDetail | null
  /**
   * 概览事件流。**只用来算状态**（`jobStatusOf`）——`detail.meta.status` 是选中那一刻的快照，
   * 拿它判"还会不会有日志"会让终态之后「实时接收中…」永远挂着（2026-09-12 真构建实测）。
   */
  envelopes: Envelope[]
  visible: boolean
  maximized: boolean
  onToggleMaximize: (next: boolean) => void
  enqueue: (line: string) => void
  selftest: string | null
  toast: (t: string, k?: 'info' | 'error') => void
  /**
   * 「跳到错误行」的**外部触发信号**（每次 +1 触发一次）。
   *
   * 为什么用信号而不是回调：失败诊断卡在详情头部，而"跳到哪一行"只有这里知道
   * （日志行的 DOM 与缓冲都在这层）。把 `jumpToError` 交出去会变成把内部 ref 暴露给外部；
   * 传一个计数器则**只传递"用户点了"这个事实**，怎么跳仍然只由这一处决定。
   * ⚠️ 保持可选：外部的调用点（App.tsx）还没换到这个版式，加必填参数会当场编译失败。
   */
  jumpSignal?: number
}) {
  const { t } = useI18n()
  const paneRef = useRef<HTMLDivElement | null>(null)
  const boxRef = useRef<HTMLDivElement | null>(null)
  /** 命令式追加的目标。**不要**往这里传 React children。 */
  const linesRef = useRef<HTMLDivElement | null>(null)
  const appendedRef = useRef(0)
  const liveRef = useRef(false)
  const trimSeqRef = useRef(-1)
  const filterRef = useRef('')
  const followRef = useRef(true)
  const [filter, setFilter] = useState('')
  const [follow, setFollow] = useState(true)
  const [wrapLines, setWrapLines] = useState(true)
  const [newLines, setNewLines] = useState(0)
  const [jumpHint, setJumpHint] = useState<string | null>(null)
  const { flash, copy } = useCopy()
  const buildLogPath = detail?.buildLogPath || ''
  // 口径唯一来源：`derive.ts` 的 `jobStatusOf`（事件流优先）。**不要**再写回 meta 快照。
  const status = jobStatusOf(detail, envelopes)
  // 日志还流不流：终态（含 uncertain = runner 失联）之后不会再有新行。
  const live = !isTerminalStatus(status)
  const info = logTruncationInfo(Boolean(detail?.meta?.truncated), buffer.bufferTruncated)
  const tailOnly = logTailOnlyInfo(detail?.buildLogBytes ?? 0)

  const matched = useMemo(() => {
    if (!filter) return buffer.lines.length
    let n = 0
    for (let i = 0; i < buffer.lines.length; i++) if (matchLogLine(buffer.lines[i] || '', filter)) n++
    return n
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [filter, version, buffer])

  const emptyText = logEmptyText({
    lineCount: buffer.lines.length,
    filter,
    matched,
    status,
    detailLoaded: !!detail,
  })

  // 空态什么时候显示：`logEmptyText` 只在"有行且没有过滤"时返回 null，其余都该显示；
  // 有行但过滤没命中也是空态（那时 `#log-lines` 会被 effect 清空）。
  const showEmpty = emptyText != null

  const stickToBottom = useCallback(() => {
    const box = boxRef.current
    if (box) box.scrollTop = box.scrollHeight
  }, [])

  /**
   * 跟随开关的唯一入口。`followRef` 与 state 必须一起改：
   * effect 里读 ref（不进依赖，否则每次开关都会重绘整段日志），UI 读 state。
   */
  const setFollowState = useCallback(
    (next: boolean) => {
      followRef.current = next
      setFollow(next)
      if (next) {
        setNewLines(0)
        stickToBottom()
      }
    },
    [stickToBottom],
  )

  /**
   * 一行的完整 HTML：**按行着色 → 警告词单独染色 → 最后才套过滤高亮**。
   *
   * 🔴 **顺序不能反**（D3-F1 真 bug，reviewer 发现的）：
   * `highlightAnsiHtml` 会把命中的文本包成 `<mark>…</mark>`。若先套高亮、再按
   * `warning:` 做字符串替换，当**过滤词恰好就是那个警告词本身**时（用户输入 `warning`），
   * 字符串里已经变成了 `<mark>warning</mark>:` ⇒ 替换找不到目标 ⇒ **两个效果互相拆散**，
   * 而 13 号明写要求"与过滤高亮叠加时不打断着色"。
   * 反过来先染词再高亮则两边都在：`<span style="color:#fbbf24"><mark>warning</mark>:</span>`。
   */
  const wrapLine = (html: string, needle: string, raw: string) => {
    const dec = decorateLogLine(raw, html)
    let inner = html
    if (dec.paint) {
      // ⚠️ 只染**第一次出现**的那处（它就是让这行成为警告的那处）。词里没有 HTML 特殊字符。
      inner = inner.replace(dec.paint, `<span style="color:${LOG_COLORS.warn}">${dec.paint}</span>`)
    }
    // 过滤高亮放在最后：它只改文本节点，不会拆掉上面那个 span（walk 进去改的是 span 里的文字）。
    if (needle) inner = highlightAnsiHtml(inner, needle)
    return `<div class="log-line"${dec.style ? ` style="${dec.style}"` : ''}>${inner}</div>`
  }

  // 渲染：见组件头注释的四条整体重绘条件（三条旧 + 过滤词变化）。
  useLayoutEffect(() => {
    const box = boxRef.current
    const lines = linesRef.current
    if (!box || !lines) return
    const trimmed = buffer.trimSeq !== trimSeqRef.current
    trimSeqRef.current = buffer.trimSeq
    const filterChanged = filterRef.current !== filter
    filterRef.current = filter

    if (buffer.rendered.length === 0) {
      // 空态文案**不在这里写**：它由 React 渲染（`#log-empty`），因为命令式这条路径只能设
      // textContent，没法给它居中/上色（m1）。这里只负责把追加区清空。
      if (lines.textContent !== '') lines.textContent = ''
      liveRef.current = false
      appendedRef.current = 0
      return
    }
    if (!liveRef.current || trimmed || filterChanged) {
      const parts: string[] = []
      for (let i = 0; i < buffer.rendered.length; i++) {
        const raw = buffer.lines[i] || ''
        if (!matchLogLine(raw, filter)) continue
        parts.push(wrapLine(buffer.rendered[i], filter, raw))
      }
      // 空串也要写进去（= 清空）：过滤没命中时 `#log-lines` 必须是空的，
      // 好让 React 那个占位块显示出来。
      lines.innerHTML = parts.join('')
      liveRef.current = true
      appendedRef.current = buffer.rendered.length
      if (followRef.current) stickToBottom()
      return
    }
    // 增量：只 append 这一帧新增的、**命中过滤词**的行（O(新增行)，不是 O(全量)）。
    const fresh: string[] = []
    for (let i = appendedRef.current; i < buffer.rendered.length; i++) {
      const raw = buffer.lines[i] || ''
      if (!matchLogLine(raw, filter)) continue
      fresh.push(wrapLine(buffer.rendered[i], '', raw))
    }
    appendedRef.current = buffer.rendered.length
    if (fresh.length) {
      // ⚠️ 这里**不再需要**"先清掉空态文案"：占位块已经不在 `#log-lines` 里了
      //（它在 React 那一侧），所以 append 不会排在它下面。
      lines.insertAdjacentHTML('beforeend', fresh.join(''))
      if (followRef.current) stickToBottom()
      else setNewLines((n) => n + fresh.length)
    }
    // ⚠️ emptyText / follow 故意不进依赖：它们变化时不需要重绘日志 DOM。
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [version, filter, buffer, emptyText])

  // 切回日志区、切换换行、进出全屏时补一次贴底（旧页面：切页后若本就跟随，要继续停在底部）。
  useLayoutEffect(() => {
    if (visible && followRef.current) stickToBottom()
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [visible, wrapLines, maximized])

  // 容器尺寸变化时重新贴底（只在跟随开着时挂）。
  useEffect(() => {
    if (!follow) return
    const box = boxRef.current
    if (!box || typeof ResizeObserver === 'undefined') return
    const ro = new ResizeObserver(() => {
      if (followRef.current) stickToBottom()
    })
    ro.observe(box)
    return () => ro.disconnect()
  }, [follow, stickToBottom])

  // 全屏时锁页面滚动（否则滚轮会带着背后的页面一起走）。
  useEffect(() => {
    if (!maximized) return
    const prev = document.body.style.overflow
    document.body.style.overflow = 'hidden'
    return () => {
      document.body.style.overflow = prev
    }
  }, [maximized])

  // 换 job 时清掉上一个 job 的跳转提示（它是**那一次**的结论，跨 job 留着会指向错的路径）。
  useEffect(() => {
    setJumpHint(null)
  }, [detail?.meta?.id])

  // 外部（失败诊断卡的「跳到错误行」）触发的跳转。初值 0 不触发。
  useEffect(() => {
    if (!jumpSignal) return
    jumpToError()
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [jumpSignal])

  // 🔴 真实滚动容器是 #log-box。滚离底部 >40px ⇒ 用户主动往上翻了，别抢他的位置。
  const onScroll = () => {
    const box = boxRef.current
    if (!box) return
    const distance = box.scrollHeight - box.scrollTop - box.clientHeight
    const next = shouldAutoScroll(distance)
    if (next !== followRef.current) setFollowState(next)
  }

  /** 跳到已加载范围内的第一条错误行；不在范围内就给提示和路径（不假装跳了）。 */
  const jumpToError = () => {
    const lines = linesRef.current
    const idx = firstErrorLineIndex(buffer.lines)
    if (idx == null) {
      setJumpHint(getLocale() === 'en-US' ? `No error line in the loaded logs. Full log: ${buildLogPath || 'local build.log'}` : `已加载的日志里没有错误行。完整日志：${buildLogPath || '本机 build.log'}`)
      return
    }
    const domIdx = domIndexUnderFilter(buffer.lines, idx, filter)
    const el = domIdx == null ? null : (lines?.children[domIdx] as HTMLElement | undefined)
    if (!el) {
      setJumpHint(
        filter
          ? t('这条错误行被当前过滤条件挡住了，清空过滤后再跳。')
          : getLocale() === 'en-US' ? `The error line is outside the loaded range. Full log: ${buildLogPath || 'local build.log'}` : `错误行不在已加载范围内。完整日志：${buildLogPath || '本机 build.log'}`,
      )
      return
    }
    setJumpHint(null)
    if (typeof el.scrollIntoView === 'function') el.scrollIntoView({ block: 'center' })
    const box = boxRef.current
    if (box) box.scrollTop = Math.max(0, el.offsetTop - box.clientHeight / 2)
    const prev = el.style.background
    el.style.background = 'rgb(251 191 36 / 0.28)'
    window.setTimeout(() => {
      el.style.background = prev
    }, 2000)
  }

  // ── `?selftest=render`：把 1000 行灌进**同一条处理路径**，输出机器可判读的 JSON ──
  //
  // 🔴 **判据在迁移时被修正过两次，理由必须读这里**（每一次都是 mutation 打出来的）：
  //
  // ① 旧判据 `calls < 50` **自相矛盾、永远给不出 true**——"每条新行解析一次"的正确实现
  //    就是 `calls === N === 1000`，而更差的实现只会更大。常数写小了一个数量级，
  //    两个方向都通不过 ⇒ 这个探针从上线起就没守过任何东西（实测它 `passes: false`）。
  // ② 第一版新判据 `flushCount ≤ 5 && calls ≤ 2N` 有两个毛病：
  //    - `flushCount ≤ 5` 在**有 SSE 同时在刷**时不成立（1500ms / 50ms 帧 ≈ 30 帧就是 30 次
  //      flush）⇒ 会假红；
  //    - `calls ≤ 2N` 抓不住"每帧把已累积的行全部重解析一遍"这个形态（它恰好是 2N）。
  // 现在只用一条判据，且**不用绝对常数**：`calls ≤ 1.5 × 已累积行数 + 50`
  //   - 正确实现：每行解析一次 ⇒ 比值 ≈ 1.0 ✓
  //   - "每帧全量重解析" ⇒ 比值 ≥ 2.0 ✗
  //   - 逐行重解析全部已累积行（旧页面的 O(n²)）⇒ 比值 ≈ N/2 ✗
  //   `已累积行数` 用 `buffer.lines.length`（= 本次灌的 N + 同时到达的 SSE 行），
  //   所以并发刷日志不会让它假红。flushCount / lastBatchSize 仍然输出，但**只作原始事实**，
  //   不参与判定（§㊺：结论旁必须有一段不经过判断逻辑的原始数字）。
  //
  // 🔴 改这里的阈值之前先跑一遍证据脚本（它会注入 mutation 再跑回来，**证明判据还有判别力**）：
  //     `bash crates/forge-client/ui-app/scripts/mutation-selftest-render.sh`
  //   ——这条指路必须留在这里：判据的历史（两次改写）和证伪方式写在同一个地方，
  //   下一个人改的时候才看得见（本仓库 §㊹：正确记录写在没人路过的地方等于没记）。
  useEffect(() => {
    if (selftest !== 'render') return
    const N = 1000
    const before = ansiStats.calls
    for (let i = 0; i < N; i++) enqueue(`LINE ${i} \x1b[31mred\x1b[0m`)
    const timer = window.setTimeout(() => {
      const calls = ansiStats.calls - before
      const totalLines = buffer.lines.length
      const budget = Math.round(totalLines * 1.5) + 50
      const present = (linesRef.current?.textContent ?? '').includes(`LINE ${N - 1}`)
      const result = {
        lines: N,
        ansiToHtmlCalls: calls,
        // 原始事实（不参与判定）：本次窗口内解析了多少行、最后一批多大、渲了几帧。
        totalLinesParsedInto: totalLines,
        budgetCalls: budget,
        callsPerLine: totalLines ? Number((calls / totalLines).toFixed(3)) : null,
        flushCount: buffer.flushCount,
        lastBatchSize: buffer.lastBatchSize,
        lastLineRendered: present,
        passes: calls <= budget && present && totalLines >= N,
        note: '判据：calls ≤ 1.5 × 已累积行数 + 50（即"每行平均解析不超过 1.5 次"）+ 最后一行确实渲染出来。旧判据 calls<50 自相矛盾（正确实现就是 calls≈N），已废弃。',
      }
      const el = document.createElement('pre')
      el.id = 'selftest-result'
      el.textContent = JSON.stringify(result, null, 2)
      document.body.appendChild(el)
    }, 1500)
    return () => window.clearTimeout(timer)
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [selftest])

  return (
    <div
      ref={paneRef}
      className={`pane flex min-h-0 flex-1 flex-col gap-2 overflow-hidden p-3 ${visible ? '' : 'hidden'}${maximized ? ' maximized z-40' : ''}`}
      id="pane-log"
    >
      {/* 工具栏：设计稿 §3 给的是**一行**（标题 12px/600、开关、过滤框 h26、按钮 h26/11px/400）。
          原先用了 flex-wrap + 14px 标题 + h28 按钮 ⇒ 1440 宽下折成两行、工具栏高 68px（设计 26px）。
          现在不换行：过滤框 `min-w-[110px] flex-[0_1_220px]`（设计稿的原值）、其余 `shrink-0`。
          ⚠️ 「跳到错误行」从这里**移走**了——设计稿的工具栏没有它，它在失败诊断卡里
          （`#card-jump-error`，通过 `jumpSignal` 驱动这里跳转）。 */}
      <div className="log-toolbar flex flex-nowrap items-center gap-2.5">
        <span className="shrink-0 text-xs font-semibold">{t('构建日志')}</span>
        <label className="flex items-center gap-1.5 text-xs text-muted-foreground" title="贴底跟随新日志；手动上翻超过 40px 自动暂停">
          {/* ⚠️ id 保持 `log-autoscroll`：E2E 与页面级断言都按它取这个开关（改 id 会让探针失效）。 */}
          <Switch id="log-autoscroll" checked={follow} onCheckedChange={setFollowState} />
          {t('跟随')}
        </label>
        <label className="flex items-center gap-1.5 text-xs text-muted-foreground" title="长行折行；关掉可保留 gradle 表格/堆栈缩进对齐">
          <Switch id="log-wrap" checked={wrapLines} onCheckedChange={setWrapLines} />
          {t('换行')}
        </label>
        <div className="relative min-w-[110px] flex-[0_1_220px]">
          <Search className="absolute top-1/2 left-2 size-3.5 -translate-y-1/2 text-muted-foreground" />
          <Input
            type="search"
            id="log-filter"
            placeholder={t('过滤（高亮匹配）')}
            aria-label={t('过滤日志')}
            value={filter}
            onChange={(e) => setFilter(e.target.value.trim())}
            // 设计稿：h26、圆角 6、Geist Mono 11px，**底色 `--background`**。
            // 🔴 三处的 `!` 不是风格问题：`Input` 基类自带 `bg-transparent … text-base md:text-sm
            // dark:bg-input/30`，而**同一条工具类冲突时胜负由生成样式表的顺序决定，不由 class 串里的位置决定**
            // ⇒ 光写 `text-[11px]` / 靠基类的 `bg-transparent` 会**静默失效**（visual-qa 实测到 14px、
            // 且深色下背景是一块可见的填充），而"class 写了"与"生效了"在代码里长得一模一样。
            //
            // ⚠️ 底色这一格我第一版修**错**了：我按"工具栏在 `#pane-log` 上、身后就是 `--background`"
            // 推的，于是写成 `bg-transparent!`。实测**身后那块并不是 `--background`**——
            // 面板自己带着色，浅色下是 rgb(245,245,245)（要 255,255,255）、深色下 rgb(38,38,38)（要 10,10,10）。
            // ⇒ 设计要的是**过滤框自己**填 `--background`，不是"透明地露出身后的色"；
            // **"透明"与"看起来像透明"是两回事，而它们在截图里几乎一样。**
            className="h-6.5 rounded-sm bg-background! pl-7 font-mono text-[11px]!"
          />
        </div>
        <span className="log-count shrink-0 text-[11px] tabular-nums text-muted-foreground" id="log-count">
          {logCountLabel(matched, buffer.lines.length, filter)}
        </span>
        <div className="ml-auto flex shrink-0 items-center gap-1.5">
          <Button
            type="button"
            variant="outline"
            size="sm"
            // `size="sm"` 给的是 `px-2.5`（10px）；设计稿要左内边距 8px。用 `!` 的理由同上。
            className="h-6.5 shrink-0 gap-1.5 rounded-sm pl-2! text-[11px] font-normal text-muted-foreground"
            id="log-path-copy"
            title={t('复制本机完整 build.log 路径')}
            disabled={!buildLogPath}
            onClick={() => copy(buildLogPath, { flash: '已复制路径', ok: '已复制产物路径', fail: '复制失败，请检查浏览器权限' }, toast)}
          >
            {flash ?? t('build.log 路径')}
          </Button>
          <Button
            type="button"
            variant="outline"
            size="sm"
            className="log-maximize h-6.5 shrink-0 gap-1.5 rounded-sm pl-2! text-[11px] font-normal text-muted-foreground"
            id="log-maximize"
            aria-pressed={maximized}
            title={maximized ? t('退出全屏（Esc 也可退出）') : t('页面内全屏（Esc 退出）')}
            onClick={() => onToggleMaximize(!maximized)}
          >
            {maximized ? <Minimize2 className="size-3" /> : <Maximize2 className="size-3" />}
            {/* 设计稿的文案就是「全屏 / 退出全屏」（原先写的是「展开 / 收起」）。 */}
            {maximized ? t('退出全屏') : t('全屏')}
          </Button>
        </div>
      </div>
      {info ? (
        <div
          // 同 StatusCards：用 warn token 三件套（设计稿 §5.1 的 --warn 行明确列了「截断提示」）。
          className="log-truncation max-h-24 shrink-0 overflow-auto rounded-md border border-warn-bd bg-warn-bg px-2 py-1.5 text-xs text-warn"
          id="log-truncation"
        >
          {info}
        </div>
      ) : null}
      {/* ⚠️ 与上面那条是两件事：这条说的是「页面只从尾部 64KB 开始拉，前面的没请求过」，
          不是「日志文件本身被截断」。两者同时出现时都要显示（README §7 已知问题 1）。 */}
      {tailOnly ? (
        <div
          // Q5 裁定：保留这条提示，但改用 **warn 系**（设计稿 §5.1 的 --warn 行里本来就含"截断提示"）
          // ——它与「只加载了尾部」是同一类"你看到的不是全部"，用中性灰会被当成说明文字划过去。
          className="log-tail-only shrink-0 rounded-md border border-warn-bd bg-warn-bg px-2 py-1.5 text-[11px] text-warn"
          id="log-tail-only"
        >
          {tailOnly}
        </div>
      ) : null}
      {jumpHint ? (
        <div className="log-jump-hint shrink-0 rounded-md border border-border bg-muted/50 px-2 py-1.5 text-[11px] text-muted-foreground" id="log-jump-hint">
          {jumpHint}
        </div>
      ) : null}
      <div className="relative flex min-h-0 flex-1 flex-col">
        <div
          ref={boxRef}
          className="log flex min-h-0 flex-1 flex-col overflow-auto bg-log-bg text-log-fg"
          id="log-box"
          aria-label={t('构建日志')}
          style={{
            // 设计稿 §6：非全屏 min-height 320px。
            minHeight: 320,
            // 换行开关：开 = pre-wrap + anywhere；关 = pre + 横向滚动（保留 gradle 表格/堆栈缩进）。
            whiteSpace: wrapLines ? 'pre-wrap' : 'pre',
            overflowWrap: wrapLines ? 'anywhere' : 'normal',
            wordBreak: wrapLines ? 'break-all' : 'normal',
          }}
          onScroll={onScroll}
        >
          {/* 🔴 命令式追加区：**不传 children**，行由 effect 用 insertAdjacentHTML 写入。 */}
          <div id="log-lines" ref={linesRef} />
          {/* 空态：由 React 渲染（不在追加区里），这样能居中、并按设计稿用 #71717a / 12px。
              四种文案由 `logEmptyText` 给（加载中 / 过滤无命中 / 没有产生日志 / 还在排队）。 */}
          {showEmpty ? (
            <div className="grid flex-1 place-items-center px-6 text-center text-xs text-[#71717a]" id="log-empty">
              {emptyText}
            </div>
          ) : null}
          {/* 实时指示器由 React 渲染，且必须在追加区**之外**（否则会被 append 到它后面）。 */}
          {live && buffer.lines.length > 0 ? (
            <div className="log-live mt-1 flex shrink-0 items-center gap-1.5 text-[11px] text-neutral-500" id="log-live">
              <span className="size-1.5 animate-pulse rounded-full bg-[#93c5fd]" />
              {t('实时接收中…')}
            </div>
          ) : null}
        </div>
        {!follow && newLines > 0 ? (
          <Button
            type="button"
            id="log-jump-bottom"
            onClick={() => setFollowState(true)}
            className="absolute right-4 bottom-4 h-7 gap-1.5 rounded-full px-3 text-xs shadow-lg"
          >
            <ArrowDown className="size-3.5" />
            {jumpToBottomLabel(newLines)}
          </Button>
        ) : null}
      </div>
    </div>
  )
}
