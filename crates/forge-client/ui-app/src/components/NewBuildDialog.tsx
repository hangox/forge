import { useEffect, useMemo, useRef, useState } from 'react'
import { Loader2 } from 'lucide-react'
import { Button } from '@/components/ui/button'
import { ModalShell } from '@/components/Feedback'
import { fetchPresets } from '@/lib/api'
import { fmtAgo, fmtRemoteCommand } from '@/lib/format'
import { presetBlocks, splitArgv } from '@/lib/utils'
import type { PresetTask, Presets } from '@/lib/types'
import { useI18n } from '@/i18n-react'
import { getLocale } from '@/i18n'
import { translateInputError } from '@/i18n'

/**
 * 「发起构建」对话框（设计稿：560px，工作目录 chips / 方式 / 命令或 task / 历史命令）。
 *
 * ## 职责边界
 * 这个组件**只负责表单**：提交动作在外壳（`App`）——乐观插入、选中、toast 都在那边。
 * 服务端拒绝的原因（409/400 的**纯文本**体）由外壳放进 `submitError` 显示在框内，
 * **对话框保持打开**，用户能就地改（关掉再开一次等于让他重填一遍）。
 *
 * ## 两条与设计稿不同的地方（都是有意的，改动前先读）
 * ① **命令框要给 argv 预览**：`POST /api/builds` 收的是 argv 数组（不经 shell），
 *    而用户敲的是一行文本 ⇒ 必须在前端切分（`splitArgv`）。引号/转义的切法对用户
 *    不是显然的，所以把切分结果原样展示一行；**未闭合的引号直接报错、不猜**
 *    （两种猜法跑出的是两个不同的命令）。
 * ② **跑不了的预设禁用并写明原因**：本阶段只接通"单步、无 prepare、无钩子"的 task。
 *    不在这一侧判的话，用户会收到子进程"启动后立刻退出"这种看不出所以然的原因。
 */
export function NewBuildDialog({
  open,
  onClose,
  cwds,
  defaultCwd,
  historyOf,
  submitting,
  submitError,
  submitRaw = null,
  onSubmit,
  disabledReason = null,
}: {
  open: boolean
  onClose: () => void
  /** 已知工作目录（来自 `/api/jobs` 聚合），新的在前。 */
  cwds: Array<{ cwd: string; project: string }>
  /** 预选目录（当前选中的构建所在的目录）。 */
  defaultCwd: string | null
  /**
   * **按目录**取该目录最近用过的命令（新的在前）。
   *
   * 🔴 这里收的是**函数**而不是算好的数组（2026-09-12 真机复核发现）：
   * 数组版由外壳按「`newBuildCwd` ?? 当前选中那条的 cwd」算，而那两样在**没选中任何构建**时
   * 都是空 ⇒ 预填恒为空、提交按钮恒禁用，**而单测全绿**（测试直接把数组喂进来，绕过了外壳那段推导）。
   * 目录是**对话框自己的状态**（用户点 chip 就变），所以"哪个目录 → 哪段历史"必须在这里算。
   */
  historyOf: (cwd: string) => Array<{ id: string; command: string[]; status: string; startedAt?: number | null }>
  submitting: boolean
  /** 上一次提交被服务端拒绝的原因（**原样展示，不加工**）。 */
  submitError: string | null
  /**
   * 那次失败的**原始输出**（服务端字段名 `stderr`，为空时是 stdout 兜底）。
   *
   * 🔴 为什么要单独一块（visual-qa M15）：`submitError` 是给用户看的人话，而**机器细节
   * 只在原始输出里**——`forge` 子进程退出得太快时，人话是"进程启动后立刻退出"，
   * 真正能定位的东西（栈、配置报错、shell 那句）全在下面那块。只显示人话等于把
   * "为什么"丢掉了，而用户没有任何入口能看到它。
   * 标签写「查看原始输出」**不是**"查看 stderr"：为空时这里放的是 stdout。
   */
  submitRaw?: string | null
  onSubmit: (body: { cwd: string; command?: string[]; task?: string }) => void
  /**
   * 写操作不可用的原因（B3 断开 / B4 这台机器上还没有记录）。带值时**提交键禁用并说明原因**。
   * ⚠️ 这两件事都**不是**本组件的判断：这里只渲染外壳给的结论（谁写按钮谁知道策略）。
   */
  disabledReason?: string | null
}) {
  const { t, locale } = useI18n()
  const [cwd, setCwd] = useState<string>('')
  const [mode, setMode] = useState<'cmd' | 'task'>('cmd')
  const [cmdText, setCmdText] = useState('')
  /** 用户**手改过**命令框吗？（手改之后不再被预填覆盖，见下面那条 effect）。 */
  const touchedCmdRef = useRef(false)
  const [taskName, setTaskName] = useState<string | null>(null)
  const [taskOpen, setTaskOpen] = useState<string | null>(null)
  const [presets, setPresets] = useState<Presets | null>(null)
  const [presetsErr, setPresetsErr] = useState<string | null>(null)
  const [loadingPresets, setLoadingPresets] = useState(false)

  // 打开时选默认目录；已经有选择时不动（用户可能刚切过去）。
  useEffect(() => {
    if (!open) return
    setCwd((cur) => cur || defaultCwd || cwds[0]?.cwd || '')
  }, [open, defaultCwd, cwds])

  const history = historyOf(cwd)
  /**
   * 🔴 **命令框预填该目录最近一条命令**（visual-qa M14）。
   *
   * 不预填的代价不只是"少填一次"：`canSubmit` 要求命令非空 ⇒ **提交按钮默认是禁用的**，
   * 用户进来先看到一颗点不动的按钮，而设计稿给的是"进来就能发"。
   *
   * ⚠️ 两条边界：
   * - 依赖的是**派生出的字符串** `firstCmd` 而不是 `history` 数组——外壳每次渲染都会新建
   *   那个数组，依赖数组本身会让这条 effect 每渲染都跑一次；
   * - 用户**手改过**就不再覆盖（`touchedCmdRef`），否则 3 秒轮询刷到新 jobs 时会把
   *   正在敲的命令换掉——那种"字自己变了"没有解释，比不预填糟得多。
   */
  const firstCmd = history[0]?.command?.length ? fmtRemoteCommand(history[0].command) : ''
  // ① **打开 / 换目录** ⇒ 允许重新预填（清掉"手改过"的标记）。
  useEffect(() => {
    if (!open) return
    touchedCmdRef.current = false
  }, [open, cwd])
  // ② 预填本身。🔴 **`touchedCmdRef` 只在 ① 里复位，不在这条里**——第一版把它写在同一条
  // effect 里，于是"轮询刷到新 history ⇒ `firstCmd` 变了 ⇒ 这条 effect 跑 ⇒ 顺手把标记清了
  // ⇒ 覆盖用户正在敲的命令"。**是新写的 M14 回归用例当场抓住的**（`history` 变化后输入框
  // 从 `./gradlew myOwnTask` 变回 `./gradlew otherTask`）。
  // ⇒ 教训：**"什么时候允许覆盖"和"覆盖成什么"是两件事，写在一条 effect 里就会互相污染。**
  useEffect(() => {
    if (!open || touchedCmdRef.current) return
    setCmdText(firstCmd)
  }, [open, firstCmd])

  // 打开时清掉上一次的失败原因与提交态残留（否则重开一次会看到上一次的红字）。
  useEffect(() => {
    if (open) return
    setTaskName(null)
    setTaskOpen(null)
  }, [open])

  // task 预设按**所选工作目录**读（同一个 project 的不同 worktree 配置可以不同）。
  useEffect(() => {
    if (!open || mode !== 'task' || !cwd) return
    let alive = true
    setLoadingPresets(true)
    setPresetsErr(null)
    fetchPresets(cwd)
      .then((p) => {
        if (alive) setPresets(p)
      })
      .catch((e: unknown) => {
        // 🔴 服务端那句话（409：没有 .forge/config.toml）**原样给用户**——
        // 它就是"该去哪个目录跑 forge"的指引，不能换成"加载失败"。
        if (alive) setPresetsErr(String((e as Error)?.message ?? e))
      })
      .finally(() => {
        if (alive) setLoadingPresets(false)
      })
    return () => {
      alive = false
    }
  }, [open, mode, cwd])

  const parsed = useMemo(() => splitArgv(cmdText), [cmdText])

  const taskList = presets?.cwd === cwd ? presets.tasks : []
  const pickedTask = taskList.find((t) => t.name === taskName) ?? null
  const pickedBlocks = pickedTask ? presetBlocks(pickedTask) : []

  const folder = (cwd || '').replace(/\/+$/, '').split('/').pop() || cwd

  const canSubmit =
    !submitting &&
    !disabledReason &&
    !!cwd &&
    (mode === 'cmd' ? parsed.argv.length > 0 && !parsed.error : !!pickedTask && pickedBlocks.length === 0)

  const submitLabel = submitting ? t('发起中…') : t('发起构建')

  return (
    <ModalShell
      open={open}
      title={t('发起远程构建')}
      width="lg"
      onDismiss={onClose}
      footer={
        <div className="flex justify-end gap-2">
          <Button type="button" variant="outline" id="new-build-cancel" onClick={onClose}>
            {t('取消')}
          </Button>
          <Button
            type="button"
            id="new-build-submit"
            disabled={!canSubmit}
            title={disabledReason ?? undefined}
            onClick={() => {
              if (mode === 'cmd') onSubmit({ cwd, command: parsed.argv })
              else if (pickedTask) onSubmit({ cwd, task: pickedTask.name })
            }}
          >
            {submitLabel}
          </Button>
        </div>
      }
    >
      <div className="grid grid-cols-[72px_minmax(0,1fr)] items-center gap-x-3 gap-y-2 text-xs">
        <span className="text-muted-foreground">{t('工作目录')}</span>
        {/* 🔴 **限高 + 滚动**（visual-qa Q4）：真实数据下有 50+ 个工作目录，chips 换行后
            会把对话框撑到 700px 以上、把下面的「方式 / 命令 / 提交」全推出屏幕。
            限高之后最上面那一组仍然全部可见，多出来的滚动看——比"整张卡跟着长"好。
            ⚠️ 用原生 `overflow-y-auto` + `scroll-thin`，**不要** radix ScrollArea
            （理由见侧栏那条：它的内层包裹是 `display: table` + `min-width:100%`，会按
            max-content 撑宽，chips 会被裁掉右半）。 */}
        <div className="scroll-thin flex max-h-[104px] flex-wrap gap-1 overflow-y-auto" id="nb-cwds">
          {cwds.length === 0 ? (
            <span className="text-muted-foreground" id="nb-no-cwd">
              {t('还没有已知的工作目录——先在终端里对某个工程跑一次')} <code className="font-mono">forge run</code>
            </span>
          ) : (
            cwds.map((c) => {
              const on = c.cwd === cwd
              return (
                <button
                  key={c.cwd}
                  type="button"
                  data-cwd={c.cwd}
                  aria-pressed={on}
                  title={c.cwd}
                  onClick={() => {
                    setCwd(c.cwd)
                    setTaskName(null)
                    setTaskOpen(null)
                  }}
                  className={[
                    'h-[26px] max-w-[220px] cursor-pointer overflow-hidden rounded-md border px-2.5 font-mono text-xs whitespace-nowrap',
                    // 选中态用**全应用同一套「选中 chip」语言**（`bg-primary` + 反色字，
                    // 与侧栏筛选 chips 一致）。视觉验收 M14 报"选中的不醒目"——
                    // 原来只有 `border-ring + bg-accent`，在浅色主题下和未选中的几乎分不出来。
                    on
                      ? 'border-transparent bg-primary text-primary-foreground'
                      : 'border-border bg-background hover:bg-accent/60',
                  ].join(' ')}
                >
                  {(c.cwd || '').replace(/\/+$/, '').split('/').pop() || c.cwd}
                </button>
              )
            })
          )}
        </div>

        <span className="text-muted-foreground">{t('方式')}</span>
        <div className="inline-flex h-7 w-fit items-center gap-0.5 rounded-lg bg-muted p-[3px] text-muted-foreground">
          <button
            type="button"
            id="nb-mode-cmd"
            aria-pressed={mode === 'cmd'}
            onClick={() => setMode('cmd')}
            className={[
              'h-full cursor-pointer rounded-md border-0 px-2.5 text-xs font-medium',
              mode === 'cmd' ? 'bg-background text-foreground shadow-sm' : '',
            ].join(' ')}
          >
            {t('命令')}
          </button>
          <button
            type="button"
            id="nb-mode-task"
            aria-pressed={mode === 'task'}
            onClick={() => setMode('task')}
            className={[
              'h-full cursor-pointer rounded-md border-0 px-2.5 text-xs font-medium',
              mode === 'task' ? 'bg-background text-foreground shadow-sm' : '',
            ].join(' ')}
          >
            task
          </button>
        </div>

        {mode === 'cmd' ? (
          <>
            <span className="text-muted-foreground">{t('命令')}</span>
            <div>
              <div className="flex items-center rounded-lg border border-input bg-background px-2.5 font-mono text-xs">
                <span className="shrink-0 text-muted-foreground">forge run&nbsp;</span>
                <input
                  id="nb-cmd"
                  value={cmdText}
                  onChange={(e) => {
                    // 手改过 ⇒ 之后的预填不再覆盖它（见上面那条 effect 的注释）。
                    touchedCmdRef.current = true
                    setCmdText(e.target.value)
                  }}
                  placeholder="./gradlew :app:assembleDebug"
                  className="h-8 min-w-0 flex-1 border-0 bg-transparent text-foreground outline-none placeholder:text-muted-foreground"
                />
              </div>
              {/* argv 预览（见组件头注释 ①）：只在**切分结果不那么显然**时出现——
                  有引号/反斜杠，或切出来不止一个参数。省得空着也占一行。 */}
              {cmdText.includes('"') || cmdText.includes("'") || cmdText.includes('\\') ? (
                <div className="mt-1 font-mono text-[10px] break-words text-muted-foreground" id="nb-argv-preview">
                  {parsed.error ? (
                    <span className="text-destructive">{translateInputError(parsed.error, locale)}</span>
                  ) : (
                    <>{locale === 'en-US' ? `Will run with ${parsed.argv.length} arguments: ${JSON.stringify(parsed.argv)}` : `将按 ${parsed.argv.length} 个参数执行：${JSON.stringify(parsed.argv)}`}</>
                  )}
                </div>
              ) : null}
            </div>

            <span className="self-start pt-1 text-muted-foreground">{t('历史命令')}</span>
            <div className="flex flex-col gap-0.5" id="nb-history">
              {history.length === 0 ? (
                <span className="text-muted-foreground">{t('这个目录还没有跑过的命令')}</span>
              ) : (
                history.map((h) => (
                  <button
                    key={h.id}
                    type="button"
                    title={h.command.join(' ')}
                    onClick={() => setCmdText(fmtRemoteCommand(h.command))}
                    className="flex cursor-pointer items-center gap-2 rounded-md border-0 bg-transparent px-1.5 py-1 text-left text-xs hover:bg-accent"
                  >
                    <span className="min-w-0 flex-1 truncate font-mono text-[11px]">{fmtRemoteCommand(h.command)}</span>
                    <span className="shrink-0 text-[10px] text-muted-foreground tabular-nums">
                      {h.startedAt ? fmtAgo(Math.max(0, Math.round((Date.now() - h.startedAt) / 1000))) : ''}
                    </span>
                  </button>
                ))
              )}
            </div>
          </>
        ) : (
          <>
            <span className="self-start pt-1.5 text-muted-foreground">task</span>
            <div className="flex flex-col gap-1" id="nb-tasks">
              {loadingPresets ? (
                <span className="flex items-center gap-1.5 text-muted-foreground">
                  <Loader2 className="size-3 animate-spin" />
                  {t('正在读配置')} {folder}…
                </span>
              ) : presetsErr ? (
                <div className="rounded-lg border border-warn-bd bg-warn-bg px-3 py-2 text-xs text-warn" id="nb-presets-error">
                  {presetsErr}
                </div>
              ) : taskList.length === 0 ? (
                <div className="rounded-lg border border-dashed border-border px-3 py-2 text-xs text-muted-foreground">
                  {t('这个工程的')} <code className="font-mono">.forge/config.toml</code> {t('没有定义 task。命令方式仍然可用。')}
                </div>
              ) : (
                taskList.map((t) => (
                  <TaskRow
                    key={t.name}
                    task={t}
                    picked={taskName === t.name}
                    open={taskOpen === t.name}
                    onPick={() => {
                      setTaskName(t.name)
                      setTaskOpen((cur) => (cur === t.name ? null : t.name))
                    }}
                  />
                ))
              )}
            </div>
          </>
        )}
      </div>

      {/* 写操作不可用（断开 / 还没有记录）：**在框里说清原因**，而不是只把按钮变灰。
          只变灰不给理由时，用户会以为是自己哪里没填对（而这颗按钮的颜色与"缺字段"时一模一样）。 */}
      {disabledReason ? (
        <div id="nb-blocked" className="rounded-lg border border-warn-bd bg-warn-bg px-2.5 py-2 text-xs text-warn">
          {disabledReason}
        </div>
      ) : null}

      {/* 失败原因（服务端原话）。**放在框内**而不是 toast：用户要就地改。 */}
      {submitError ? (
        <div
          id="nb-submit-error"
          className="rounded-lg border border-err-bd bg-err-bg px-2.5 py-2 text-xs break-words text-destructive"
        >
          {submitError}
        </div>
      ) : null}

      {/* 原始输出（M15）。**只在有内容时渲染**：一个永远展开的空块会让人以为"这次没有细节"，
          而真相是那条路径本来就不产生原始输出（与 `ActionErrorBox` 同一条口径）。 */}
      {submitRaw ? (
        <details id="nb-submit-raw" className="rounded-lg border border-border bg-muted px-2.5 py-2">
          <summary className="cursor-pointer text-[11px] text-muted-foreground select-none">
            {t('查看原始输出')}（{locale === 'en-US' ? `${submitRaw.length} bytes` : `${submitRaw.length} 字节`}）
          </summary>
          <pre className="mt-1.5 max-h-[200px] overflow-auto font-mono text-[11px] leading-[1.5] break-all whitespace-pre-wrap text-foreground">
            {submitRaw}
          </pre>
        </details>
      ) : null}

      <div className="rounded-lg bg-muted px-2.5 py-2 text-[11px] text-muted-foreground">
        {locale === 'en-US' ? <>Sync <b className="text-foreground">{folder || 'this workspace'}</b> and use a runner. The page does not refresh after submission; the new record appears selected as submitting and advances with events.</> : <>会同步 <b className="text-foreground">{folder || '该目录'}</b> 当前工作区的代码并占用一台 runner。提交后本页不刷新：新记录以「提交中」立即出现在左栏并自动选中，之后随事件流推进。</>}
      </div>
    </ModalShell>
  )
}

/** 一个 task 预设：单选 + 展开看步骤（步骤只读，来自 config.toml）。 */
function TaskRow({
  task,
  picked,
  open,
  onPick,
}: {
  task: PresetTask
  picked: boolean
  open: boolean
  onPick: () => void
}) {
  const { t, locale } = useI18n()
  // ⚠️ **所有**原因都要显示：钩子/多步（本阶段链路）与缺字段（必被 manager 拒）是两类，
  // 选中一个同时命中两者的 task 时只显示一条会漏掉另一条。
  const blocks = presetBlocks(task)
  const steps = [...(task.prepare ?? []), ...(task.steps ?? [])]
  const meta = [
    locale === 'en-US' ? `${task.steps?.length ?? 0} steps` : `${task.steps?.length ?? 0} 步`,
    task.artifacts?.length ? (locale === 'en-US' ? `${task.artifacts.length} artifacts` : `${task.artifacts.length} 产物`) : null,
    task.tags?.length ? task.tags.join(' ') : null,
  ]
    .filter(Boolean)
    .join(' · ')

  return (
    <div
      className={[
        'rounded-lg border',
        picked ? 'border-ring bg-accent' : 'border-border bg-background',
        blocks.length ? 'opacity-60' : '',
      ].join(' ')}
      data-task={task.name}
      data-blocked={blocks.length ? 'true' : 'false'}
    >
      <button
        type="button"
        onClick={onPick}
        aria-pressed={picked}
        title={blocks.length ? blocks.join('；') : locale === 'en-US' ? `Start a build with ${task.name}` : `用 ${task.name} 发起构建`}
        className="flex w-full cursor-pointer items-start gap-2.5 rounded-lg border-0 bg-transparent px-2.5 py-2 text-left"
      >
        <span className="mt-0.5 grid size-3.5 shrink-0 place-items-center rounded-full border border-ring">
          <span className={`size-2 rounded-full ${picked ? 'bg-primary' : 'bg-transparent'}`} />
        </span>
        <span className="min-w-0 flex-1 text-xs">
          <span className="flex items-center gap-2">
            {/* m13（visual-qa）：禁用理由很长时（no-image 那档）名字会被挤成两行。
                ⇒ 名字**不收缩**、原因**可截断**——名字是用户点选的东西，理由在按钮的
                title 里还有完整一份（`title={blocks.join('；')}`）。 */}
            <b className="shrink-0 font-mono font-semibold whitespace-nowrap">{task.name}</b>
            {/* ⚠️ 这里**没有**描述位：`TaskConfig` 没有 description 字段（13 号 §五 未决项 7），
                不为此留空位（留了会被读成"作者忘了填"）。 */}
            {blocks.map((b) => (
              <span key={b} className="min-w-0 truncate text-[10px] text-warn" title={b}>
                {b}
              </span>
            ))}
            <span className="ml-auto shrink-0 text-[10px] text-muted-foreground whitespace-nowrap">{meta}</span>
          </span>
          {open && blocks.length === 0 ? (
            <span className="mt-2 block border-t border-border pt-2">
              {steps.map((argv, i) => (
                <span key={i} className="grid grid-cols-[52px_minmax(0,1fr)] gap-x-2.5 py-0.5 text-[11px]">
                  <span className="text-muted-foreground whitespace-nowrap">{i < (task.prepare?.length ?? 0) ? t('准备') : t('主步骤')}</span>
                  <span className="font-mono break-words">{argv.join(' ')}</span>
                </span>
              ))}
              {task.artifacts?.length ? (
                <span className="grid grid-cols-[52px_minmax(0,1fr)] gap-x-2.5 py-0.5 text-[11px]">
                  <span className="text-muted-foreground">{t('产物')}</span>
                  <span className="font-mono break-words text-muted-foreground">{task.artifacts.join(' ')}</span>
                </span>
              ) : null}
              <span className="mt-1.5 block text-[11px] text-muted-foreground">
                {t('步骤与产物规则由 config.toml 定义，这里不能改；要改请编辑工程里的文件。')}
              </span>
            </span>
          ) : null}
        </span>
      </button>
    </div>
  )
}
