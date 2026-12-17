import { fmtBytes, fmtDuration } from '@/lib/format'
import { fmtStageDuration } from './derive'
import { activeSyncProgress } from '@/lib/network'
import { STAGE_ORDER, type StageBar as StageBarData, type StageKey, type StepState } from '@/lib/stages'
import type { Artifact, Envelope } from '@/lib/types'
import { artifactSummary, failureInfo, queueInfo } from './derive'

/**
 * 五段阶段条（提交 → 同步 → 排队 → 构建 → 产物）。段的**状态与耗时全部来自
 * `lib/stages.ts`**（那里是判据所在），这里只负责把 13 号 §5.3 的配色与副行摆出来。
 *
 * ## 配色：能用 token 就用 token，不能用就写字面色值（这里踩过一次）
 * 🔴 初版用的是 `bg-emerald-600` / `bg-sky-600` / `bg-violet-600`，注释还写着"与设计稿 token
 * 逐字节同值、换过去零视觉差异"——**那是错的**（reviewer F1 实测）。Tailwind v4 的调色板是
 * **oklch**，与设计稿 §5.1 给的那组 v3 十六进制不是一回事：实测 `bg-emerald-600` = **#009966**，
 * 而设计稿 `--ok` = **#059669**（M1 的 index.css 里记着同一组对照）。
 * 后果不是"稍微偏一点"，而是**同一屏出现两个色号的同一个绿**（同步段一个、徽标一个）。
 * ⇒ 同步段与「完成」点用 M1 的 token `bg-ok`；构建段 #0284c7 / 拉产物段 #7c3aed 没有
 * 对应 token，**直接写字面值**（`bg-[#0284c7]`），不要用会解析成错误颜色的内置类名。
 * ⚠️ `bg-ok` / `bg-warn` / `bg-warn-bg` / `border-warn-bd` **只在 M1 的 `@theme` 映射存在时
 * 才生成**（`--color-ok: var(--ok)` 那几行）。本分支单独构建时它们不会被生成 ⇒ 那几处会是
 * 透明。合并顺序上必须与 M1 同时存在（M1 已在 web-shell 分支，合并时一起进）。
 *
 * ⚠️ 副行在主区窄于 720px 时隐藏（设计稿 §6 的长文本边界）：用 `@max-[720px]:hidden`
 * 交给 CSS——**容器查询**量的是主区宽度（祖先上挂了 `@container`，见 `JobDetail`），
 * 不是视口宽度（M4：侧栏 340px 时视口没窄、主区早就窄了）。
 */
export function StageBar({
  bar,
  envelopes,
  artifacts,
  now,
  lastEventAt,
  showSubs = true,
}: {
  bar: StageBarData
  envelopes: Envelope[]
  artifacts: Artifact[]
  /** `useNow(1000)`：疑似中断的副行要「无事件 N 分钟」，N 得跟着走。 */
  now?: number
  /** 最后一条事件的时刻（口径与顶部徽标一致，由调用方用 `lastEventAtMs()` 算好）。 */
  lastEventAt?: number
  showSubs?: boolean
}) {
  const subs = stepSubs(bar, envelopes, artifacts, { now, lastEventAt })
  const failure = failureInfo(envelopes)

  return (
    <div className="flex shrink-0 gap-1.5 px-5 pb-3" id="detail-stage-bar">
      {STAGE_ORDER.map((key) => {
        const step = bar.steps.find((s) => s.key === key)
        if (!step) return null
        const state = step.state
        return (
          <div
            key={key}
            data-stage={key}
            data-state={state}
            className={`min-w-0 flex-1 rounded-md border px-2.5 py-2 transition-colors ${STAGE_STEP_CLASS[state]}`}
          >
            <div className="flex items-center gap-1.5 text-[11px] font-semibold">
              <span className={`size-1.5 rounded-full ${STAGE_DOT_CLASS[state]}${state === 'current' ? ' animate-pulse' : ''}`} />
              <span className="truncate">{step.label}</span>
            </div>
            {showSubs ? (
              <div className="stage-sub mt-0.5 truncate font-mono text-[11px] tabular-nums opacity-85 @max-[720px]:hidden">
                {state === 'failed' && failure
                  ? // 失败段同样保留已用时间（如「INFRA · 12 秒」），否则失败那一刻用了多久就丢了
                    [failure.code, subs[key] ?? (step.durationMs != null ? fmtStageDuration(step.durationMs) : null)]
                      .filter(Boolean)
                      .join(' · ')
                  : state === 'canceled'
                    ? '已取消'
                    : // 「…」后缀 = 设计稿的"这一段还在走"标记，**只在当前段加**，而且在这里
                      // **统一加一处**：原先 sync/queue/artifact 三个分支各自在 `stepSubs` 里
                      // 拼过一次，于是 `build` / `submit` 走到 fallback 时**没有后缀**
                      //（visual-qa m5 的补充）。各拼一遍就必然漏分支，收在一处不会。
                      withRunningSuffix(subs[key] ?? fmtStageDuration(step.durationMs), state === 'current')}
              </div>
            ) : null}
          </div>
        )
      })}
    </div>
  )
}

/**
 * 当前段的副行加「…」（设计稿：进行中的那一段带这个后缀）。
 * 已经在别处带了的不重复加——判据是"末尾是不是已经有一个"，不用 `endsWith` 精确匹配空白。
 */
function withRunningSuffix(text: string, running: boolean): string {
  if (!running) return text
  return text.trimEnd().endsWith('…') ? text : `${text} …`
}

/** 副行：进行中的那一段给"在动"的具体数字，其余给耗时（拿不到就是「—」，不编造）。 */
function stepSubs(
  bar: StageBarData,
  envelopes: Envelope[],
  artifacts: Artifact[],
  clock: { now?: number; lastEventAt?: number },
): Partial<Record<StageKey, string>> {
  const subs: Partial<Record<StageKey, string>> = {}
  const current = bar.current

  // 疑似中断：副行说「无事件 N 分钟」而不是耗时——设计稿 §5.3 明写。
  // ⚠️ 这一格比"耗时"重要得多：12 小时 26 分那个数字**看起来像还在跑**，
  //   而用户真正需要知道的是"多久没有新事件了"。两个时钟都拿得到才算（缺一个就不写，
  //   不编造一个 0）。
  if (clock.now != null && clock.lastEventAt != null) {
    const staleStep = bar.steps.find((st) => st.state === 'stale')
    if (staleStep) subs[staleStep.key] = `无事件 ${fmtDuration(Math.max(0, clock.now - clock.lastEventAt))}`
  }

  if (current === 'sync') {
    const p = activeSyncProgress(envelopes, Date.now())
    if (p) {
      const total = Number(p.bytesTotal || 0)
      const sent = Number(p.bytesSent || 0)
      const pct = total > 0 ? `${Math.min(100, Math.floor((sent * 100) / total))}%` : '准备中'
      subs.sync = `${pct} · ${fmtBytes(sent)} / ${fmtBytes(total)}`
    }
  }
  // 同步段始终带上已用时间（精确到秒，口径同构建段的 fmtStageDuration）：
  // 进行中时 durationMs 随 nowMs 每秒走字；拿不到时长就不拼，不编造。
  const syncStep = bar.steps.find((st) => st.key === 'sync')
  if (syncStep?.durationMs != null && syncStep.state !== 'stale') {
    const elapsed = fmtStageDuration(syncStep.durationMs)
    subs.sync = subs.sync ? `${elapsed} · ${subs.sync}` : elapsed
  }
  if (current === 'queue') {
    const q = queueInfo(envelopes)
    if (q) {
      const pos = q.position != null ? `第 ${q.position} 位` : ''
      const eta = q.etaMs != null ? `约 ${fmtDuration(q.etaMs)}` : ''
      subs.queue = [pos, eta].filter(Boolean).join(' · ')
    }
  }
  // 产物段：**完成态也要给「N 个 · 48.2 MB」**（设计稿 m5 明写），
  // 而不是拉取耗时（那个数字在右栏「产物」卡的右上角另有一份）。进行中时加省略号。
  const art = artifactSummary(artifacts)
  if (art) subs.artifact = art
  if (bar.unknownStatus) subs.submit = '状态未知'
  return subs
}

/**
 * 步进器每一格的样式（设计稿 §5.3）。
 *
 * 🔴 **穷尽映射而不是"宽类型 + default 兜底"**（reviewer F2）：这三个函数原先收的是
 * `string` 并带 `default` 分支，于是"协议/状态机新增一个值"会被**静默**画成"未到"——
 * 编译不报错、测试也不红。用 `satisfies Record<StepState, …>` 之后，少一个键或多一个键
 * 都是编译期失败（同 `lib/stages.ts` 的 `JOB_STATUS_STAGE`、`detail/derive.ts` 的
 * `JOB_STATUS_LABEL` 一个模式）。
 */
export const STAGE_STEP_CLASS = {
  // 未到：card 底 + border 边 + muted 字
  pending: 'border-border bg-card text-muted-foreground',
  done: 'border-border bg-card text-foreground',
  current: 'border-ring bg-accent text-accent-foreground',
  failed: 'border-destructive/40 bg-destructive/10 text-destructive',
  stale: 'border-warn-bd bg-warn-bg text-warn',
  // 被取消的那一段：与"疑似中断"同一套 warn 系（设计稿 §5.3 的"中断 = warn 系"），
  // 但副行写「已取消」而不是「无事件 N 分钟」——两者是不同的处境。
  canceled: 'border-warn-bd bg-warn-bg text-warn',
} satisfies Record<StepState, string>

export const STAGE_DOT_CLASS = {
  pending: 'bg-muted-foreground',
  done: 'bg-ok',
  current: 'bg-primary',
  failed: 'bg-destructive',
  stale: 'bg-warn',
  canceled: 'bg-warn',
} satisfies Record<StepState, string>

/** 耗时条的段颜色（设计稿 §5.3）。导出给右栏「本次耗时」卡复用，避免两处各写一遍。 */
export const SEGMENT_COLOR = {
  // 提交与排队共用一个中性色是设计稿指定的（§5.3），不是漏了区分。
  submit: 'bg-muted-foreground',
  queue: 'bg-muted-foreground',
  sync: 'bg-ok',
  build: 'bg-[#0284c7]',
  artifact: 'bg-[#7c3aed]',
} satisfies Record<StageKey, string>

export function segmentColor(key: StageKey): string {
  return SEGMENT_COLOR[key]
}
