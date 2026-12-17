import { fmtDuration, fmtForgeCommand } from '@/lib/format'
import { TERMINAL } from '@/lib/status'
import { getLocale } from '@/i18n'
import { useI18n } from '@/i18n-react'
import type { JobHeadMProps } from './contracts'
import { StepsVertical } from './StepsVertical'

/**
 * 进度页头部（M4；14 号 §5.4）：徽标 / exit chip / 总时长 / 可折叠命令 / 元信息行 / 五段时间线。
 *
 * ## 它只画，不推导
 * 徽标文案与配色来自 `visual`（`statusVisual()` 的产物，与 PC 版**同一份口径**），
 * 五段来自 `steps`（`stageBar()` 的产物）。这里**不重算状态**——否则移动端与 PC 会各自
 * 长出第二套口径，而两边的差异只会在某个状态上悄悄分叉（PC 侧为此改过好几轮）。
 *
 * ## 「有就显示、没有就不渲染」（PC 侧同一口径）
 * - 没有命令（`command` 为 null/空）⇒ **整块不渲染**，不显示一个空的 `$ forge run`；
 * - `startedAt` 缺失 ⇒ 不显示总时长，也不显示发起时间（不编一个「0s」/「—」）；
 * - `cwd` 缺失 ⇒ 不显示那一段。
 * 「占位」比留白更糟：它让人以为系统知道、只是没显示出来。
 *
 * ## 稳定 id（`docs/client/移动端稳定id约定.md` 的 M4 行）
 * `#m-detail-state`(+`data-state`) / `#m-detail-exit` / `#m-detail-dur` /
 * `#m-detail-cmd` / `#m-cmd-toggle` / `#m-detail-cwd` / `#m-detail-runner` /
 * `#m-detail-started`，五段那半边在 `StepsVertical` 的 `#m-steps`。
 */

/**
 * 发起时间：**移动端专用**的形态（设计稿逐字是「今天 14:02」/「昨天 18:40」）。
 *
 * 🔴 **为什么不复用 `lib/format.ts` 的 `fmtDayTime`**（team-lead 2026-09-13 裁定）：
 * 那个函数今天只给 `HH:MM`、昨天只给「昨天」——**不带时刻**，因为它是给 v2 PC 版
 * 一个 **56px 宽的窄列**定的（那里的评语是「今天 05:10」会把命令列挤掉，见 `fmtDayTime`
 * 的注释与 v2 的 m12）。移动端这个头部是**全宽**的，需求方向正好相反：要把时刻显示出来。
 * ⇒ 不为了复用去改那个共享函数（改它会把 PC 的窄列重新挤坏），也不拿它当"标准"硬套。
 *
 * ⚠️ 与 `fmtDayTime` **有意保持一致的**：自然日按**本地时区**取当天 0 点算差值
 * （不用 `now - ms < 86400000` 那种滚动 24 小时——否则「昨天 23:00」在凌晨 1 点会被算成今天）。
 * 非法值返回 `null`，调用方据此**整格不渲染**，不编时刻。
 */
function fmtStarted(ms: number | null | undefined, nowMs: number): string | null {
  if (ms == null || !Number.isFinite(ms)) return null
  const d = new Date(ms)
  const hm = `${String(d.getHours()).padStart(2, '0')}:${String(d.getMinutes()).padStart(2, '0')}`
  const day = new Date(ms)
  day.setHours(0, 0, 0, 0)
  const today = new Date(nowMs)
  today.setHours(0, 0, 0, 0)
  const diffDays = Math.round((today.getTime() - day.getTime()) / 86_400_000)
  if (diffDays === 0) return getLocale() === 'en-US' ? `Today ${hm}` : `今天 ${hm}`
  if (diffDays === 1) return getLocale() === 'en-US' ? `Yesterday ${hm}` : `昨天 ${hm}`
  // 更早：同年给 `M/D HH:MM`，跨年必须带年份（不带会被读成今年）
  if (d.getFullYear() === new Date(nowMs).getFullYear()) return `${d.getMonth() + 1}/${d.getDate()} ${hm}`
  return `${d.getFullYear()}/${d.getMonth() + 1}/${d.getDate()} ${hm}`
}
export function JobHeadM({ sel, visual, command, cmdOpen, now, steps, timings, errCode, onToggleCmd }: JobHeadMProps) {
  const { t, raw } = useI18n()
  const terminal = TERMINAL.has(visual.status)
  const cmdText = fmtForgeCommand(command)
  // 总时长：`startedAt` 有值才谈得上"用了多久"。终点取 `finishedAt`，没有就用 `now`
  // ——**不要按 `terminal` 二选一**：`uncertain`（疑似中断）不是终态，但它的 `finishedAt`
  // 可能有值；反过来终态记录也可能缺 `finishedAt`（老记录）。用 `??` 一条判据覆盖两种。
  const startedAt = sel.startedAt ?? null
  const durMs = startedAt != null ? (sel.finishedAt ?? now) - startedAt : null
  const started = fmtStarted(startedAt, now)

  return (
    <div className="flex flex-col gap-2.5 border-b border-border bg-background px-3.5 py-3">
      {/* ── 第一行：徽标 + exit chip + 总时长 ── */}
      <div className="flex flex-wrap items-center gap-2">
        {/* 徽标：配色/动画来自 `visual.badgeClass`（与 PC 同源），尺寸与圆角照设计稿手写
            ——PC 版那些是由 shadcn `Badge` 基类提供的，移动端不引它，所以这里必须自带
            （`border` 的**宽度与样式**也在这一层：`badgeClass` 只给颜色）。
            🔴 点的 `size-1.5!`：`dotClass` 里带着 `status` 基类的 `size-2`（8px，列表行用），
            而徽标里设计稿要 6px ⇒ 不带 `!` 会被静默压回 8px（PC 侧同一处踩过）。
            🔴 **高度 24px 而不是设计稿源码里的 22px**（m2）：设计稿那页**没有设 `box-sizing`**，
            走浏览器默认的 `content-box` ⇒ 它的 `height:22px` **加 1px 边框渲染出来是 24px**；
            而我们这侧有 Tailwind preflight 的 `border-box` ⇒ 照抄 22px 会**矮 2px**。
            ⇒ 凡设计稿里 `height:Npx` 且**带边框**的元素，在我们这里都要写成 `N+2`。
            对照：下面那颗「展开/收起」是 `border:0`（`design-src:121`）⇒ 保持 22px 才对。 */}
        <span
          className={`inline-flex h-[24px] items-center gap-1.5 rounded-[26px] border px-[9px] text-[12px] font-medium whitespace-nowrap ${visual.badgeClass}`}
          id="m-detail-state"
          data-state={visual.status}
        >
          <span className={`${visual.dotClass} size-1.5!`} />
          {raw(visual.label)}
        </span>
        {/* exit chip：**仅终态且有 exitCode**。`exit 0` 也算有（成功的构建要能一眼看到它退在 0）。
            ⚠️ 用 `!= null` 而不是真值判断：`0` 是合法且最常见的退出码。 */}
        {terminal && sel.exitCode != null ? (
          <span
            className="inline-flex h-[24px] items-center rounded-[26px] border border-border px-2 font-mono text-[12px]"
            id="m-detail-exit"
          >
            exit {sel.exitCode}
          </span>
        ) : null}
        {durMs != null ? (
          <span className="ml-auto font-mono text-[13px] tabular-nums" id="m-detail-dur">
            {/* 「已用 」= 还没到终态（`TERMINAL` 不含 `uncertain`，所以疑似中断也带这个前缀
                ——它确实可能还在跑，说成"总共用了"就是在替它下结论）。 */}
            {terminal ? '' : `${t('已用')} `}
            {fmtDuration(durMs)}
          </span>
        ) : null}
      </div>

      {/* ── 第二行：命令（2 行截断 ⇄ 展开）+ 展开/收起 ── */}
      {command && command.length ? (
        <div className="flex items-start gap-2">
          <div
            className={`min-w-0 flex-1 overflow-hidden font-mono text-[13px] leading-[19px] break-words ${
              cmdOpen ? 'line-clamp-[99]' : 'line-clamp-2'
            }`}
            id="m-detail-cmd"
            title={cmdText}
          >
            <span className="text-muted-foreground">$ </span>
            {cmdText}
          </div>
          {/* ⚠️ 这一格**保持 22px**，不要跟着上面两个一起改成 24px：
              设计稿 `design-src:121` 那颗是 `border:0` ⇒ content-box 下渲染就是 22px，
              而我们这侧 `border-0` 也一样 ⇒ **22 已经是对的**。
              （上面那两个是 `height:22px + border:1px` ⇒ 渲染 24px，所以要写成 24。） */}
          <button
            className="h-[22px] shrink-0 border-0 bg-transparent px-1 text-[11px] text-muted-foreground"
            id="m-cmd-toggle"
            type="button"
            onClick={onToggleCmd}
          >
            {cmdOpen ? t('收起') : t('展开')}
          </button>
        </div>
      ) : null}

      {/* ── 第三行：元信息（cwd / runner / 发起时间）── */}
      <div className="flex flex-wrap gap-x-3 gap-y-1 text-[11px] text-muted-foreground">
        {sel.cwd ? (
          // RTL 省略：`direction:rtl` 让 `text-overflow:ellipsis` 从**左**边截，
          // 于是被截掉的是路径前缀、**尾部目录名始终可见**（设计稿要的正是这个）。
          // `<bdi>` 是必须的：不加的话 RTL 会把路径里的 `/` 之类的标点重排，
          // 看起来是"路径被写错了"。
          <span
            className="max-w-full overflow-hidden text-left font-mono text-ellipsis whitespace-nowrap"
            dir="rtl"
            id="m-detail-cwd"
          >
            <bdi>{sel.cwd}</bdi>
          </span>
        ) : null}
        {/* runner 行**总是**出现：没分配也是一种要说的状态（设计稿逐字「未分配 runner」）。
            这一格与上面两格不同——"没有值"本身就是信息，不是"没得显示"。 */}
        <span id="m-detail-runner">{sel.runnerName ? `runner ${sel.runnerName}` : t('未分配 runner')}</span>
        {started ? <span id="m-detail-started">{started}</span> : null}
      </div>

      {/* ── 五段纵向时间线 ── */}
      {/* `errCode` **原样透传**给时间线（失败段的副行要显示它）。
          不在这里用它、也不从 `sel` 兜一个：可靠来源是事件流的 error 事件，
          只有 M11 手上有 `envelopes`；`sel.errorCode` 是选中那一刻的快照，进行中常是空的。 */}
      <StepsVertical steps={steps} timings={timings} terminal={terminal} now={now} errCode={errCode} />
    </div>
  )
}
