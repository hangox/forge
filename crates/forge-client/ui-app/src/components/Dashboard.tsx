import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { useCopy } from '@/components/useCopy'
import { fmtBytes, fmtDayTime, fmtDuration, fmtRemoteCommand } from '@/lib/format'
import { activeJobs, dashboardKpis, jobVisual, statusOf, statusVisual } from '@/lib/status'
import type { HistoryUsage, Job } from '@/lib/types'
import { LIST_LOADING_TEXT, LIST_UNREACHABLE_TEXT, type JobsPhase } from '@/hooks/useJobs'
import { useI18n } from '@/i18n-react'
import { getLocale } from '@/i18n'

/**
 * 总览页（设计稿的 `/`：KPI · 正在进行 · 最近构建表）。
 *
 * 🔴 **除「历史占用」外，全部数据来自 `/api/jobs` 的前端聚合。**
 * 唯一的外来数据是 `/api/history/usage`（由外壳拉一次、清理后刷新，侧栏底栏也在用它）——
 * 那一格曾经**故意不做**，理由写在下面这条注释里，2026-09-12 更正如下：
 *
 * ⚠️ **与设计稿的差异（改之前先看理由）**：
 * 1. ~~KPI 只做四格，没有「历史占用」——数据源 `/api/history/usage` 属于阶段 2B，现在还没有~~
 *    🔴 **这条已过期（visual-qa M11）**：接口**早就在**（阶段 2B 已落地），侧栏底栏一直用它。
 *    "现在还没有"是写下这句话时的状态，不是现在的状态——**过期的注释会让下一轮验收
 *    把一个已存在的功能当成"缺数据源"放过**。现在五格齐全。
 * 2. 最近构建表**没有「同步」列**——同步的模式/字节不在 meta 里（它只在事件流与
 *    `sync-files.json` 里，而本页的原则是"逐行不额外发请求"）。**这一条仍然成立**，
 *    但它是**未记录进 13 号豁免清单的偏差**（2026-09-12 查明：出处只有这条注释本身），
 *    待 team-lead 在「补进豁免清单」与「服务端加摘要字段」之间裁定。
 */

/** 表头与行共用同一套列宽（改一处必须改另一处，所以抽成常量）。 */
const ROW_GRID = 'grid-cols-[88px_56px_minmax(0,1fr)_96px_70px]'

export function Dashboard({
  jobs,
  phase,
  now,
  onSelect,
  usage,
  toast,
}: {
  /** `/api/jobs` 的全量列表（服务端已按 startedAt 倒序）。 */
  jobs: Job[]
  /**
   * 列表相位（`useJobs.jobsPhase`）。🔴 空态判据用它，**不能**用 `jobs.length === 0`——
   * 首帧 `jobs` 就是 `[]`，那会让真实有几百条记录的机器上闪（daemon 拉不到时则一直挂着）
   * 「还没有构建记录」。
   */
  phase: JobsPhase
  now: number
  onSelect: (id: string) => void
  /**
   * 真实历史占用（`GET /api/history/usage`，由外壳拉一次、清理后刷新）。
   * `null` = 还没拿到 ⇒ 那一格显示 `—`（**不是 0**：0 会被读成"磁盘是空的、不用清理"）。
   */
  usage?: HistoryUsage | null
  /** 空态里「复制」按钮的 toast（设计稿原文：`已复制：<命令>`）。 */
  toast?: (t: string, k?: 'info' | 'error') => void
}) {
  const { t, raw } = useI18n()
  const k = dashboardKpis(jobs, now)
  // 🔴 未就绪时 KPI 一律 `—`：**0 是真实统计，未知不是**（team-lead 2026-09-12 裁定）。
  // 与"今日成功率 0% 会被读成今天全挂了"是同一条口径（那里的 `null` 也画 `—`）。
  const ready = phase === 'ready'
  const n = (v: number | string): string => (ready ? String(v) : '—')
  const sub = (v: string): string => (ready ? v : '')

  const cards = [
    { label: t('进行中'), value: n(k.active), sub: sub(k.activeLabels) },
    { label: t('今日构建'), value: n(k.todayBuilds), sub: sub(getLocale() === 'en-US' ? `${k.todayCwds} workspaces` : `${k.todayCwds} 个工作目录`) },
    {
      label: t('今日成功率'),
      // null ≠ 0：今天还没有终态构建时显示 `—`，显示 `0%` 会被读成"今天全挂了"。
      // 两层 `—`：**未就绪**（还不知道）与**今天没有终态构建**（`null`）都不是 0%。
      value: !ready || k.todaySuccessRate == null ? '—' : `${Math.round(k.todaySuccessRate * 100)}%`,
      sub: ready ? `${k.todaySucceeded} / ${k.todayTerminal}` : '',
    },
    {
      label: t('平均耗时'),
      value: !ready || k.avgDurationMs == null ? '—' : fmtDuration(k.avgDurationMs),
      sub: ready ? (getLocale() === 'en-US' ? `${k.avgSamples} successful builds` : `${k.avgSamples} 次成功构建`) : '',
    },
    {
      // 「历史占用」：**唯一一格不来自 `/api/jobs` 的数字**（见文件头注释 1）。
      // 与侧栏底栏同源（同一个 `usage` 对象，由外壳传下来）——两处各拉一次会出现
      // 「总览说 1.2GB、侧栏说 900KB」而两边都不报错。
      label: t('历史占用'),
      // 拿不到 usage ⇒ `—`；**不是 0**（0 会被读成"磁盘空的、不用清理"）。
      value: !ready || !usage ? '—' : fmtBytes(usage.totalBytes),
      // 副行给自动回收上限：用户真正要判断的是"离被回收还有多远"，
      // 而那个上限只在服务端（前端写常量会与回收器分叉，见侧栏底栏的同一条注释）。
      sub: ready && usage ? (getLocale() === 'en-US' ? `Limit ${fmtBytes(usage.limitBytes)}` : `上限 ${fmtBytes(usage.limitBytes)}`) : '',
    },
  ]

  // ⚠️ 这一块的取数必须与 KPI 的「进行中」**同源**（都走 activeJobs）：
  // 同一个屏幕上「进行中 3」和列表里 2 行，两边各自看都正常，只有数一遍才知道对不上。
  const { running, queued } = activeJobs(jobs, now)
  const active = [...running, ...queued]

  // 🔴 B4（设计稿原文）：**从未跑过构建时主区不显示总览**——没有 KPI、没有表格，
  // 只有居中的那块的引导。留 4 张全 0 的卡片在那里会被读成"这个系统有数据，只是都是 0"。
  if (phase === 'ready' && jobs.length === 0) return <EmptyState toast={toast} />

  return (
    <div id="dashboard" className="scroll-thin flex min-h-0 flex-1 flex-col gap-4 overflow-auto px-6 py-5">
      <div className="max-w-[1240px]">
        <div className="text-xs text-muted-foreground">{t('这台机器')}</div>
        <h1 className="mt-0.5 text-[22px] font-semibold tracking-[-0.02em]">{t('总览')}</h1>
      </div>

      <div className="grid max-w-[1240px] gap-2.5 [grid-template-columns:repeat(auto-fit,minmax(150px,1fr))]">
        {cards.map((c) => (
            <div key={c.label} data-kpi={c.label}
            // m8：设计稿「KPI / 总览卡 12」（shadcn 的 rounded-xl 是 14）
            className="rounded-[12px] bg-card px-3.5 py-3 ring-1 ring-foreground/10">
            <div className="text-[11px] text-muted-foreground">{raw(c.label)}</div>
            <div className="mt-1 flex items-baseline gap-1.5">
              <span data-kpi-value className="text-xl font-semibold tracking-[-0.02em] tabular-nums whitespace-nowrap">
                {c.value}
              </span>
              <span data-kpi-sub className="truncate text-[11px] text-muted-foreground">
                {c.sub}
              </span>
            </div>
          </div>
        ))}
      </div>

      {phase !== 'ready' ? (
        <ListPending phase={phase} />
      ) : (
        <>
          {active.length > 0 ? (
            <section className="max-w-[1240px] overflow-hidden rounded-[12px] bg-card ring-1 ring-foreground/10">
              <h2 className="flex items-center gap-2 border-b border-border px-4 py-2.5 text-xs font-medium text-muted-foreground">
                {t('正在进行')}
                <span className={`${statusVisual('running').dotClass} size-1.5!`} />
              </h2>
              {active.map((j) => (
                <ActiveRow key={j.id} job={j} now={now} onSelect={onSelect} />
              ))}
            </section>
          ) : null}

          <section className="max-w-[1240px] overflow-hidden rounded-[12px] bg-card ring-1 ring-foreground/10">
            <h2 className="flex items-center gap-2 border-b border-border px-4 py-2.5 text-xs font-medium text-muted-foreground">
              {t('最近构建')}
              <span className="ml-auto font-mono font-normal tabular-nums">{getLocale() === 'en-US' ? `${jobs.length} records` : `${jobs.length} 条`}</span>
            </h2>
            {/* 窄屏横向滚动（设计稿 §6：容器 overflow-x:auto、内层给最小宽度，
                不要 `table-fixed w-full` ——那会把命令列压到不可读）。 */}
            <div className="overflow-x-auto">
              <div className="min-w-[640px]">
                <div className={`grid ${ROW_GRID} gap-3 border-b border-border bg-muted px-4 py-2 text-[11px] font-medium text-muted-foreground`}>
                  <span>{t('状态')}</span>
                  <span>{t('时间')}</span>
                  <span>{t('命令 · 目录')}</span>
                  <span>runner</span>
                  <span className="text-right">{t('时长')}</span>
                </div>
                {jobs.map((j) => (
                  <RecentRow key={j.id} job={j} now={now} onSelect={onSelect} />
                ))}
              </div>
            </div>
          </section>
        </>
      )}
    </div>
  )
}

/** 命令的可读形态：去掉开头的 `forge`，拿不到命令时退回 id。 */
function cmdOf(j: Job): string {
  // 🔴 同上：`meta.command` 不含 `forge`，`slice(1)` 会吃掉第一个词。
  return fmtRemoteCommand(j.command) || j.id
}

function folderOf(j: Job): string {
  return (j.cwd || '').replace(/\/+$/, '').split('/').pop() || '—'
}

function ActiveRow({ job, now, onSelect }: { job: Job; now: number; onSelect: (id: string) => void }) {
  const { t, raw } = useI18n()
  // 与 `activeJobs` 用同一个判定（同一处 statusVisual 调用），保证"这一行在这里"
  // 和"KPI 数了它"是同一件事。
  const v = statusVisual(statusOf(job))
  const elapsed = job.startedAt ? now - job.startedAt : 0
  return (
    <button
      type="button"
      data-dash-active={job.id}
      onClick={() => onSelect(job.id)}
      className="grid w-full cursor-pointer grid-cols-[80px_minmax(0,1fr)_150px_92px] items-center gap-3 border-b border-border px-4 py-2.5 text-left text-xs transition-colors last:border-b-0 hover:bg-accent/60"
    >
      <span className="flex items-center gap-2">
        <span className={v.dotClass} />
        <span className="font-medium whitespace-nowrap">{raw(v.label)}</span>
      </span>
      <span className="min-w-0">
        <span className="block truncate font-mono">{cmdOf(job)}</span>
        <span className="block truncate text-[11px] text-muted-foreground">
          {folderOf(job)} · {job.project || '—'}
          {job.runnerName ? ` · runner ${job.runnerName}` : ''}
        </span>
      </span>
      {/* 进度条只在**真的知道进度**时才画——现在拿不到分段进度，所以整条都是 primary 的
          "已开始" 指示，不伪造百分比（伪造的进度条比没有更糟：它会被当真）。 */}
      <span className="flex flex-col gap-1">
        <span className="h-1.5 overflow-hidden rounded-full bg-border">
          <span className="block h-full w-1/3 rounded-full bg-primary" />
        </span>
        <span className="truncate text-[10px] text-muted-foreground">{raw(v.label)}</span>
      </span>
      <span className="text-right font-mono text-[11px] whitespace-nowrap text-muted-foreground tabular-nums">
        {t('已用')} {fmtDuration(elapsed)}
      </span>
    </button>
  )
}

function RecentRow({ job, now, onSelect }: { job: Job; now: number; onSelect: (id: string) => void }) {
  // 最近构建表用 `jobVisual`（含疑似中断 / 提交失败）——这里是全历史，终态和卡住的都要显示。
  const v = jobVisual(job, now)
  const started = job.startedAt || 0
  const done = job.finishedAt || 0
  // 进行中不显示"当前已用"——那个数字每秒都在变，放进列表里会让人以为整页在抖。
  const dur = done && started && done >= started ? fmtDuration(done - started) : '—'
  return (
    <button
      type="button"
      data-dash-job={job.id}
      onClick={() => onSelect(job.id)}
      className={`grid ${ROW_GRID} w-full cursor-pointer items-center gap-3 border-b border-border px-4 py-2 text-left text-xs transition-colors last:border-b-0 hover:bg-accent/60`}
    >
      <Badge variant="outline" className={v.badgeClass}>
        {v.label}
      </Badge>
      <span className="font-mono text-[11px] whitespace-nowrap text-muted-foreground" title={started ? new Date(started).toLocaleString() : ''}>
        {fmtDayTime(started, now)}
      </span>
      <span className="min-w-0 truncate">
        <span className="font-mono">{cmdOf(job)}</span>
        <span className="text-muted-foreground"> · {folderOf(job)}</span>
      </span>
      <span className="truncate text-muted-foreground">{job.runnerName || '—'}</span>
      <span className="text-right font-mono text-[11px] whitespace-nowrap tabular-nums">{dur}</span>
    </button>
  )
}

/**
 * 从未跑过构建。
 *
 * ⚠️ 设计稿这里是一张**三步引导卡**（跑 forge → 记录出现 → 刷新自动消失）。本阶段先给
 * 最小可用的空态（说清下一步做什么），完整引导随侧栏一起在阶段 2F 做——
 * 现在写成三步、但第二步依赖阶段 3 的「发起构建」，会有两条走不通。
 */
/**
 * 列表还没就绪（`useJobs.jobsPhase !== 'ready'`）。
 *
 * 🔴 与 `EmptyState` **必须分开**：`EmptyState` 说的是"这个机器上没有记录"，
 * 而这里是"我们还不知道有没有"。把两者合成一个，就会在 daemon 拉不到的时候
 * 告诉用户"你什么都没有"——真相是"读不到"（qa 2026-09-12 的缺陷同族）。
 */
function ListPending({ phase }: { phase: 'loading' | 'unreachable' }) {
  const { t } = useI18n()
  return (
    <section
      id="dash-list-pending"
      className="max-w-[1240px] rounded-xl border border-dashed border-border bg-card px-4 py-6 text-xs text-muted-foreground"
    >
      <div className="font-medium text-foreground">
        {phase === 'unreachable' ? t('读不到构建记录') : t('正在读取构建记录…')}
      </div>
      <div className="mt-1.5">
        {phase === 'unreachable'
          ? t('list.unreachableHint')
          : t('正在读构建记录……')}
      </div>
    </section>
  )
}

/**
 * 「从未跑过构建」的空态（visual-qa **B4**，文案与结构逐字取自设计稿）。
 *
 * 🔴 设计稿要的是**主区居中的一整块引导**，不是"4 张 KPI 卡 + 一个小虚线框"
 *（那是本组件早先的实现，被 visual-qa 报成 blocker）。
 * 三步：*进目录 → 确认有 `.forge/config.toml` → 发起第一次构建*。
 *
 * ⚠️ 第二步**不是**"发起构建"：这一步要的是先确认工程接入配置在（含 project token），
 * 否则第三步必然失败——顺序错了会把用户送进一个注定失败的第一次构建。
 */
function EmptyState({ toast }: { toast?: (t: string, k?: 'info' | 'error') => void }) {
  const { t } = useI18n()
  const CMD = 'forge run ./gradlew :app:assembleDebug'
  const code = 'rounded-[4px] bg-secondary px-1.5 py-px font-mono text-[12px]'
  return (
    <div id="dash-empty" className="scroll-thin grid min-h-0 flex-1 place-items-center overflow-auto px-6 py-10">
      <div className="w-full max-w-[520px]">
        <div className="text-xs text-muted-foreground">{t('这台机器')}</div>
        <h1 className="mt-0.5 text-[22px] font-semibold tracking-[-0.02em]">{t('还没有任何构建记录')}</h1>
        <p className="mt-2 text-[13px] leading-[1.6] text-muted-foreground">
          {t('观察台只读取本机')} <code className={code}>~/.forge/history</code>
          {t('。第一次构建要在工程目录里用命令行发起，之后就能在这里重跑、发起、查看日志。')}
        </p>

        <div className="mt-4 overflow-hidden rounded-[12px] bg-card ring-1 ring-foreground/10">
          <div className="grid grid-cols-[24px_1fr] gap-x-3 gap-y-2.5 px-4 py-3.5 text-[13px] leading-[1.5]">
            <StepNo n={1} />
            <div>
              {t('进入工程目录')}
              <div className="mt-1 truncate font-mono text-[12px] text-muted-foreground">cd ~/work/your-android-app</div>
            </div>

            <StepNo n={2} />
            <div>
              {t('确认工程带有')} <code className={code}>.forge/config.toml</code>{t('（含 project token，随仓库提交）')}
            </div>

            <StepNo n={3} />
            <div>
              {t('发起第一次构建')}
              <div className="mt-1 flex items-center gap-2">
                <code className="min-w-0 flex-1 truncate rounded-md bg-log-bg px-2.5 py-1.5 font-mono text-[12px] text-log-fg">
                  {CMD}
                </code>
                <CopyCommand cmd={CMD} toast={toast} />
              </div>
            </div>
          </div>
          <div className="flex items-center gap-2 border-t border-border px-4 py-2.5 text-xs text-muted-foreground">
            <span className="size-1.5 shrink-0 animate-pulse rounded-full bg-ok" />
            {t('本页会自动出现新记录，不用刷新。')}
          </div>
        </div>
      </div>
    </div>
  )
}

/** 步骤序号：22×22 圆形、secondary 底、11px/600 居中（设计稿原文）。 */
function StepNo({ n }: { n: number }) {
  return (
    <span
      data-step={n}
      className="grid size-[22px] shrink-0 place-items-center self-start rounded-full bg-secondary text-[11px] font-semibold tabular-nums"
    >
      {n}
    </span>
  )
}

/** 空态里的「复制」按钮（设计稿：h26、1px 描边、11px；复制后 toast `已复制：<命令>`）。 */
function CopyCommand({ cmd, toast }: { cmd: string; toast?: (t: string, k?: 'info' | 'error') => void }) {
  const { flash, copy } = useCopy()
  return (
    <Button
      type="button"
      variant="outline"
      size="sm"
      id="empty-copy-cmd"
      className="h-[26px] shrink-0 rounded-md px-2 text-[11px]"
      onClick={() => copy(cmd, { flash: '已复制', ok: `已复制：${cmd}`, fail: '复制失败' }, toast ?? (() => {}))}
    >
      {flash ?? '复制'}
    </Button>
  )
}
