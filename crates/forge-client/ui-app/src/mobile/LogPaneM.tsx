/**
 * M6 · 移动端日志区（`docs/client/14-本机观察台移动端实施计划.md` §五 5.6）。
 * 契约见 `./contracts.ts` 的 `LogPaneMProps`。
 *
 * # 范围（四刀切分，均已完成）
 * 着色 + 计数文案（`beb2e8fc`）→ 滚动 + 跟随胶囊 + 三个按钮（`8528f100`）→
 * 过滤高亮（`756e8de0`，配套 `lib/log-view.ts` 的 `matchRanges`——那是经 team-lead 授权的
 * 跨文件例外，`matchLogLine` 一行未改）→ 全屏态 + 过滤框（`b6c4c7c5`）。
 *
 * 🔴 全屏态新增的 `#m-log-filter` / `#m-log-exit-max` **只在 `max` 为真时渲染**：
 * §5.6 要求"非全屏态查不到 `#m-log-filter`"，靠的正是**根本不渲染**，而不是
 * `hidden`/`display:none`（后者会让验收探针两种状态都查得到，于是"该不该出现"这件事
 * 没有任何断言能表达——v2 版为这条返工过一次）。两个方向都各有一条测试钉住。
 *
 * ⚠️ 本段曾被留成过期的（写着"全屏态未做、这两个 id 本文件里不存在"），而代码早已实现
 * ——"注释比代码活得久"那类问题（§㊹）；发现者是 visual-qa。**改代码时顺手看它上面的注释。**
 *
 * # 🔴 `#m-log-box` 必须是**可滚动容器本身**，不能是外层 wrapper
 * PC 的判据（`LogPane.tsx:264-272`）与验收探针都是从这个元素取
 * `scrollHeight / scrollTop / clientHeight` 来算"离底 ≤40px"的。
 * 若它是 wrapper（不滚动），这三个值恒为"没有溢出" ⇒ **"跟随自动关闭"这条判据
 * 在实现明明正确时也永远测不出来**，而它看起来只是"探针没抓到"（visual-qa 的原话）。
 *
 * # 规格来源
 * 下列 px 与色值全部来自 visual-qa 在 390×844 下**驱动设计稿原型量到的 computed style**
 * （浅/深两套、按钮开关两态），不是读 CSS 源码转述。
 * ⚠️ 同一条纪律的另一面：设计稿源码里日志盒写着 `height:260px`，但它与 `flex:1` 并存、
 * **实际渲染非全屏 379px**——判断高度要按渲染值，别按源码写法（14 号 §5.6 已按实测改过）。
 */
import { useCallback, useEffect, useRef, useState } from 'react'
import type { CSSProperties } from 'react'

import { LOG_COLORS, decorateLogLine } from '@/lib/log-color'
import { logCountLabel, logEmptyText, matchLogLine, matchRanges } from '@/lib/log-view'
import { shouldAutoScroll } from '@/lib/viewport'
import { getLocale } from '@/i18n'
import { useI18n } from '@/i18n-react'

import type { LogPaneMProps } from './contracts'

/** 按钮的共享形态：高 30、圆角 8、1px 描边、字号 11/400。宽度随文案/图标变（见各处）。 */
const BTN_BASE: CSSProperties = {
  height: 30,
  borderRadius: 8,
  border: '1px solid var(--border)',
  fontSize: 11,
  fontWeight: 400,
  display: 'inline-flex',
  alignItems: 'center',
  justifyContent: 'center',
  gap: 4,
  cursor: 'pointer',
}

/**
 * 开关态按钮（跟随 / 换行）：**开 = `--primary` 实底 + `--primary-foreground` 字；
 * 关 = `--background` 底 + `--foreground` 字**（描边两态相同）。
 *
 * 🔴 状态同时落在 **`aria-pressed`** 上，不只靠配色：验收与测试按属性判"开没开"，
 * 这样将来改配色不会**静默**失去判别力（visual-qa 特意要求）。
 */
function ToggleBtn({
  id,
  pressed,
  onToggle,
  paddingLeftRight,
  label,
  icon,
}: {
  id: string
  pressed: boolean
  onToggle: (next: boolean) => void
  paddingLeftRight: number
  label: string
  icon?: React.ReactNode
}) {
  const { raw } = useI18n()
  const style: CSSProperties = {
    ...BTN_BASE,
    paddingLeft: paddingLeftRight,
    paddingRight: paddingLeftRight,
    background: pressed ? 'var(--primary)' : 'var(--background)',
    color: pressed ? 'var(--primary-foreground)' : 'var(--foreground)',
  }
  return (
    <button id={id} type="button" aria-pressed={pressed} style={style} onClick={() => onToggle(!pressed)}>
      {icon}
      {label ? <span>{raw(label)}</span> : null}
    </button>
  )
}

/** 下箭头（跟随按钮与跳到底部胶囊共用形态；尺寸由调用方给）。 */
function ArrowDown({ size }: { size: number }) {
  return (
    <svg width={size} height={size} viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth={2} aria-hidden="true">
      <path d="M12 5v14M5 12l7 7 7-7" />
    </svg>
  )
}

/** maximize 双箭头。 */
function MaximizeIcon({ size }: { size: number }) {
  return (
    <svg width={size} height={size} viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth={2} aria-hidden="true">
      <path d="M4 10V4h6M20 14v6h-6M4 4l7 7M20 20l-7-7" />
    </svg>
  )
}

/**
 * 把 `LogLineDecoration.style`（内联样式**字符串**）解析成 React 的 style 对象。
 *
 * 纯函数、单独可测。只处理 `k: v` 这种简单声明——不引 CSS 解析器；遇到不认识的片段
 * **跳过而不是抛**，因为目标只是"尽量还原颜色"，一个解析不了的分支不该让整行日志渲染不出来。
 */
export function parseInlineStyle(style: string): CSSProperties {
  const out: Record<string, string> = {}
  for (const decl of style.split(';')) {
    const idx = decl.indexOf(':')
    if (idx <= 0) continue
    const key = decl.slice(0, idx).trim()
    const value = decl.slice(idx + 1).trim()
    if (!key || !value) continue
    const camel = key.replace(/-([a-z])/g, (_, c: string) => c.toUpperCase())
    out[camel] = value
  }
  return out as CSSProperties
}

/** 渲染片段：`paint`=警告词（染黄），`mark`=命中过滤词（高亮）。两者可同时为真。 */
export interface LogSeg {
  text: string
  paint: boolean
  mark: boolean
}

/**
 * 把一行切成渲染片段。**顺序是契约的一部分：先 paint、再 highlight。**
 *
 * 🔴 这正是 D3-F1 那个坑的修法。PC 侧 `LogPane.wrapLine` 的注释原文是
 * 「过滤高亮放在最后：它只改文本节点，不会拆掉上面那个 span」——
 * 反过来（先高亮再按 `dec.paint` 做字符串替换）会把 `warning:` 拆成
 * `<mark>warning</mark>:`，按 `"warning:"` 再去找就找不到目标，两个效果互相拆散；
 * 而两边各自的纯函数单测**全绿**（D3-F1 就是这么漏的）。
 * 这里用"先切出 paint 段、再在**每一段的文本内**找高亮区间"实现同一件事：
 * 高亮只切文本，天然不会动 paint 的段边界。
 *
 * 纯函数、单独可测 —— 这条顺序规则因此能被断言直接钉住，而不是靠读代码。
 */
export function lineSegments(raw: string, filter: string): LogSeg[] {
  const dec = decorateLogLine(raw)

  // ① 先 paint：把**第一次**出现的警告词切成独立一段（同词再现不重复染，见契约注释）。
  const runs: Array<{ text: string; paint: boolean }> = []
  const paintAt = dec.paint ? raw.indexOf(dec.paint) : -1
  if (dec.paint && paintAt >= 0) {
    if (paintAt > 0) runs.push({ text: raw.slice(0, paintAt), paint: false })
    runs.push({ text: dec.paint, paint: true })
    const rest = raw.slice(paintAt + dec.paint.length)
    if (rest) runs.push({ text: rest, paint: false })
  }
  if (runs.length === 0) runs.push({ text: raw, paint: false })

  // ② 再 highlight：只在每段的**文本**上找区间。
  const segs: LogSeg[] = []
  for (const run of runs) {
    let cur = 0
    for (const [start, end] of matchRanges(run.text, filter)) {
      if (start > cur) segs.push({ text: run.text.slice(cur, start), paint: run.paint, mark: false })
      segs.push({ text: run.text.slice(start, end), paint: run.paint, mark: true })
      cur = end
    }
    if (cur < run.text.length) segs.push({ text: run.text.slice(cur), paint: run.paint, mark: false })
  }
  return segs
}

function LogLineM({ raw, filter }: { raw: string; filter: string }) {
  const dec = decorateLogLine(raw)
  const style = dec.style ? parseInlineStyle(dec.style) : undefined

  return (
    <div data-m-log-line data-log-kind={dec.kind} style={style}>
      {lineSegments(raw, filter).map((seg, i) => {
        // paint 在外、mark 在内 —— 与 PC 的嵌套一致（高亮 walk 进 span 改里面的文字节点）。
        const inner = seg.mark ? (
          <mark key="mark" data-m-log-mark>
            {seg.text}
          </mark>
        ) : (
          seg.text
        )
        return seg.paint ? (
          <span key={i} data-m-log-paint style={{ color: LOG_COLORS.warn }}>
            {inner}
          </span>
        ) : (
          <span key={i}>{inner}</span>
        )
      })}
    </div>
  )
}

export function LogPaneM({
  lines,
  filter,
  follow,
  wrap,
  max,
  live,
  status,
  detailLoaded,
  truncation,
  onToggleFollow,
  onToggleWrap,
  onToggleMax,
  onJumpBottom,
  onFilter,
}: LogPaneMProps) {
  const { t } = useI18n()
  // 🔴 这个 ref 挂在 `#m-log-box` 上——**它就是滚动容器本身**（见文件头）。
  const boxRef = useRef<HTMLDivElement | null>(null)

  /**
   * 离底期间累计的新行数（「跳到底部 · 新增 N」的 N）。**这一格归 M6 自己数**。
   *
   * 契约原文的理由：真正看得见"用户有没有往上翻"的是**滚动容器**，而它在这里；
   * 外壳拿不到这个数（契约里没有任何回调能把行数报给它）。
   * ⚠️ 与 PC 侧**逐字同源**（`components/LogPane.tsx` 的 `:96-97`/`:210-217`/`:136-146`）：
   * **只数命中过滤词的行**、`!follow` 时累加、`follow` 被打开时清零。
   * 理由：胶囊说的是"你漏看了几行"，而过滤态下用户本来就看不到的行不在"他漏看的"里面。
   */
  const [newCount, setNewCount] = useState(0)
  /** 上一帧的行数。`lines` 是**过滤前**的完整数组（过滤在渲染时做）⇒ 这里按 `filter` 再筛一次。 */
  const prevLenRef = useRef(lines.length)

  useEffect(() => {
    const prev = prevLenRef.current
    prevLenRef.current = lines.length
    if (follow) return // 在底部 ⇒ 本来就会滚到底，不需要计数
    // ⚠️ 终态之后不再涨：迟到的尾部回填（`useJobLog` 补齐全文）不该让一个**已经结束**的构建
    // 喊"新增 N"。契约把这个门给了移动端（`live`）；PC 侧没有这一道。
    if (!live) return
    const added = lines.slice(prev).filter((l) => (filter ? matchLogLine(l, filter) : true)).length
    if (added > 0) setNewCount((n) => n + added)
  }, [lines, follow, live, filter])

  // 回到底部（`follow` 被打开）时清零 —— 与 PC 的 `setFollowState` 同一条判据。
  useEffect(() => {
    if (follow) setNewCount(0)
  }, [follow])

  const onScroll = useCallback(() => {
    const box = boxRef.current
    if (!box) return
    // 与 PC 逐字同一条判据（`LogPane.tsx:268`）。
    const distance = box.scrollHeight - box.scrollTop - box.clientHeight
    const next = shouldAutoScroll(distance)
    if (next !== follow) onToggleFollow(next)
  }, [follow, onToggleFollow])

  // 跟随开着时，新行到来把自己拉到底。`follow` 是受控值：离底时由上面的 onScroll 关掉它。
  useEffect(() => {
    if (!follow) return
    const box = boxRef.current
    if (!box) return
    box.scrollTop = box.scrollHeight
  }, [follow, lines])

  const matched = filter ? lines.filter((l) => matchLogLine(l, filter)).length : lines.length

  // 空态文案**忠实调用共享函数**，用它的原文返回。
  // ⚠️ team-lead 2026-09-13 裁定：**不抄**设计稿 demo 脚本里那两句简化版
  // （`Client-Web-移动端.dc.html:359` 的 `logEmptyText:lf?…:…` 只是原型为演示两个 UI 状态生成的
  // mock，**省略了「加载中」与「构建完成无日志」两个真实状态**，不是产品级四态规格）。
  // 入参与 PC 侧逐字同构（`LogPane.tsx:116`）。
  const emptyText = logEmptyText({ lineCount: lines.length, filter, matched, status, detailLoaded })

  return (
    <div
      className="m-log-pane"
      style={
        max
          ? { position: 'absolute', inset: 0, zIndex: 40, padding: '12px 14px', display: 'flex', flexDirection: 'column', gap: 8 }
          : {
              display: 'flex',
              flexDirection: 'column',
              gap: 8,
              // 🔴 这两条是 B2 的根因（2026-09-13 视觉验收报「日志盒被撑到 38328px」）：
              // `.m-log-pane` 是滚动槽位（`#m-body`）的**直接 flex 子项**，
              // 而它原先只有 `display:flex/flexDirection/gap` ⇒ 按内容撑高 ⇒
              // 里面那层 `flex:1` 与 `#m-log-box` 的 `height:100%` **都没有可解的高度**，
              // 于是日志盒长到"装下全部行"（实测 96000px / 2000 行），页面被整体拖着滚。
              // `flex:1` 让它吃掉剩余高度（设计稿原型靠的正是这个：日志区 `flex:1`、
              // 外层 `main` 有界）——§5.6 的判据「390×844 下非全屏 379px」就是这么来的。
              // ⚠️ **不要给它 `minHeight:0`**（第一版加了，真机探针当场抓到反效果）：
              // 那样它会被兄弟内容压到 224px，而里面的日志区有 260 的下限 ⇒
              // 日志盒**溢出并压住下面的折叠段 67px**，且页面还不滚（实测）。
              // 留默认的 `min-height:auto` ⇒ 它不会被压到自己内容以下，挤不下时由
              // `#m-body` 滚动（这才是设计稿的行为：`main` 会滚）。
              flex: 1,
            }
      }
    >
      {/* 工具栏：三个按钮 + 计数文案。宽度按 visual-qa 实测：跟随 59、换行 42、全屏 30。 */}
      {/*
        🔴 顺序按设计稿原文（`Client-Web-移动端.dc.html:171-174`）：**日志 → 计数 →（margin-left:auto）三按钮**。
        我第一版写成「三按钮 → 计数」，方向是反的——那是**结构差异**，只补 CSS 改不了，且不会有断言红。
        「日志」标签设计稿里没有独立 class ⇒ 内联 600 + `--foreground`（字号继承工具栏的 12px）。
      */}
      <div className="m-log-toolbar">
        <span style={{ fontWeight: 600, color: 'var(--foreground)' }}>{t('日志')}</span>
        <span id="m-log-count" className="m-log-count">
          {logCountLabel(matched, lines.length, filter)}
        </span>
        {/* 按钮组被 margin-left:auto 推到最右（设计稿原文）。 */}
        <div style={{ marginLeft: 'auto', display: 'flex', alignItems: 'center', gap: 8 }}>
        <ToggleBtn
          id="m-log-follow"
          pressed={follow}
          onToggle={onToggleFollow}
          paddingLeftRight={9}
          label="跟随"
          icon={<ArrowDown size={12} />}
        />
        <ToggleBtn id="m-log-wrap" pressed={wrap} onToggle={onToggleWrap} paddingLeftRight={9} label="换行" />
        {/*
          全屏按钮**不是开关**（它是动作）：没有 aria-pressed，恒为 `--background` 底 +
          `--muted-foreground` 字；状态用 `aria-label` 表达「全屏 / 退出全屏」。
        */}
        {/*
          全屏图标按钮：设计稿两态都绑同一个 handler ⇒ 全屏时点它也能退出（=两个退出入口，符合设计稿）。
          ⚠️ `aria-label` 必须随状态改，否则读屏会听到两个都叫"全屏"的按钮（visual-qa 的建议）。
          ⚠️ 也正因为它是"进入全屏的入口、两态都在"，它与仅全屏态存在的 `#m-log-exit-max` 是两个不同元素
          （PC 侧是同一个 `#log-maximize` + `aria-pressed` 双向切换，移动端**不是**那套）。
        */}
        <button
          id="m-log-max"
          type="button"
          aria-label={max ? t('退出全屏') : t('全屏')}
          style={{
            ...BTN_BASE,
            width: 30,
            paddingLeft: 6,
            paddingRight: 6,
            background: 'var(--background)',
            color: 'var(--muted-foreground)',
          }}
          onClick={() => onToggleMax(true)}
        >
          <MaximizeIcon size={12} />
        </button>
        </div>
      </div>

      {/*
        🔴 过滤框**只在全屏态渲染**（不是 hidden、不是 display:none）——§5.6 的反向判据要求
        非全屏"真的查不到"，验收会成对断言。高 34/圆角 8/12px/等宽字体/左内边距 10（实测值）。
      */}
      {max ? (
        <input
          id="m-log-filter"
          type="search"
          aria-label={t('过滤（高亮匹配）')}
          placeholder={t('过滤（高亮匹配）')}
          value={filter}
          onChange={(e) => onFilter(e.target.value)}
          style={{
            height: 34,
            width: '100%',
            borderRadius: 8,
            border: '1px solid var(--border)',
            background: 'var(--background)',
            color: 'var(--foreground)',
            fontSize: 12,
            fontFamily: 'Geist Mono, ui-monospace, monospace',
            paddingLeft: 10,
          }}
        />
      ) : null}

      {truncation ? (
        <div id="m-log-truncation" className="m-log-truncation">
          {truncation}
        </div>
      ) : null}

      {/* 胶囊的定位父容器（`position:relative`）。 */}
      <div style={{ position: 'relative', flex: 1, minHeight: 260 /* 设计稿的 min-height:260px：下限，不是目标高度 */ }}>
        <div
          id="m-log-box"
          ref={boxRef}
          onScroll={onScroll}
          className="m-log-box"
          style={{
          // 🔴 **B2 的修法**：绝对定位在外层那个 `position:relative` 的框里。
          // 理由不是"更好看"，是**让盒子的内容不再参与高度计算**：
          // 只要它还在正常流里（`height:100%` 或 `flex:1`），它的行数就会经
          // `min-height:auto` 反噬成父级的最小高度 ⇒ 2000 行 = 96000px（真机探针实测），
          // 外层的 `min-height:260` 拦不住。改成 abspos 之后：
          //   高度 = 外层的高度（`flex:1`，下限 260）；行数只影响 `scrollHeight` ⇒ 内部滚动。
          // ⚠️ 这一条在**活页面上逐个候选试出来**的（试了 `height:100%` / `flex:1+minHeight:0`
          // / 外层定高三种，都不行）——纯靠读 CSS 猜会绕很久，而且猜错了就是"看起来修好了"。
          position: 'absolute',
          inset: 0,
          overflowY: 'auto',
        }}
        >
          {/* 空态：`logEmptyText` 只在"有行且没有过滤"时返回 null，其余都该显示（有行但过滤没命中
              也是空态）。放盒内、`#m-log-lines` 之外——与 PC 的 `#log-empty` 同构。 */}
          {emptyText ? (
            <div
              id="m-log-empty"
              style={{ display: 'grid', placeItems: 'center', padding: '0 24px', textAlign: 'center', color: 'var(--muted-foreground)' }}
            >
              {emptyText}
            </div>
          ) : null}

          <div id="m-log-lines" className="m-log-lines">
            {/* 过滤在非全屏态也生效（值一直在，只是过滤**框**只在全屏才出现）。 */}
            {lines
              .filter((l) => (filter ? matchLogLine(l, filter) : true))
              .map((raw, i) => (
                <LogLineM key={i} raw={raw} filter={filter} />
              ))}
          </div>
        </div>

        {/*
          跳到底部胶囊：`follow=false` 且日志非空时才存在（follow=true 时**不渲染**）。
          🔴 它浮在深色日志盒上，**浅深两套主题实测逐字相同**，因此色值写死、**不接主题 token**
          （visual-qa 特意标注"这是有意的"）。
        */}
        {!follow && lines.length > 0 ? (
          <button
            id="m-log-jump"
            type="button"
            onClick={() => {
              // 🔴 **滚动由本组件自己做**：它持有滚动容器，而契约里那个 `onJumpBottom` 是
              // **可选的通知钩子**——而外壳从来没传过它（`useMobileModel` 只传 `onToggleFollow`）
              // ⇒ 2026-09-14 实测：早先这按钮在生产里**点了完全不滚动**（组件自己不滚、回调
              // undefined），而存量测试**全都传了 spy**，所以没有任何东西红。
              const box = boxRef.current
              if (box) box.scrollTop = box.scrollHeight
              setNewCount(0)
              onJumpBottom?.()
            }}
            style={{
              position: 'absolute',
              right: 12,
              bottom: 12,
              height: 32,
              borderRadius: 9999,
              border: '1px solid rgb(63, 63, 70)',
              background: 'rgb(24, 24, 27)',
              color: 'rgb(228, 228, 231)',
              fontSize: 12,
              fontWeight: 500,
              paddingLeft: 12,
              paddingRight: 12,
              display: 'inline-flex',
              alignItems: 'center',
              gap: 4,
              boxShadow: '0 8px 24px rgb(0 0 0 / 0.4)',
              cursor: 'pointer',
            }}
          >
            <ArrowDown size={13} />
            {/*
              🔴 **移动端胶囊文案按移动端设计稿单独实现，与 PC 侧的 `lib/log-view.ts::jumpToBottomLabel`
              是两种独立规格，不共用**（team-lead 2026-09-13 裁定）——下一个人别把它当遗漏去"统一"。
              两边实测规格不同：
                - 移动端（`Client-Web-移动端.dc.html`）：无新增 =「跳到底部」(93px)；有新增 =「跳到底部 · 新增 3」(135.8px)，**不带"行"字**
                - PC 侧（`jumpToBottomLabel`）：恒为「跳到底部 · 新增 N 行」，且 `log-view.test.ts:89-91` 对它有精确断言
              共用一份的收益（少一个字符串）远小于代价（改共享函数就要连带改 PC 的测试，或给纯函数塞参数变复杂）。
              N 来自**本组件自己的计数**（见上面 `newCount`）：契约里那个 `newLines` 字段已**整条删除**
              （留着它会让外壳"顺手传个 0"把自数静默压掉，而所有测试照样绿）。
              ⚠️ 原文这里写着「`newLines` 是可选、缺省与 0 同义」——那是字段还在时的话，已随字段一起删。
            */}
            <span>{newCount > 0 ? (getLocale() === 'en-US' ? `Jump to bottom · ${newCount} new` : `跳到底部 · 新增 ${newCount}`) : t('跳到底部')}</span>
          </button>
        ) : null}
      </div>

      {/* 退出全屏：整宽 362×40、圆角 10、13px；**仅全屏态渲染**（同过滤框那条反向判据）。 */}
      {max ? (
        <button
          id="m-log-exit-max"
          type="button"
          onClick={() => onToggleMax(false)}
          style={{
            height: 40,
            width: '100%',
            borderRadius: 10,
            border: '1px solid var(--border)',
            background: 'var(--background)',
            color: 'var(--foreground)',
            fontSize: 13,
            fontWeight: 500,
            cursor: 'pointer',
          }}
        >
          {t('退出全屏')}
        </button>
      ) : null}
    </div>
  )
}
