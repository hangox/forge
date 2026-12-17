import { fmtBytes, fmtDuration } from '@/lib/format'
import { isApk } from '@/lib/apk'
import { STAGE_LABEL } from '@/lib/stages'
import type { Artifact } from '@/lib/types'
import type { StatusCardsMProps } from './contracts'
import { useI18n } from '@/i18n-react'
import { getLocale } from '@/i18n'

/**
 * 四种状态卡（M5；14 号 §5.5）：同步中 / 排队 / 失败 / 产物。
 *
 * ## 同一时刻**最多一张**（契约 `StatusCardsMProps` 明写）
 * 优先级：**失败 → 同步中 → 排队 → 产物**。四张卡在高优先那张出现时整张不渲染 ——
 * ⚠️ 设计稿里它们是四个**独立**的 `sc-if`（`design-src/Client-Web-移动端.dc.html:136-169`），
 * 真正互斥的是前三张（一条构建只处在一个阶段）；**产物卡与它们重叠的那个组合
 * （失败 + 有产物）设计稿会两张都画，而契约要求只画失败那张**。本轮按契约实现，
 * 该组合已报 team-lead 裁定（改动只是把最后一档改成独立分支，3 行）。
 *
 * ## 「有就显示、没有就不渲染」
 * 没有数据时**整卡不渲染**，字段拿不到时**省略那个片段**，不写「—」也不写 0 ——
 * 占位会让人以为系统知道、只是没显示出来；用 0 冒充更糟（`0%` 会被读成"一点都没同步"，
 * 而那和"还没开始"是两件事，契约里专门写了这条）。
 *
 * ## 稳定 id（`docs/client/移动端稳定id约定.md` 的 M5 行）
 * `#m-card-sync` / `#m-card-queued` / `#m-card-failed`（内 `#m-err-code`、`#m-err-hint`）/
 * `#m-card-artifacts` + `[data-m-artifact]`；两颗按钮 `#m-jump-err` / `#m-copy-err`。
 *
 * ## 🔴 四张卡一律 `rounded-[12px]`，**不用 `rounded-xl`**（m3）
 * 设计稿那四张卡（`design-src:137` 同步 / `:144` 排队 / `:147` 失败 / `:155` 产物）
 * **逐张写的是 `border-radius:12px`** —— 不走 token 系统。而本项目的
 * `--radius-xl = calc(var(--radius) * 1.4)` = `0.625rem × 1.4` = **14px** ⇒
 * 用 `rounded-xl` 会**每张都胖 2px**。四张都要硬编码 `rounded-[12px]`，
 * 改一张漏三张就是下一个"看起来对"的偏差。（卡片**内部**那些 10px 的小块照旧 `rounded-[10px]`，
 * 那是设计稿另一档值，别一起改。）
 */

/** 产物列表项内的按钮（同类多个 ⇒ 按约定 ② 用 `data-*`，不用 id）。 */
const ADB = 'm-artifact-adb'
const COPY_PATH = 'm-artifact-copy'

/** 「下一步：」这五个字归谁写：正文自带就不重复、没有才补（PC 侧 `hintBody()` 同款）。 */
const NEXT_STEP = '下一步：'
function hintBody(hint: string): string {
  return hint.startsWith(NEXT_STEP) ? hint.slice(NEXT_STEP.length) : hint
}

/**
 * 失败落在哪一段的中文名。
 *
 * 🔴 契约只给了 `stage`（原始串，如 `build`），**没给**设计稿里的 `stageLabel`；而 §5.4/§5.5
 * 与设计稿要的都是中文段名。所以这里按 `STAGE_LABEL` 映射，**认不出来就原样显示服务端的值**
 * ——不编、也不退化成「未知阶段」（PC 版那句「未知阶段」是在 `stage` 为空时才用）。
 */
function stageText(stage: string): string {
  return (STAGE_LABEL as Record<string, string | undefined>)[stage] ?? stage
}

/** 把有值的片段用 ` · ` 接起来（**没有的片段整段不出现**，不留空分隔符）。 */
function joinParts(parts: Array<string | null | undefined>): string {
  return parts.filter((p): p is string => !!p).join(' · ')
}

export function StatusCardsM({ sync, queue, err, artifacts, onJumpErr, onCopyErr, onCopyPath, onCopyAdb, onDownload }: StatusCardsMProps) {
  if (err) return <FailedCard err={err} onJumpErr={onJumpErr} onCopyErr={onCopyErr} />
  if (sync) return <SyncCard sync={sync} />
  if (queue) return <QueueCard queue={queue} />
  if (artifacts.length) return <ArtifactsCard artifacts={artifacts} onCopyPath={onCopyPath} onCopyAdb={onCopyAdb} onDownload={onDownload} />
  return null
}

/* ────────────────────────────── 同步中 ────────────────────────────── */

function SyncCard({ sync }: { sync: NonNullable<StatusCardsMProps['sync']> }) {
  const { t, raw } = useI18n()
  // 百分比进 0..100：上游给超范围的值时画出一条溢出卡片的进度条，看起来像布局坏了。
  // 这里只钳制**显示**，不改 `sync.pct` 本身（M11 若要用它做别的事，读到的还是原值）。
  const pct = sync.pct == null ? null : Math.min(100, Math.max(0, sync.pct))
  const detail = joinParts([
    sync.sentBytes != null && sync.totalBytes != null ? `${fmtBytes(sync.sentBytes)} / ${fmtBytes(sync.totalBytes)}` : null,
    sync.speed,
    sync.etaMs != null ? `ETA ${fmtDuration(sync.etaMs)}` : null,
  ])
  return (
    <div className="flex flex-col rounded-[12px] bg-card px-3.5 py-3 ring-1 ring-foreground/10" id="m-card-sync">
      <div className="flex items-baseline text-[13px] font-semibold">
        {t('同步传输中')}
        {/* `pct == null` ⇒ **这一格不出现**（不写「0%」：那会被读成"一点都没同步"） */}
        {pct != null ? <span className="ml-auto font-mono text-[12px] font-medium">{pct}%</span> : null}
      </div>
      {pct != null ? (
        <div className="my-2 h-2 overflow-hidden rounded-full bg-border">
          {/* 宽度是内联 style：进度值每帧都在变，用 class 表达会变成"生成一堆只穿一次的类" */}
          <div className="h-full bg-primary transition-[width] duration-400" style={{ width: `${pct}%` }} />
        </div>
      ) : null}
      {detail ? <div className="font-mono text-[11px] text-muted-foreground">{detail}</div> : null}
    </div>
  )
}

/* ────────────────────────────── 排队 ────────────────────────────── */

function QueueCard({ queue }: { queue: NonNullable<StatusCardsMProps['queue']> }) {
  const eta = queue.etaMs != null ? (getLocale() === 'en-US' ? `Starts in ${fmtDuration(queue.etaMs)}` : `预计 ${fmtDuration(queue.etaMs)} 后开始`) : null
  const tail = joinParts([eta, queue.note])
  // 三个片段全缺 ⇒ **整卡不渲染**：一张只有底色的空 warn 卡什么也没说，
  // 而"卡在那儿但空着"比"没有这张卡"更容易被读成"数据拿到了、只是没显示"。
  if (queue.position == null && !tail) return null
  return (
    <div
      className="flex items-center gap-3 rounded-[12px] border border-warn-bd bg-warn-bg px-3.5 py-3 text-[12px] text-warn"
      id="m-card-queued"
    >
      {/* 「第 N 位」18px 加粗、前景色（设计稿：它是这张卡上最该被一眼看到的东西） */}
      {queue.position != null ? <b className="text-[18px] whitespace-nowrap text-foreground">{getLocale() === 'en-US' ? `Position ${queue.position}` : `第 ${queue.position} 位`}</b> : null}
      {tail ? <span className="flex-1">{tail}</span> : null}
    </div>
  )
}

/* ────────────────────────────── 失败 ────────────────────────────── */

function FailedCard({
  err,
  onJumpErr,
  onCopyErr,
}: {
  err: NonNullable<StatusCardsMProps['err']>
  onJumpErr: () => void
  onCopyErr: () => void
}) {
  const { t, raw } = useI18n()
  return (
    <div
      className="flex flex-col gap-1.5 rounded-[12px] border border-err-bd bg-err-bg px-3.5 py-3 text-[12px]"
      id="m-card-failed"
    >
      <div className="flex flex-wrap items-center gap-1.5">
        <b className="text-destructive">{getLocale() === 'en-US' ? `✕ ${t('失败在')} “${raw(stageText(err.stage))}”` : `✕ 失败在「${stageText(err.stage)}」`}</b>
        {err.code ? (
          <span
            className="inline-flex h-[18px] items-center rounded-[26px] border border-err-bd px-1.5 font-mono text-[11px]"
            id="m-err-code"
          >
            {err.code}
          </span>
        ) : null}
        <span className="text-[11px]">{err.retryable ? t('可重试') : t('重跑不会变好')}</span>
      </div>
      {err.message ? <div className="font-mono break-words">{err.message}</div> : null}
      {/* 🔴 「下一步：」**只能出现一次**（PC 侧 visual-qa 的 m15：服务端 `ide/hints.rs` 写出的
          `actionHint` 自带这个前缀，界面再加一次就成了「下一步：下一步：…」）。
          归一化收在 `hintBody()` 一处，前缀只在这里加。 */}
      {err.hint ? (
        <div id="m-err-hint">
          <b>{t(NEXT_STEP)}</b>
          {hintBody(err.hint)}
        </div>
      ) : null}
      <div className="flex gap-1.5">
        <button
          className="h-8 rounded-lg border border-err-bd bg-background px-2.5 text-[12px]"
          id="m-jump-err"
          type="button"
          onClick={onJumpErr}
        >
          {t('跳到错误行')}
        </button>
        <button
          className="h-8 rounded-lg border border-err-bd bg-background px-2.5 text-[12px]"
          id="m-copy-err"
          type="button"
          onClick={onCopyErr}
        >
          {t('复制摘要')}
        </button>
      </div>
    </div>
  )
}

/* ────────────────────────────── 产物 ────────────────────────────── */

function ArtifactsCard({
  artifacts,
  onCopyPath,
  onCopyAdb,
  onDownload,
}: {
  artifacts: Artifact[]
  onCopyPath: (a: Artifact) => void
  onCopyAdb: (a: Artifact) => void
  onDownload: (a: Artifact) => void
}) {
  const { t } = useI18n()
  return (
    <div className="flex flex-col gap-2 rounded-[12px] bg-card px-3.5 py-3 ring-1 ring-foreground/10" id="m-card-artifacts">
      <div className="text-[13px] font-semibold">{t('产物')}</div>
      {artifacts.map((a, i) => {
        // `key` 用服务端的 `index`（**不是数组下标**）：`index` 才是下载端点认的那个号，
        // 下标只在这份数组里有效（契约专门写了这件事，别把它俩混用）。
        const meta = joinParts([
          a.size != null ? fmtBytes(a.size) : null,
          a.mode ?? null,
          a.sha256 ? `sha ${a.sha256.slice(0, 8)}…` : null,
        ])
        return (
          <div className="rounded-[10px] border border-border px-3 py-2.5" data-m-artifact="" key={a.index ?? i}>
            <div className="font-mono text-[12px] font-medium break-words">{a.name ?? '—'}</div>
            {meta ? <div className="text-[11px] text-muted-foreground">{meta}</div> : null}
            <div className="mt-2 flex flex-wrap gap-1.5">
              {/* 只对 apk 出现（设计稿判据就是"名字以 .apk 结尾"）。
                  🔴 2026-09-20 待办把它从"复制 adb install 命令"升级成了真的执行安装——点击
                  打开 `InstallSheetM`（`onCopyAdb` 由外壳接到 `openInstall`）。id/文案跟着改，
                  但 prop 名字与 data-属性值保持不变，见 `useMobileModel.ts` 里 `openInstall`
                  旁边那条注释（不打断 14 号 §5.5 验收基线的可追溯性）。 */}
              {isApk(a.name) ? (
                <button
                  className="h-9 flex-1 rounded-lg border-0 bg-primary px-2.5 text-[12px] font-medium whitespace-nowrap text-primary-foreground"
                  data-m-artifact-btn={ADB}
                  type="button"
                  onClick={() => onCopyAdb(a)}
                >
                  {t('安装')}
                </button>
              ) : null}
              <button
                className="h-9 flex-1 rounded-lg border border-border bg-background px-2.5 text-[12px] whitespace-nowrap"
                data-m-artifact-btn={COPY_PATH}
                type="button"
                onClick={() => onCopyPath(a)}
              >
                {t('复制路径')}
              </button>
              <button
                className="h-9 rounded-lg border border-border bg-background px-2.5 text-[12px] whitespace-nowrap"
                data-m-artifact-btn="m-artifact-download"
                type="button"
                onClick={() => onDownload(a)}
              >
                {t('下载')}
              </button>
            </div>
          </div>
        )
      })}
    </div>
  )
}
