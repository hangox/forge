/**
 * M2 · 首页「正在进行」卡（含 5 格 mini 进度条）。验收基线：14 号 §四 M2 行 + §五 5.2。
 *
 * ## 它是**纯呈现**的：拿契约类型 + 假数据就能写完并测完
 *
 * 契约在 `mobile/contracts.ts` 的 `ActiveCardProps`（那里同时是 §5.2 全部文案口径的真源）。
 * 数据来源（`useJobs` + **每条进行中 job 各一条 SSE**，14 号 §七 Q3 裁定 (a)）在 M11 的接线层，
 * **不在这里调**——这里出现 `useEffect` / `EventSource` / `useState` 一律是走错了方向。
 * 唯一的例外是**不**起计时器：`now` 由外壳每秒推一次（与 PC 侧 `Dashboard` 同一个约定）。
 *
 * ## 三个"看着像小事、其实是真机验收打回来过的"决定
 *
 * 1. **徽标文案一律取 `visual.label`，组件绝不自己算状态。**
 *    乐观插入窗口里那条本地记录（`job.optimistic`）**既没有 `status` 也没有 `pending`**
 *    ⇒ 直接 `jobVisual()` 会落到 `unknown` 分支显示「无状态」（v2 的 m18 就是这个）。
 *    文案该由产出方按「提交中」给（`statusVisual(statusOf(job), { pending: true })`），
 *    手写一份的后果是同一个状态在两处叫两个名字。测试里两侧都钉住了（自算会红、硬编码也会红）。
 * 2. **命令不出现 `forge run forge run …`。** 复用 `fmtForgeCommand()`（`lib/format.ts`）——
 *    它兼容"老记录是远端命令（补前缀）"与"新记录 argv 里已含 `forge`（原样显示）"两种历史形态。
 * 3. **5 格进度条的三种形态必须互不相同**：已完成按**段配色**（`segmentColor()`，与 PC 耗时条
 *    同源）、当前段 `primary` + 脉冲、未到段 `--border`。三档里任意两档同色，
 *    "走到哪一段了"这件事就**只剩颜色之外的东西**在表达，而验收断言不到它。
 *
 * ## 稳定属性（visual-qa 的判据锚点，见 `docs/client/移动端稳定id约定.md` 的 M2 行）
 *
 * - 卡片根 `[data-m-row="active"]` + `data-job-id`（规则②：同类多个不用 `id`）；
 * - 徽标 `[data-m-badge]` + `data-state="<StatusVisual.status>"`（规则③：语义进属性不靠颜色）；
 * - 每格 `[data-m-step]` + `data-state="<StepState>"` + `data-stage="<StageKey>"`
 *   （`data-stage` 是**多给的**：`§5.2` 只要求格数与配色，但没有 key 就只能按下标断言，
 *    而下标会随"步数变化"整体错位）；
 * - 进度文案 `[data-m-progress]`。
 */

import { Badge } from '@/components/ui/badge'
import { segmentColor } from '@/components/detail/StageBar'
import { fmtDuration, fmtForgeCommand } from '@/lib/format'
import type { StageStep, StepState } from '@/lib/stages'
import { cn } from 'cn'
import { useI18n } from '@/i18n-react'
import type { ActiveCardProps } from './contracts'

/**
 * 目录名口径：`cwd` 的 basename。**与 `components/Dashboard.tsx` 的 `folderOf` 逐字同一份**
 * （契约文件头「一条口径」写明：组件能自己从 `job.cwd` 算的就不要往 props 里传）。
 * 拿不到时 `'—'`，同样照抄 PC 那侧——不发明第二种占位文案。
 */
function folderOf(cwd: string | null | undefined): string {
  return (cwd || '').replace(/\/+$/, '').split('/').pop() || '—'
}

/**
 * 一格的颜色：**穷尽 `StepState` 的六种取值、没有兜底分支**。
 *
 * - `done` 不在表里，它要按 `key` 查 `segmentColor()`（设计稿用一张 `segColor` 表：
 *   提交/排队是中性色、同步是 `--ok`、构建 `#0284c7`、拉产物 `#7c3aed`）——见 `miniStepClass`；
 * - `satisfies` 让**协议新增一种段状态时这里编译不过**，而不是静默落到某一边
 *   （CLAUDE.md §117：二元/兜底分支会吞掉不属于任何一类的值，且吞得悄无声息）；
 * - `pending` 是 `--border` 而**不是** `muted-foreground`：设计稿的 mini 条在未到的段上用
 *   最轻的边框色。`STAGE_DOT_CLASS.pending` 是另一个语义（PC 五段条上那一颗点），别混用。
 * - `stale` / `canceled` 设计稿没覆盖（首页卡这张是"进行中"的卡），但契约把六态都给了我，
 *   所以显式取 warn 系：与 PC 五段条上这两档的取色一致（"中断 = warn 系"）。
 */
const MINI_STEP_CLASS = {
  pending: 'bg-border',
  current: 'bg-primary animate-pulse',
  failed: 'bg-destructive',
  stale: 'bg-warn',
  canceled: 'bg-warn',
} satisfies Record<Exclude<StepState, 'done'>, string>

function miniStepClass(step: StageStep): string {
  return step.state === 'done' ? segmentColor(step.key) : MINI_STEP_CLASS[step.state]
}

export function ActiveCard({ job, visual, miniSteps, progressLine, now, onSelect }: ActiveCardProps) {
  const { t, raw } = useI18n()
  // 与 PC 侧 `Dashboard.ActiveRow` 同一个口径：`startedAt` 拿不到时按 0 算。
  // 乐观插入的第一帧就是这种情况，而那一刻「已用 0.0s」是**真的**——比留一个「—」更不误导。
  const elapsed = job.startedAt ? now - job.startedAt : 0
  const forgeCmd = fmtForgeCommand(job.command)
  // 「running 时 pulse 2s」（§5.2）= `tone === 'active'`：`lib/status.ts` 把
  // 提交中/同步中/构建中 归为**同一档**（`VISUAL.active`，那条注释解释了为什么不把
  // waiting/leased 按直觉塞进"排队"档）。用 tone 而不是 `statusOf(job) === 'running'`，
  // 是为了让"什么时候闪烁"全项目只有一份判据。
  const pulsing = visual.tone === 'active'

  return (
    <button
      type="button"
      data-m-row="active"
      data-job-id={job.id}
      onClick={() => onSelect(job.id)}
      // 圆角 14 / padding 14 / ring = 设计稿的 `0 0 0 1px var(--ringc)`（§5.2）。
      // ⚠️ `--ringc` 是**设计稿自己的 token**，本工程的 `index.css` 里没有它；
      // `ring-foreground/10` 在两个主题下与它同值（浅色 `color-mix(foreground 10%)`、
      // 深色 `oklch(1 0 0 / 10%)`），而且这正是 `components/ui/card.tsx` 已经在用的形态
      // ——新加一个 token 要改 M0 的 `index.css`（不在本模块的写入范围里）。
      className="flex w-full cursor-pointer flex-col gap-2.5 rounded-[14px] bg-card p-[14px] text-left ring-1 ring-foreground/10"
    >
      {/* 第一行：状态徽标 + 「folder · project」+ 右「已用 X」 */}
      <span className="flex w-full items-center gap-2">
        {/* 用 shadcn `Badge`：`StatusVisual.badgeClass` 的注释写明"尺寸/圆角/`border` 宽度由
            Badge 基类提供"——所以尺寸覆盖写在 className 里（twMerge 会正确合掉基类的
            `h-5` / `rounded-4xl` / `px-2`），而不是自己搭一个 span。 */}
        <Badge
          variant="outline"
          data-m-badge=""
          data-state={visual.status}
          className={cn('h-[22px] gap-1.5 rounded-[26px] px-[9px] text-xs font-medium', visual.badgeClass)}
        >
          {/* 6px 圆点用 `bg-current`：设计稿用的是 `currentColor`——这样它自动跟随徽标的字色，
              配色换挡时不会出现"点还是旧色"这种半旧状态。 */}
          <span className={cn('size-1.5 rounded-full bg-current', pulsing && 'animate-pulse')} />
          {raw(visual.label)}
        </Badge>
        <span className="min-w-0 flex-1 truncate text-xs text-muted-foreground">
          {folderOf(job.cwd)} · {job.project || '—'}
        </span>
        <span className="shrink-0 font-mono text-xs tabular-nums">{t('已用')} {fmtDuration(elapsed)}</span>
      </span>

      {/* 命令：2 行截断（`line-clamp-2` 就是设计稿那组 `-webkit-line-clamp:2` 三件套）。
          ⚠️ 没有命令时**整块不渲染**——一个孤零零的 `$ ` 看起来像"命令丢了"，
          而真相是这条记录本来就没带命令（详情页头部同一条口径，见 M4 契约）。 */}
      {forgeCmd ? (
        <span className="line-clamp-2 w-full font-mono text-[13px] leading-[19px] [overflow-wrap:anywhere]">
          <span className="text-muted-foreground">$ </span>
          {forgeCmd}
        </span>
      ) : null}

      {/* 5 格 mini 进度条。段数与顺序来自 `miniSteps`（契约：`stageBar().steps`，恒 5 段）
          ——组件**不写死 5**：写死的话产出方少给一段时会静默画成 5 格，
          而"走到哪一段了"是一句没人会去核对的陈述。 */}
      <span className="flex w-full gap-1">
        {miniSteps.map((step) => (
          <span
            key={step.key}
            data-m-step=""
            data-stage={step.key}
            data-state={step.state}
            className={cn('h-[5px] flex-1 rounded-full', miniStepClass(step))}
            // 当前段脉冲 1.2s（设计稿）——`animate-pulse` 自带 2s，只覆盖时长。
            // 徽标圆点那边保持 2s（设计稿 `pulse 2s`），两处**不是**同一个数。
            style={step.state === 'current' ? { animationDuration: '1.2s' } : undefined}
          />
        ))}
      </span>

      {/* 底行：左 `progressLine`（四态文案由产出方算好，见契约）、右「查看进度 →」 */}
      <span className="flex w-full justify-between text-[11px] text-muted-foreground">
        <span data-m-progress="">{progressLine}</span>
        <span>{t('查看进度')} →</span>
      </span>
    </button>
  )
}
