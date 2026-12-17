import { useMemo, useState } from 'react'
import { fmtDayTime, fmtDuration } from '@/lib/format'
import { splitArgv } from '@/lib/utils'
import type { CwdOption, MobileCmdOption, TermSheetProps } from './contracts'
import { useI18n } from '@/i18n-react'
import { getLocale } from '@/i18n'
import { translateInputError } from '@/i18n'

/**
 * M8 · 终端发起弹层（14 号 §4.3 的 M8 行 + §五 5.8 验收基线 + `docs/client/移动端稳定id约定.md`）。
 *
 * ## 这条弹层在产品里的位置
 * 移动端**不是发起端、是观察端**（14 号 §一）：主场景是用户在手机终端里敲
 * `forge run … --open`，然后在浏览器里看进度。所以这个弹层的**主按钮是「复制命令」**，
 * 「从这里直接发起」是次要出口——设计稿的两颗按钮顺序与描边/实底也就是这个意思。
 *
 * ## 本组件是**纯展示 + 表单**，不自己发请求
 * 提交在外壳/M11（合同 `TermSheetProps` 的注释：与 PC 侧 `NewBuildDialog` 的分工一致）——
 * 本文件里**没有** `fetchPresets`/`postBuild`/`useCopy`：目录与命令候选都从 props 进来，
 * 复制动作是外壳的 `onCopy`（它才知道要不要顺带关弹层 + toast，设计稿的 `copyTerm` 就是那两步）。
 *
 * ## 两处契约里没有、但设计稿需要的东西（已在实施报告里单列）
 * 1. **没有「当前选中的是哪个候选」这个 prop**：`cmd` 只是一行文本，而预设行没有命令文本。
 *    在契约补上之前，选中态由本组件的**局部状态**承载（`pickedId`），并在挂载时按
 *    `cmd` 与历史行文本匹配一次——这样「在终端重跑」那种**预填**进来时能高亮对的那一行。
 * 2. **历史行没有 status**：设计稿那一列 6px 点是按这条构建的状态着色的
 *    （原型 `this.visual(h).dot`），而契约的 `history` 分支只给了 `command/at/durationMs`
 *    ⇒ 这里用中性点（`bg-border`），**不编一个颜色**（编出来的颜色看起来"是对的"）。
 */

/** 目录 chip 的选中态进 `data-state`（稳定 id 约定第 ③ 条：状态不靠 class 表达）。 */
export type TermChipState = 'selected' | 'idle'
/** 命令候选行的选中态。 */
export type TermCmdState = 'selected' | 'idle'

/** 设计稿 §5.8 的脚注，**逐字**（验收按文本比）。 */
export const TERM_SHEET_FOOTNOTE =
  '「从这里直接发起」走 PC 版同一接口（POST rerun / builds），受同样的命令白名单限制。'

/** 预览行前缀（设计稿里 `$ ` 是提示符，与命令本体不同色）。 */
export const TERM_PROMPT = '$ '

/**
 * 预览行：`$ cd <cwd> && forge run <cmd> --open`（§5.8 逐字）。
 *
 * 三种取值来源（优先级从高到低）：
 * 1. 选中的**预设**行 —— 预览的是这条 task 的**第一条主步骤**（那才是终端里真会跑的东西）；
 * 2. 选中的**历史**行 —— `command` 原样拼；
 * 3. 没有选中任何候选 —— 用外壳给的 `cmd` 原文（预填/手输那一支）。
 */
export function termPreviewLine(cwd: string, cmd: string): string {
  return `${TERM_PROMPT}cd ${cwd} && forge run ${cmd} --open`
}

/**
 * 命令候选行左侧那句 mono 文本。
 *
 * ⚠️ 预设行给的是 **task 名**，不是它内部某一步的 argv：契约的 `preset` 分支带的是
 * `PresetTask`（可能多步、可能带钩子），把它渲染成一条 `./gradlew …` 会让用户以为
 * 复制出去的命令**就是**这次要跑的东西——而服务端收的是 `{cwd, task}`。
 */
export function cmdOptionText(opt: MobileCmdOption): string {
  return opt.kind === 'history' ? opt.command.join(' ') : opt.task.name
}

/** 命令候选行右侧的 meta：历史 =「时间 · 时长」，预设 =「预设」（§5.8）。 */
export function cmdOptionMeta(opt: MobileCmdOption, nowMs: number): string {
  if (opt.kind === 'preset') return getLocale() === 'en-US' ? 'Preset' : '预设'
  const time = opt.at ? fmtDayTime(opt.at, nowMs) : null
  const dur = opt.durationMs != null ? fmtDuration(opt.durationMs) : null
  return [time, dur].filter(Boolean).join(' · ')
}

/**
 * 命令候选行左侧那个 6px 点的颜色。
 *
 * 🔴 **设计稿那一列是按状态着色的**（原型 `this.visual(h).dot`：成功绿 / 失败红 / 进行中蓝），
 * 而契约的 `history` 分支只给了 `command/at/durationMs`——**没有 status**
 * ⇒ 这里只能给中性色。**不编一个颜色**：编出来的点看起来"是对的"，而它表达的信息是假的。
 * （要恢复设计稿的效果，需要在 `MobileCmdOption.history` 上加 status，见实施报告。）
 */
export const CMD_OPTION_DOT_CLASS = 'bg-border'

export function TermSheet({
  open,
  cwds,
  cmds,
  cwd,
  cmd,
  disabledReason,
  submitting,
  error,
  onClose,
  onPickCwd,
  onPickCmd,
  onCopy,
  onSubmit,
}: TermSheetProps) {
  const { t, raw } = useI18n()
  // 挂载/换批次时按 `cmd` 认一次"预填命中的那一行"（见文件头第 1 条）。
  const [pickedId, setPickedId] = useState<string | null>(() => {
    const hit = cmds.find((o) => o.kind === 'history' && o.command.join(' ') === cmd)
    return hit ? hit.id : null
  })

  const picked = useMemo(() => cmds.find((o) => o.id === pickedId) ?? null, [cmds, pickedId])

  // 提交体：选中预设 ⇒ `{cwd, task}`；选中历史行 ⇒ **直接用那条行的 argv**
  // （⚠️ 不要"拼成一行再切回来"：`-Pfoo=a b` 这种带空格的参数会被切散，而两个方向都不会报错）；
  // 没有选中任何候选 ⇒ 把 `cmd` 原文交给共享的 `splitArgv`（与 PC 侧同一份切分实现）。
  const parsed = useMemo(() => splitArgv(cmd), [cmd])
  /** 预览行里的命令：有选中项就用它，否则用外壳给的原文。 */
  const previewCmd = picked ? cmdOptionText(picked) : cmd
  const textUsable = parsed.argv.length > 0 && !parsed.error
  const canSubmit = !disabledReason && !submitting && (picked != null || textUsable)

  /** 「直接发起」为什么点不动。**必须说得出原因**（合同 `disabledReason`/`error` 的注释：
   *  只变灰不给理由时，用户会以为是自己哪里没填对）。选中的候选本身可用时，
   *  不再报"输入框那行切分失败"——那行这一刻根本没被用到。 */
  const blockText = disabledReason ?? (submitting ? t('正在提交…') : picked == null ? translateInputError(parsed.error, getLocale()) : null)

  const submit = () => {
    if (!canSubmit) return
    if (picked?.kind === 'preset') onSubmit({ cwd, task: picked.task.name })
    else if (picked?.kind === 'history') onSubmit({ cwd, command: picked.command })
    else onSubmit({ cwd, command: parsed.argv })
  }

  if (!open) return null

  /**
   * 🔴 N1（visual-qa 用真实数据发现）：**这层弹层必须自己限高**，否则顶部会被推出视口、且没有滚动出口。
   *
   * 实测（59 个目录 / 63 个 chip）：弹层高 **1467px**、`top = −623px`（视口 844）——
   * 标题、说明文案、chips 的上半部分全被推出屏幕；而当时 `overflow-y` 是 `visible`
   * ⇒ `scrollHeight == clientHeight`，**一个滚动出口都没有**。
   *
   * ⚠️ **设计稿本身没解决这件事**（`design-src/Client-Web-移动端.dc.html:219` 那个面板就是
   * `max-height:none`）——原型只有 3 个目录，所以缺口从没暴露。这是**有意偏离原型**，
   * 与 PC 版 v2 的 Q4 是同一类问题、同一套解法（那边是 `#nb-cwds` 限高 104px + 滚动）。
   *
   * 两道防线，**缺一不可**：
   * 1. **chips 区单独限高 104px + 滚动**（与 PC 同值）：真实数据下唯一会无限增长的就是它。
   *    只限住它，标题 / 说明 / 预览 / 按钮就都留在视口内 —— 提交按钮实测 `top=739`
   *    **本来就是看得见的**，所以**不能**改成"整层一起滚"，那反而会把还能用的部分改坏。
   * 2. **面板整体 `max-h-[85vh]` + `overflow-y-auto` 兜底**：capped chips 之后仍有别的
   *    **无界子项**（命令候选的行数、超长 cwd 的预览行）能把这层重新撑爆 ——
   *    那时至少还留着一个滚动的出口。内容没超 85vh 时它是**惰性的**，正常数据一个像素都不动。
   */
  return (
    <div
      data-state="open"
      className="absolute inset-0 z-50 flex items-end bg-black/50"
      onClick={onClose}
    >
      {/* 面板本体：点它不该关（设计稿的 `stop`）。 */}
      <div
        id="m-sheet-term"
        role="dialog"
        aria-modal="true"
        aria-label={t('在终端发起构建')}
        className="animate-in slide-in-from-bottom scroll-thin flex max-h-[85vh] w-full flex-col gap-3 overflow-y-auto rounded-t-[16px] bg-background px-4 pt-2 pb-[calc(16px+env(safe-area-inset-bottom))] text-foreground duration-200"
        onClick={(e) => e.stopPropagation()}
      >
        {/* 抓手 36×4（§5.8）。 */}
        <div className="mx-auto mb-1 h-1 w-9 rounded-full bg-border" />

        <div className="text-[15px] font-semibold">{t('在终端发起构建')}</div>
        <div className="text-xs leading-[1.6] text-muted-foreground">
          {t('复制到手机终端（Termux / iSH / SSH 到你的电脑）运行。构建一提交，这页几秒内出现记录并进入进度；')}
          <code className="mx-1 rounded bg-secondary px-1.5 py-0.5 font-mono">--open</code>
          {t('会自动打开进度链接。')}
        </div>

        {/* 目录 chips：选中 = primary 实底。空列表 ⇒ 整块不渲染（不写占位文案）。
            🔴 N1：**此处必须限高**（见上面那段注释）——真实数据下 63 个 chip 会把这层撑到 1467px。
            ⚠️ 限高**只加在容器上**，`cwds.map` 一个都不许裁：
            「少渲染几个 chip」也能把高度压下去，但那是**把数据藏起来**，
            而界面上看起来与"修好了"完全一样（视觉-qa 那条 59 目录的用例就是为这个写的）。 */}
        {cwds.length ? (
          <div className="scroll-thin flex max-h-[104px] flex-wrap gap-1.5 overflow-y-auto" data-m-term-cwds="">
            {cwds.map((c) => (
              <CwdChip key={c.cwd} option={c} selected={c.cwd === cwd} onPick={onPickCwd} />
            ))}
          </div>
        ) : null}

        {/* 命令候选：历史 / 预设两类，行高 ≥44px。 */}
        {cmds.length ? (
          <div className="flex flex-col gap-1">
            {cmds.map((o) => (
              <CmdRow
                key={o.id}
                option={o}
                selected={o.id === pickedId}
                onPick={(opt) => {
                  setPickedId(opt.id)
                  onPickCmd(opt)
                }}
              />
            ))}
          </div>
        ) : null}

        <div
          id="m-term-preview"
          // `overflow-wrap:anywhere` 用任意属性写：设计稿逐字是这个值（`break-words` 是
          // `break-word`，在长 cwd 上换行位置不同，而这一格正是验收会量宽度的地方）。
          className="rounded-[10px] border border-border bg-log-bg px-3 py-2.5 font-mono text-xs leading-[18px] text-log-fg [overflow-wrap:anywhere]"
        >
          <span className="text-[#71717a]">{TERM_PROMPT}</span>
          {`cd ${cwd} && forge run ${previewCmd} --open`}
        </div>

        {/* 写操作不可用（断开 / 还没有记录）：**在弹层里说清原因**。 */}
        {blockText ? (
          <div id="m-term-blocked" className="rounded-lg border border-warn-bd bg-warn-bg px-2.5 py-2 text-xs text-warn">
            {blockText}
          </div>
        ) : null}

        {/* 被服务端拒绝的原因（**原样展示**）。合同注释：这是预期路径，不显示会让用户以为点空了。 */}
        {error ? (
          <div id="m-term-error" className="rounded-lg border border-err-bd bg-err-bg px-2.5 py-2 text-xs break-words text-destructive">
            {error}
          </div>
        ) : null}

        <div className="flex gap-2">
          <button
            type="button"
            id="m-term-copy"
            onClick={onCopy}
            className="h-11 flex-1 rounded-[10px] bg-primary text-sm font-medium text-primary-foreground"
          >
            {t('复制命令')}
          </button>
          <button
            type="button"
            id="m-term-submit"
            onClick={submit}
            disabled={!canSubmit}
            title={canSubmit ? undefined : (blockText ?? t('先选一条命令'))}
            data-state={submitting ? 'submitting' : 'idle'}
            className="h-11 flex-1 rounded-[10px] border border-border bg-background text-sm font-medium disabled:cursor-not-allowed disabled:opacity-50"
          >
            {submitting ? t('发起中…') : t('从这里直接发起')}
          </button>
        </div>

        <div className="text-[11px] text-muted-foreground">{TERM_SHEET_FOOTNOTE}</div>
      </div>
    </div>
  )
}

/** 一个目录 chip。`data-m-term-cwd` 是稳定钩子（约定第 ② 条：同类多个用 data-*）。 */
export function CwdChip({
  option,
  selected,
  onPick,
}: {
  option: CwdOption
  selected: boolean
  onPick: (cwd: string) => void
}) {
  const state: TermChipState = selected ? 'selected' : 'idle'
  return (
    <button
      type="button"
      data-m-term-cwd={option.cwd}
      data-state={state}
      aria-pressed={selected}
      onClick={() => onPick(option.cwd)}
      className={[
        'h-8 max-w-full truncate rounded-lg border px-2.5 font-mono text-xs',
        selected
          ? 'border-transparent bg-primary text-primary-foreground'
          : 'border-border bg-transparent text-foreground',
      ].join(' ')}
    >
      {option.cwd.split('/').filter(Boolean).pop() ?? option.cwd}
    </button>
  )
}

/** 一条命令候选。行高 ≥44px（§5.8），右 meta 由 {@link cmdOptionMeta} 给。 */
export function CmdRow({
  option,
  selected,
  onPick,
}: {
  option: MobileCmdOption
  selected: boolean
  onPick: (opt: MobileCmdOption) => void
}) {
  const { raw } = useI18n()
  const state: TermCmdState = selected ? 'selected' : 'idle'
  // 时间列用的是"此刻"——`fmtDayTime` 需要一个 now 才能给「今天 14:29」这种相对形态。
  // 契约里没有 `nowMs`（弹层是短命覆盖层，用挂载这一刻的时刻是对的），见实施报告。
  const meta = cmdOptionMeta(option, Date.now())
  return (
    <button
      type="button"
      data-m-term-cmd={option.id}
      data-state={state}
      data-kind={option.kind}
      aria-pressed={selected}
      onClick={() => onPick(option)}
      className={[
        'flex min-h-11 items-center gap-2 rounded-[10px] border px-2.5 py-2 text-left',
        selected ? 'border-ring bg-accent' : 'border-border bg-transparent',
      ].join(' ')}
    >
      <span className={`size-1.5 shrink-0 rounded-full ${CMD_OPTION_DOT_CLASS}`} data-m-term-dot />
      <span className="min-w-0 flex-1 truncate font-mono text-xs">{cmdOptionText(option)}</span>
      <span className="shrink-0 text-[11px] whitespace-nowrap text-muted-foreground">{raw(meta)}</span>
    </button>
  )
}
