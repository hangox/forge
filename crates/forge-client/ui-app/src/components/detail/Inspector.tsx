import { useState, type ReactNode } from 'react'
import { Download } from 'lucide-react'
import { fmtBytes } from '@/lib/format'
import { postReveal, writeFailureText } from '@/lib/api'
import { isApk } from '@/lib/apk'
import { lastOfKind, networkPathSummary, timelineRows } from '@/lib/network'
import { STAGE_SEGMENT_LABEL, type StageTiming } from '@/lib/stages'
import type { Artifact, Envelope, JobDetail, SyncFilesManifest } from '@/lib/types'
import { Button } from '@/components/ui/button'
import { useCopy } from '@/components/useCopy'
import { SyncPanel } from '@/components/SyncPanel'
import { InstallDialog } from '@/components/InstallDialog'
import {
  artifactPullLabel,
  fmtStageDuration,
  jobStatusOf,
  runnerLine,
  syncCompletedInfo,
  syncModeLabel,
  syncOpVisual,
  syncSummaryLine,
  type SyncCompletedInfo,
} from './derive'
import { useSyncFiles } from './useSyncFiles'
import { segmentColor } from './StageBar'
import { useI18n } from '@/i18n-react'
import { durCompareText, type DurCompareInputs } from '@/lib/dur-compare'
import { isTerminalStatus } from '@/lib/log-view'

/**
 * 右侧信息栏（300px；主区窄于 960px 时折到日志下方——由外层容器的响应式类控制）。
 *
 * 卡片顺序照设计稿：同步进度 → 产物 → 本次耗时 → 同步文件 → 环境 → 事件。
 * **每一张卡都是"有内容才渲染"**：拿不到的（sync-files 清单、runner 概要、排队细节）
 * 整卡/整行不出现，不写占位（13 号 D4 的口径）。
 */
export function Inspector({
  selected,
  detail,
  envelopes,
  artifacts,
  timings,
  syncProgress,
  now,
  onToggleRaw,
  toast,
  durCompare = null,
}: {
  selected: string
  detail: JobDetail | null
  envelopes: Envelope[]
  /** 产物列表（外壳按「事件流 ∪ 详情快照」合并好，见 `derive.mergeArtifacts`）。 */
  artifacts: Artifact[]
  timings: StageTiming[]
  syncProgress: Record<string, unknown> | null
  now: number
  onToggleRaw: (next: boolean) => void
  toast: (t: string, k?: 'info' | 'error') => void
  /** C3 的三个数字（类型与来源见 `DurCompareInputs`）。`null` ⇒ 这一行不渲染。 */
  durCompare?: DurCompareInputs | null
}) {
  const { t, raw } = useI18n()
  // 产物**不由这里派生**：`detail.artifacts` 是快照，而产物只在事件流里推进
  //（修之前的表现：速度、耗时条都在动，产物卡永远是空的）。合并口径在外壳那一处。
  const arts = artifacts
  const sync = syncCompletedInfo(envelopes)
  const net = lastOfKind(envelopes, 'network_path_reported')
  const runner = runnerLine(detail?.meta?.runnerName)
  const rows = timelineRows(envelopes)
  const segments = timings.filter((t) => t.durationMs != null)
  const total = segments.reduce((a, t) => a + (t.durationMs ?? 0), 0)

  // C3：「与该目录平均比」那一行（设计稿 v2 `:332`，在本卡的最下面）。
  // 🔴 三个输入里有两个是**状态派生**的，所以只能在这里算、不能在外壳算：
  // `status` 用的是 `jobStatusOf`（事件流优先），`live` = 还没结论。
  const status = jobStatusOf(detail, envelopes)
  const durLine = durCompare
    ? durCompareText({
        status,
        durationMs: durCompare.durationMs,
        folderAvgMs: durCompare.folderAvgMs,
        folderAvgSamples: durCompare.folderAvgSamples,
        // 还没结论（含 queued/syncing/running）⇒ 那一档只报目录平均。
        live: !isTerminalStatus(status),
      })
    : null

  return (
    <div className="flex flex-col gap-2.5 py-3 pr-5 pl-0" id="detail-inspector">
      {/* ⚠️ **无条件渲染**（不写成 `{syncProgress ? … : null}`）：`#sync-panel-host` 是
          E2E 与页面级断言的稳定钩子，旧契约明写"宿主始终渲染、没进度时靠 empty:hidden 收起"。
          改成条件渲染会让那条"终态后宿主仍在、只是空了"的断言变成红——而它守的是
          "面板是收起了，不是被卸载了"这个区别。 */}
      <SyncPanel progress={syncProgress} now={now} />

      {arts.length ? (
        <Card id="card-artifacts" title={t('产物')} right={artifactPullLabel(envelopes) ?? undefined}>
          <div className="flex flex-col gap-2">
            {arts.map((a, i) => (
              <ArtifactRow key={i} artifact={a} jobId={selected} toast={toast} />
            ))}
          </div>
        </Card>
      ) : null}

      {segments.length ? (
        <Card id="card-elapsed" title={t('本次耗时')} right={fmtStageDuration(total)}>
          <div className="mb-1.5 flex h-1.5 gap-0.5 overflow-hidden rounded-full bg-muted">
            {segments.map((segment) => (
              <div
                key={segment.key}
                title={`${raw(STAGE_SEGMENT_LABEL[segment.key])} ${fmtStageDuration(segment.durationMs)}`}
                className={`h-full ${segmentColor(segment.key)}`}
                style={{ width: `${Math.max(3, Math.round(((segment.durationMs ?? 0) / (total || 1)) * 100))}%` }}
              />
            ))}
          </div>
          <div className="flex flex-wrap gap-x-3 gap-y-1 text-[11px] text-muted-foreground">
            {segments.map((segment) => (
              <span key={segment.key} className="flex items-center gap-1">
                <i className={`inline-block size-1.5 rounded-sm ${segmentColor(segment.key)}`} />
                {raw(STAGE_SEGMENT_LABEL[segment.key])}{' '}
                <b className="font-mono font-medium text-foreground">{fmtStageDuration(segment.durationMs)}</b>
              </span>
            ))}
          </div>
          {durLine ? (
            <div id="dur-compare" className="mt-1.5 text-[11px] text-muted-foreground">
              {durLine}
            </div>
          ) : null}
        </Card>
      ) : null}

      <SyncFilesCard jobId={selected} sync={sync} />

      <Card id="card-env" title={t('环境')}>
        <dl className="grid grid-cols-[52px_minmax(0,1fr)] gap-x-2 gap-y-1 text-[11px]">
          {runner ? <EnvRow label="runner" value={runner.replace(/^runner /, '')} /> : null}
          {net ? <EnvRow label={t('网络')} value={networkPathSummary(net)} /> : null}
          {sync ? <EnvRow label={t('同步')} value={`${syncModeLabel(sync.mode)} ${sync.speed === '—' ? '' : sync.speed}`.trim()} /> : null}
          <EnvRow label={t('记录')} value={`~/.forge/history/${selected}`} mono />
        </dl>
      </Card>

      <Card
        id="card-events"
        title={t('事件')}
        right={`${envelopes.length} 条（不含日志）· 同类最后一条胜出`}
      >
        {rows.length ? (
          <div className="flex flex-col">
            {rows.map((r, i) => (
              <div key={i} className="flex gap-2 border-b border-border py-[3px] text-[11px] last:border-b-0">
                <span className="shrink-0 font-mono text-muted-foreground">{r.t}</span>
                <span className="shrink-0 font-medium">{r.phase}</span>
                <span className="min-w-0 flex-1 truncate text-muted-foreground" title={r.extra}>
                  {r.extra}
                </span>
              </div>
            ))}
          </div>
        ) : (
          <div className="text-[11px] text-muted-foreground">还没有阶段事件</div>
        )}
        <Button
          type="button"
          variant="link"
          id="open-raw"
          className="mt-1 h-auto justify-start p-0 text-[11px]"
          onClick={() => onToggleRaw(true)}
        >
          {t('查看原始事件流（含重复）')} →
        </Button>
      </Card>
    </div>
  )
}

/**
 * 「同步文件」卡。
 *
 * 两条数据来源，**都要**：
 * - `sync_completed` 事件（摘要行：模式/文件数/字节/耗时/速度）——事件流里有就有；
 * - `GET /api/jobs/{id}/sync-files`（逐行清单：A/M/D + 路径 + 大小）——单独的请求，
 *   因为它在**事件协议里不存在**（是同步流程落盘的旁路文件）。
 *
 * 整卡不渲染的判据：**两个都没有**。⚠️ 只有摘要没有清单是常见的（老记录、清单被清过），
 * 那时卡片仍然有意义（至少告诉你同步了多少文件）；而清单 404 与清单为空是两件事，
 * 文案必须分开（见 `useSyncFiles`）。
 */
function SyncFilesCard({ jobId, sync }: { jobId: string; sync: SyncCompletedInfo | null }) {
  const { t } = useI18n()
  const { state, manifest } = useSyncFiles(jobId)
  if (!sync && state !== 'ready') return null
  return (
    <Card id="card-sync-files" title={t('同步文件')} right={sync ? syncSummaryLine(sync) : undefined}>
      {state === 'ready' && manifest ? <SyncFileList manifest={manifest} /> : null}
      {state === 'loading' ? <div className="text-[11px] text-muted-foreground">{t('正在读取同步清单…')}</div> : null}
      {state === 'absent' ? <div className="text-[11px] text-muted-foreground">{t('这次构建没有同步清单')}</div> : null}
      {state === 'error' ? (
        <div className="text-[11px] text-destructive">{t('同步清单读取失败（不影响这次构建的结论）')}</div>
      ) : null}
    </Card>
  )
}

/** 清单本体：逐行 `A/M/D + 路径 + 大小`；截断时给「还有 N 个」。 */
function SyncFileList({ manifest }: { manifest: SyncFilesManifest }) {
  const { t } = useI18n()
  const entries = manifest.entries ?? []
  if (!entries.length) {
    // 拿到清单但是空的 —— 与"没有清单"不同（`full` 模式下 0 个文件也是合法结果）。
    return <div className="text-[11px] text-muted-foreground">{t('这次构建没有需要同步的文件')}</div>
  }
  const total = (manifest.added ?? 0) + (manifest.modified ?? 0) + (manifest.deleted ?? 0)
  const rest = manifest.truncated && total > entries.length ? total - entries.length : 0
  return (
    <>
      <div className="flex flex-col gap-[3px]">
        {entries.map((e, i) => {
          const v = syncOpVisual(e.op)
          return (
            <div key={`${e.path}-${i}`} className="flex gap-2 font-mono text-[11px]">
              <span className={`w-3 shrink-0 font-semibold ${v.className}`} title={e.op}>
                {v.label}
              </span>
              <span className="min-w-0 flex-1 truncate" title={e.path}>
                {e.path}
              </span>
              {/* 删除的条目没有字节数 ⇒ 用「—」而不是 0（0 会被读成"空文件"）。 */}
              <span className="shrink-0 text-muted-foreground">{e.bytes == null ? '—' : fmtBytes(e.bytes)}</span>
            </div>
          )
        })}
      </div>
      {rest > 0 ? <div className="mt-1.5 text-[11px] text-muted-foreground">{t('还有')} {rest} {t('个文件未列出')}</div> : null}
    </>
  )
}

function Card({ id, title, right, children }: { id: string; title: string; right?: string; children: ReactNode }) {
  return (
    <div id={id} className="rounded-lg bg-card p-3 ring-1 ring-foreground/10">
      {/* 🔴 标题与摘要的**宽度分配**必须写死在这里，不能靠"摘要上有 truncate"。
          `truncate` = `overflow:hidden + text-overflow:ellipsis + white-space:nowrap`，
          而 flex 子项的默认 `min-width:auto` **不允许它收缩到内容宽度以下**
          ⇒ 摘要撑住、标题被挤，标题就折成两行（m17：「同步 / 文件」，visual-qa 实测）。
          三件缺一不可：标题 `shrink-0 whitespace-nowrap`（不许被挤、不许断行）、
          摘要 `min-w-0`（让 truncate 真的生效）。 */}
      <div className="mb-1.5 flex items-baseline gap-2">
        <span className="card-title shrink-0 text-xs font-semibold whitespace-nowrap">{title}</span>
        {right ? <span className="card-right ml-auto min-w-0 truncate font-mono text-[11px] font-normal text-muted-foreground">{right}</span> : null}
      </div>
      {children}
    </div>
  )
}

function EnvRow({ label, value, mono }: { label: string; value: string; mono?: boolean }) {
  return (
    <>
      <dt className="text-muted-foreground">{label}</dt>
      <dd className={`min-w-0 break-all ${mono ? 'font-mono' : ''}`}>{value}</dd>
    </>
  )
}

/**
 * 产物行。⚠️「已复制」必须是**每个按钮自己的** state（早先在概览页吃过一次：
 * 点多产物列表里第 2 条会去改第 1 条的文案，而两者在截图上都"看起来正常"）。
 */
function ArtifactRow({
  artifact: a,
  jobId,
  toast,
}: {
  artifact: Artifact
  jobId: string
  toast: (t: string, k?: 'info' | 'error') => void
}) {
  const { flash, copy } = useCopy()
  const { t } = useI18n()
  const [installOpen, setInstallOpen] = useState(false)
  // index 是 artifact_completed 事件自身字段，**下载端点按它匹配**，不按数组下标。
  const index = Number.isInteger(a.index) ? (a.index as number) : null
  return (
    <div className="artifact-row rounded-md border border-border px-2.5 py-1.5">
      <div className="font-mono text-[12px] font-medium break-all">{a.name || t('产物')}</div>
      <div className="mt-0.5 text-[11px] text-muted-foreground">
        {fmtBytes(a.bytesTransferred ?? a.size)}
        {a.mode ? ` · ${a.mode}` : ''}
        {a.sha256 ? ` · sha ${String(a.sha256).slice(0, 12)}…` : ''}
      </div>
      <div className="mt-1.5 flex flex-wrap gap-1">
        <Button
          type="button"
          variant="outline"
          size="sm"
          className="artifact-copy h-6 px-2 text-[11px]"
          onClick={() => copy(a.localPath || '', { flash: t('已复制'), ok: t('已复制产物路径'), fail: t('复制失败，请检查浏览器权限') }, toast)}
        >
          {flash ?? t('复制路径')}
        </Button>
        {/* 「打开目录」= `POST /api/jobs/{id}/artifacts/{index}/reveal`（**接口早就在**：
            `ui/mod.rs` 的 `job_artifacts_reveal`）。这里原先的注释写着"阶段 2B 未落地"
            ——那条理由已经过期，visual-qa 的 M7 就是照这行注释抓的。
            「安装」只对 apk 显示——2026-09-20 待办把它从"只复制命令"升级成了真的执行
            `adb install`（旁边的 `InstallDialog`）：daemon 本来就在这台机器上常驻替用户跑
            本机命令（reveal/build/rerun 都是），"不跑 adb"这条豁免站不住，已推翻。 */}
        {index == null ? null : (
          <Button
            type="button"
            variant="outline"
            size="sm"
            className="artifact-reveal h-6 px-2 text-[11px]"
            id={`artifact-reveal-${index}`}
            onClick={async () => {
              const r = await postReveal(jobId, index)
              toast(r.ok ? t('已在本机文件管理器里打开') : writeFailureText(r, t('打开目录')), r.ok ? 'info' : 'error')
            }}
          >
            {t('打开目录')}
          </Button>
        )}
        {index != null && isApk(a.name) ? (
          <Button
            type="button"
            variant="outline"
            size="sm"
            className="artifact-install h-6 px-2 text-[11px]"
            id={`artifact-install-${index}`}
            onClick={() => setInstallOpen(true)}
          >
            {t('安装')}
          </Button>
        ) : null}
        {index == null ? null : (
          <Button asChild variant="outline" size="sm" className="artifact-download h-6 px-2 text-[11px]">
            <a href={`/api/jobs/${encodeURIComponent(jobId)}/artifacts/${index}`} title={t('下载产物')} aria-label={`${t('下载')} ${a.name || t('产物')}`}>
              <Download className="size-3" />
              {t('下载')}
            </a>
          </Button>
        )}
        {/* 「打开目录」= POST /reveal，阶段 2B 未落地 ⇒ 不显示这个按钮（不写个点了没反应的）。 */}
      </div>
      {index != null && isApk(a.name) ? (
        <InstallDialog open={installOpen} onClose={() => setInstallOpen(false)} jobId={jobId} artifact={a} toast={toast} />
      ) : null}
    </div>
  )
}
