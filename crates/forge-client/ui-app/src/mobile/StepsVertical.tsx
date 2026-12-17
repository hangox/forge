import { fmtDuration } from '@/lib/format'
import type { StageStep, StageTiming, StepState } from '@/lib/stages'
import type { StepsVerticalProps } from './contracts'
import { useI18n } from '@/i18n-react'

/**
 * 五段**纵向**时间线（M4 的第二半；14 号 §5.4）。
 *
 * 与 PC 版的 `components/detail/StageBar.tsx` 是**同一个模型的两副画法**：数据都来自
 * `stageBar()`（五段 + 每段 `StepState`），差别只在几何 —— PC 是横排五格，这里是竖排五行。
 * 所以这两边**不该各自推导状态**：状态是 `steps[i].state`，这里只负责画。
 *
 * ## 稳定属性（约定 ③，`contracts.ts` 的 `StepsVerticalProps` 注释里也写了）
 * 每行 `data-m-step-row` + `data-stage="<StageKey>"` + `data-state="<StepState>"`，
 * **逐字沿用 PC 版 `StageBar.tsx:57-58` 的形态**。颜色只是表现，断言只认这两个属性 ——
 * 靠颜色断言的判据在改配色时会**静默失去判别力**（这正是约定 ③ 存在的理由）。
 */

/**
 * 六种状态的行样式。
 *
 * 🔴 `satisfies Record<StepState, string>`：`lib/stages.ts` 哪天加了第七种 `StepState`，
 * **这里当场编译报错**。写成 `default` 兜底的话，新状态会被静默画成"未到"那一档 ——
 * 界面上看起来只是"这一段没走"，不会有任何东西报错（CLAUDE.md §117）。
 *
 * ⚠️ 与 PC 版 `STAGE_STEP_CLASS` 有两处**有意不同**，都以 14 号 §5.4 + 设计稿为准：
 * - `failed` 用的是设计稿的 `--err-bg`/`--err-bd`（PC 用的是 `destructive/10`、`/40` 那套 alpha）；
 * - `pending` 的点是 `--border`（PC 用 `muted-foreground`）。
 */
const ROW_CLASS = {
  pending: 'border-border bg-card text-muted-foreground',
  done: 'border-border bg-card text-foreground',
  current: 'border-ring bg-accent text-accent-foreground',
  failed: 'border-err-bd bg-err-bg text-destructive',
  // 疑似中断 / 被打断：**有意共用 warn 系**（设计稿 §5.3 的"中断 = warn 系"）——
  // 但副行文案不同（「已取消」 vs 耗时），两者是不同的处境，不要合并。
  stale: 'border-warn-bd bg-warn-bg text-warn',
  canceled: 'border-warn-bd bg-warn-bg text-warn',
} satisfies Record<StepState, string>

const DOT_CLASS = {
  pending: 'bg-border',
  done: 'bg-ok',
  current: 'bg-primary',
  failed: 'bg-destructive',
  stale: 'bg-warn',
  canceled: 'bg-warn',
} satisfies Record<StepState, string>

export function StepsVertical({ steps, timings, terminal, now, errCode }: StepsVerticalProps) {
  const { raw } = useI18n()
  return (
    <div className="flex flex-col overflow-hidden rounded-[10px] border border-border bg-card" id="m-steps">
      {steps.map((step) => {
        const timing = timings.find((t) => t.key === step.key)
        // 「还在走」= 当前段 + 未终态。两个条件缺一不可：终态之后当前段不会再动，
        // 这时候还让它脉冲/带「…」就是在说一件已经结束的事还在进行（PC 侧同一条判据）。
        const running = step.state === 'current' && !terminal
        return (
          <div
            key={step.key}
            data-m-step-row=""
            data-stage={step.key}
            data-state={step.state}
            className={`flex min-h-[38px] items-center gap-2.5 border-t px-3 transition-colors ${ROW_CLASS[step.state]}`}
          >
            {/* 左侧竖线 + 圆点。竖线 `absolute inset-y-0` 让它在整行高度里贯通（设计稿
                是 `top:0;bottom:0`），圆点用 `shadow` 而不是 `border` 描边 —— 描边会改变
                盒子尺寸，把 8px 撑成 12px。 */}
            <span className="relative flex w-3 justify-center self-stretch">
              <span className="absolute inset-y-0 w-px bg-border" />
              <span
                data-m-step-dot=""
                className={`relative size-2 self-center rounded-full shadow-[0_0_0_2px_var(--card)] ${DOT_CLASS[step.state]}${
                  running ? ' animate-pulse' : ''
                }`}
              />
            </span>
            <span className="w-9 shrink-0 text-[12px] font-semibold">{raw(step.label)}</span>
            {/* 副行带稳定钩子 `data-m-step-sub`：它是「当前段带「…」」这条判据的锚点。
                没有它的话只能靠 `span:last-child` 之类的**位置**选择器，而位置选择器在
                加一个装饰元素时会静默指到别处（`rail > dot` 恰好也是某个 `span:last-child`）。 */}
            <span
              className="min-w-0 flex-1 truncate text-right font-mono text-[11px] tabular-nums opacity-85"
              data-m-step-sub=""
            >
              {raw(stepSub(step, timing, running, now, errCode))}
            </span>
          </div>
        )
      })}
    </div>
  )
}

/**
 * 右侧 mono 副行。
 *
 * 🔴 **当前段的数字必须跟着 `now` 涨**——这正是契约里 `now` 是必填的原因
 * （`contracts.ts` 的注释：不依赖 `now` 变化重渲染的话，日志在涨而耗时不涨，
 * 看起来就像"卡住了"）。所以当前段且未终态时**用 `startMs` 现算**，不读 `durationMs`
 * ——后者是上游用某一次 `nowMs` 算出来的快照，每帧都渲染同一个数。
 */
function stepSub(step: StageStep, timing: StageTiming | undefined, running: boolean, now: number, errCode?: string): string {
  // 被打断的那一段：文案是「已取消」而不是耗时（PC 侧同款）。
  // ⚠️ 不写「无事件 N 分钟」：那是 stale（疑似中断）的说法，两件事。
  if (step.state === 'canceled') return '已取消'
  // 失败段：设计稿要的是**错误码**（§5.4）。可靠来源是**事件流**里的 `error` 事件
  //（`failureInfo(envelopes).code`，由 M11 经 props 传进来）——`meta.errorCode` 是
  // "选中那一刻"的快照，构建进行中往往是空的，所以不能从这里读 `sel`。
  // ⚠️ 拿不到就**不编**：退化成耗时（上面那条 `—` 同理）。契约把这一格定成可选，就是这个意思。
  if (step.state === 'failed' && errCode) return errCode
  if (running && timing?.startMs != null) return `${fmtDuration(now - timing.startMs)} …`
  const text = fmtDuration(timing?.durationMs ?? step.durationMs)
  return running ? `${text} …` : text
}
