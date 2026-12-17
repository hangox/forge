// manager/web/src/components/artifact-pull-section.tsx —— Job 详情页「产物拉取」健康摘要与明细
// （docs/design/20 §8.1/§8.2/§8.3/§8.4）。
//
// 【先讲意图】产物拉取是 job 终态之后可发生 0..N 次的客户端诊断事件，不属于 job 的一次性
// 生命周期。这一区块回答"拉取为什么慢、为什么失败、失败在哪一步、差量为什么没生效、重复拉取
// 发生了什么"——所以它分两层：上面是**健康摘要**（只聚合次数/状态/最近问题，绝不聚合 duration），
// 下面是**逐 session / 逐 artifact 明细**（每次 pull 一组，可重复、可展开）。
//
// 【三条硬约束（qa 的 9 条 e2e 直接测）】
//   1. transportSetupMs 显著大于 Σ item duration 时，必须**直接点名「传输建立异常」**——
//      只显示 session 总时长、让用户自己减的实现不通过。
//   2. 空态第三态（lostObservationCount>0）文案必须带作用域：「**这台客户端**有 N 条拉取观测
//      没能上报（可能包含其它 job）」——不许简写成「有 N 条观测丢失」，那会让读者误以为丢的是
//      这个 job 的。
//   3. 空态第一/二态合并显示「未见拉取上报」（旧 client 什么都不报，证据不存在是第二态的定义
//      本身，不伪造一个可判定状态）。
//
// 【为什么不 mock】沿用 19 §9.3：直接塞 DB 或 mock /api 都抓不到"manager 从 canonical
// artifactsResult 派生 name/sha/size"这个闭环，所以真实走 GET /api/jobs/:id/artifact-pulls。

import { useQuery } from '@tanstack/react-query'
import { ChevronDown, RefreshCw } from 'lucide-react'
import { api } from '@/lib/api'
import { Localized, useLocale, type Locale } from '@/lib/i18n'
import { formatBytes, formatDateTime, formatDurationMs, formatRate } from '@/lib/format'
import { bytesComparisonLabel, sameArtifactHistory } from '@/lib/artifact-pull-metrics'
import { Collapsible, CollapsibleContent, CollapsibleTrigger } from '@/components/ui/collapsible'
import { Button } from '@/components/ui/button'
import type { ArtifactPullItemView, ArtifactPullSessionView } from '@/lib/api'

// ── §8.4 信号 → 诊断动作。每个异常信号都要让用户知道下一步该干什么，不是只把数字摆出来。──

interface Diagnosis {
  explain: string
  action: string
}

const FAILURE_DIAGNOSIS: Record<string, Diagnosis> = {
  transport_setup_failed: { explain: '传输建立未完成', action: '检查网络/relay 选路后可重试' },
  snapshot_invalid: { explain: '产物快照异常', action: '检查 job 产物是否已被回收' },
  request_failed: { explain: '下载请求异常', action: '可重试；看已传字节判断中断位置' },
  stream_failed: { explain: '下载流中断', action: '可重试；看已传字节判断中断位置' },
  artifact_gone: { explain: '产物已消失（workspace/retention）', action: '重新构建，不建议反复重试 pull' },
  rejected: { explain: '远端拒绝', action: '按具体码决定重试或重新构建' },
  disk_write_failed: { explain: '本机磁盘写入异常', action: '查本机磁盘/权限/空间，不去修 runner' },
  permission_denied: { explain: '本机权限不足', action: '查本机目录权限' },
  integrity_mismatch: { explain: 'sha256 校验不匹配', action: '不使用该文件；保留旧产物；优先排查' },
  infra_error: { explain: '基础设施错误', action: '查 client 侧日志' },
}

/** 差量回退（fallback-full）：最终成功了也必须显示原因，这是 §8.4 的高优先级信号。 */
const FALLBACK_DIAGNOSIS: Record<string, Diagnosis> = {
  no_cache: { explain: '本机没有同槽位旧产物，差量无基线', action: '第一次正常；重复发生再查输出目录' },
  range_unsupported: { explain: 'runner/transport 不支持可信 Range', action: '查 runner 版本与 probe cache' },
  too_many_changed: { explain: '条目变化过多，差量收益不足', action: '正常退化；对比 entries changed/total' },
  checksum_mismatch: { explain: '差量组装/权威元数据完整性异常', action: '高优先级缺陷；保留 full 回退结果并报警' },
  write_failed: { explain: '差量写盘失败', action: '查本机磁盘/权限' },
  infra_error: { explain: '差量回退基础设施错误', action: '查 client 侧日志' },
}

const STAGE_DIAGNOSIS: Record<ArtifactPullItemView['failureStage'] & string, Diagnosis> = {
  transport_setup: { explain: '传输建立阶段未完成', action: '检查网络/relay 选路' },
  query_failed: { explain: '查询 job 未完成', action: '确认 manager 可达后重试' },
  snapshot_error: { explain: '产物快照阶段异常', action: '检查 job 产物是否已回收' },
  network: { explain: '网络/数据面中断', action: '可重试' },
  local_disk: { explain: '本机落盘异常', action: '查本机磁盘/权限/空间' },
  integrity: { explain: '完整性校验未通过', action: '不使用该文件；保留旧产物' },
  rejected: { explain: '远端拒绝', action: '按具体码决定重试或重建' },
  artifact_gone: { explain: '产物已随 workspace/retention 回收', action: '重新构建，不建议反复重试 pull' },
}

function diagnosisFor(item: ArtifactPullItemView): Diagnosis | null {
  if (item.failureCode !== null && FAILURE_DIAGNOSIS[item.failureCode]) return FAILURE_DIAGNOSIS[item.failureCode]
  if (item.failureStage !== null && STAGE_DIAGNOSIS[item.failureStage]) return STAGE_DIAGNOSIS[item.failureStage]
  return null
}

const MODE_LABEL: Record<ArtifactPullItemView['mode'], { zh: string; en: string }> = {
  delta: { zh: '差量', en: 'Delta' },
  full: { zh: '全量', en: 'Full' },
  'fallback-full': { zh: '差量回退全量', en: 'Delta fallback to full' },
}

const SESSION_STATUS_LABEL: Record<ArtifactPullSessionView['status'], { zh: string; en: string }> = {
  succeeded: { zh: '成功', en: 'Succeeded' },
  'partial-failed': { zh: '部分成功', en: 'Partially succeeded' },
  failed: { zh: '失败', en: 'Failed' },
}

const TRIGGER_LABEL: Record<ArtifactPullSessionView['trigger'], string> = {
  auto: '自动',
  manual: '手动',
}

/** 传输建立耗时多久算「显著大于产物传输」。判据：≥10s 且 > 3× Σ item duration——避免把
 * 几百毫秒的正常建立误报成异常，同时 60s vs 0.3s 这类真实事故一定触发。 */
const TRANSPORT_SETUP_ANOMALY_MS = 10_000
const TRANSPORT_SETUP_RATIO = 3

interface TransportAnomaly {
  transportSetupMs: number
  itemSumMs: number
  hostname: string
}

/** job 级派生（team-lead 定死，design/20 §8.1）：transportSetupMs 取最大值并标出属于哪一次 pull。 */
function transportAnomalyOf(sessions: ArtifactPullSessionView[]): TransportAnomaly | null {
  let best: TransportAnomaly | null = null
  for (const s of sessions) {
    if (s.transportSetupMs === null) continue
    const itemSumMs = s.items.reduce((sum, it) => sum + it.durationMs, 0)
    if (
      s.transportSetupMs >= TRANSPORT_SETUP_ANOMALY_MS &&
      s.transportSetupMs > TRANSPORT_SETUP_RATIO * itemSumMs &&
      (best === null || s.transportSetupMs > best.transportSetupMs)
    ) {
      best = { transportSetupMs: s.transportSetupMs, itemSumMs, hostname: s.hostname ?? s.clientEndpointId ?? '未知客户端' }
    }
  }
  return best
}

/** job 级派生（team-lead 定死，design/20 §8.1「为什么只能取最新」）：lostObservationCount 取
 * **receivedAt 最新**的那条 session 的值，不是 max。它是「客户端当前的积压量」，manager 确认
 * 接收后清零——取 max 会让清零失效，第三态警告永久常亮（比不显示更糟）。用 receivedAt（manager
 * 侧时间）而非 clientStartedAt：客户端时钟可能漂移，多机并发 pull 时 client 时间不可比。
 * receivedAt 是整数毫秒，outbox 批量重放会让多条 session 共享同一毫秒——平手时用 pullId 字典序
 * 决出「较新」，与 manager 的 `ORDER BY receivedAt DESC, pullId DESC` 完全一致（pull-observations.ts:188）。 */
function latestLostObservationCount(sessions: ArtifactPullSessionView[]): number {
  let latest: ArtifactPullSessionView | null = null
  for (const s of sessions) {
    if (
      latest === null ||
      s.receivedAt > latest.receivedAt ||
      (s.receivedAt === latest.receivedAt && s.pullId > latest.pullId)
    ) {
      latest = s
    }
  }
  return latest?.lostObservationCount ?? 0
}

function errorMessage(err: unknown): string {
  if (err instanceof Error) return err.message
  return String(err)
}

// ── 速率与字节对比展示（docs/design/20 §5.3，2026-09-03 补齐——之前漏看了这条规格，
// 自己发明了一个被 §4.2「跨 job 基线」否决的展示，现按文档重做）。
//
// 【§5.3 硬规格，逐字照做】
//   ① 吞吐 = transferredBytes / durationMs，**标签必须是「端到端有效速度」**——不能自己发明
//      「网速/下载速度/带宽」这类会被读成纯网络带宽的词。
//   ② transferredBytes > originalBytes 时（只有 fallback-full 会出现：探测字节 + 全量）
//      不显示负「节省率」，改显示「额外传输 X MB」。
//   ③（§4.2/§248）跨 job 拿一个「该 client 平时有多快」当基线是被否决的设计——artifact 名称、
//      大小、mode、机器、链路都可能不同，草率比较会制造假基线。V1 只允许**同一个 job、
//      同一个 artifactSha256** 的多次 attempt 互相对比（design/20 一行 41：mode、
//      actual/original bytes、duration、有效速度并排，让人肉眼区分"传得更多"还是
//      "相同字节但更慢"，manager 不下"慢了 N%"这种结论）。这份数据已经在当前页面加载的
//      session 列表里，不需要新查询。
//
// `bytesComparisonLabel` / `sameArtifactHistory` 两个纯函数搬到了 `@/lib/artifact-pull-metrics`
// 并配了单测（reviewer 复核 minor #1）——它们不含 JSX/DOM，没必要留在组件文件里让复核者
// 徒手验边界。

/** 单个 artifact 行：mode + 实际字节/原始字节 + 耗时 + 端到端有效速度 + 成败 + 诊断
 * + 同一 artifact 的历史 attempt（如果有）。 */
function ItemRow({ item, allItemsBySha }: { item: ArtifactPullItemView; allItemsBySha: Map<string, ArtifactPullItemView[]> }) {
  const { locale } = useLocale()
  const diagnosis = item.outcome === 'failed' ? diagnosisFor(item) : null
  const fallback =
    item.outcome === 'succeeded' && item.fallbackReason !== null ? (FALLBACK_DIAGNOSIS[item.fallbackReason] ?? null) : null
  const bytesComparison = bytesComparisonLabel(item)
  const history = item.outcome === 'succeeded' ? sameArtifactHistory(item, allItemsBySha) : []

  return (
    <div className="py-2">
      <div className="flex flex-wrap items-baseline gap-x-3 gap-y-1 text-sm">
        <span className="font-mono font-medium text-zinc-800">{item.artifactName}</span>
        <span className="text-zinc-500">{locale === 'en-US' ? MODE_LABEL[item.mode].en : MODE_LABEL[item.mode].zh}</span>
        <span className="font-mono text-zinc-500">
          {formatBytes(item.transferredBytes)} / {formatBytes(item.originalBytes)}
          {bytesComparison !== null && <span className="ml-1 text-zinc-400">（{bytesComparison}）</span>}
        </span>
        <span className="font-mono text-zinc-500">{formatDurationMs(item.durationMs)}</span>
        {item.outcome === 'succeeded' && (
          <span
            className="font-mono text-zinc-500"
            title={locale === 'en-US' ? 'Effective end-to-end speed = transferred bytes ÷ duration, including protocol overhead and local processing; it is not raw network bandwidth.' : '端到端有效速度 = 实际传输字节 ÷ 耗时——包含协议开销/本机处理时间，不是纯网络带宽（差量场景分母不是原始大小）'}
          >
            <Localized zh="端到端有效速度" en="Effective end-to-end speed" /> {formatRate(item.transferredBytes, item.durationMs)}
          </span>
        )}
        {item.outcome === 'succeeded' && fallback === null && <span className="text-emerald-600">✓</span>}
        {item.outcome === 'succeeded' && fallback !== null && (
          <span className="text-amber-700">⚠ 回退：{fallback.explain} · {fallback.action}</span>
        )}
        {item.outcome === 'failed' && (
          <span className="text-red-700">
            ✕ {diagnosis?.explain ?? '失败'}
            {diagnosis && <span className="text-red-600/70"> · {diagnosis.action}</span>}
            {item.failureCode !== null && <span className="ml-1 font-mono text-xs text-red-500/80">{item.failureCode}</span>}
          </span>
        )}
      </div>
      {/* design/20 §4.2/§248：只列同 job/同 sha 的历史 attempt 原始事实，不下"慢了 N%"这类
          跨 job 结论——只有 1 次 attempt（这次报障场景的常态）时没有历史，不显示这个区块，
          这是正确行为，不是遗漏。 */}
      {history.length > 0 && (
        <div className="mt-1 pl-1 text-xs text-zinc-500">
          同一产物（sha256 相同）在本 job 内的其它 {history.length} 次成功拉取：
          <ul className="mt-0.5 ml-4 list-disc space-y-0.5">
            {history.map((h) => (
              <li key={h.id} className="font-mono">
                {locale === 'en-US' ? MODE_LABEL[h.mode].en : MODE_LABEL[h.mode].zh} {formatBytes(h.transferredBytes)}/{formatBytes(h.originalBytes)} · {formatDurationMs(h.durationMs)} · <Localized zh="端到端有效速度" en="Effective end-to-end speed" /> {formatRate(h.transferredBytes, h.durationMs)}
              </li>
            ))}
          </ul>
        </div>
      )}
    </div>
  )
}

/** 单个 session 组标题：时间 · 来源 · 状态 · 计数 · 本次命令时长。 */
function sessionSummary(s: ArtifactPullSessionView, locale: Locale): string {
  const host = s.hostname ?? s.clientEndpointId ?? (locale === 'en-US' ? 'Unknown client' : '未知客户端')
  const counts =
    s.status === 'partial-failed'
      ? locale === 'en-US' ? `${s.succeededCount} succeeded / ${s.failedCount} failed / ${s.unattemptedCount} not attempted` : `${s.succeededCount} 成功 / ${s.failedCount} 失败 / ${s.unattemptedCount} 未尝试`
      : s.status === 'succeeded'
        ? locale === 'en-US' ? `${s.attemptedCount} artifacts` : `${s.attemptedCount} 个产物`
        : s.failedCount > 0
          ? locale === 'en-US' ? `${s.failedCount} failed` : `${s.failedCount} 失败`
          : ''
  const status = locale === 'en-US' ? SESSION_STATUS_LABEL[s.status].en : SESSION_STATUS_LABEL[s.status].zh
  const trigger = locale === 'en-US' ? ({ cli: 'CLI ', manual: 'manual ' } as Record<string, string>)[s.trigger] ?? `${s.trigger} ` : `${TRIGGER_LABEL[s.trigger]}拉取`
  return `${formatDateTime(s.clientStartedAt)} · ${host} · ${status}${counts ? ` · ${counts}` : ''} · ${trigger}${locale === 'en-US' ? 'pull' : ''} · ${locale === 'en-US' ? 'Command' : '本次命令'} ${formatDurationMs(s.durationMs)}`
}

// ── 网络路径展示（design/20 §4.5/§8.1）───────────────────────────────────────────
// 【两条硬约束，务必分清「显示」与「猜」】
//   ① 禁止把 kind=ip 翻译成「直连」——它可能是套在 Tailscale DERP 上的 IP 路径，
//      没有品牌级证据就只写 `Iroh IP`（§8.1）；
//   ② 禁止从 IP 网段推导 ZeroTier/Tailscale 品牌——网段会变，写死映射会在网段变化那天
//      变成自信的错误答案（§4.5 #5）。
// ⚠️ 但「显示 tailscale0」≠「按网段猜 Tailscale」：tailscale0 是操作系统给出的接口名，
//   是原始事实，如实显示是对的；从 192.168.183.x 推导出 "ZeroTier" 才是猜，网段一变就成了
//   自信的错误答案。禁的是后者，不是前者——把接口名也删掉才是真的丢信息（复核 e644646）。

type NetworkPathSummary = NonNullable<ArtifactPullSessionView['networkPath']>
type NetworkPathSample = NetworkPathSummary['finalPaths'][number]

/** 一条路径 → 展示文案。kind 是开放字符串，只做事实级翻译，不做品牌推导。 */
function formatPathSample(p: NetworkPathSample): string {
  if (p.kind === 'http') return 'HTTP'
  if (p.relayUrl !== null) return `Iroh Relay · ${p.relayUrl}`
  if (p.kind === 'ip') {
    const parts = ['Iroh IP']
    if (p.interfaceName !== null) parts.push(p.interfaceName)
    if (p.localIp !== null && p.remoteIp !== null) parts.push(`${p.localIp} → ${p.remoteIp}`)
    else if (p.remoteIp !== null) parts.push(p.remoteIp)
    if (p.rttMs !== null) parts.push(`RTT ${p.rttMs}ms`)
    return parts.join(' · ')
  }
  // 未知未来 kind：中性展示、亮出原始 kind，不归并成认识的那个（§4.5 #8 / 复核缺陷⑥——
  // 把不知道的东西显示成一个具体答案，跟 kind=ip 把 ZT/TS 说成同一条是同一种病）。
  return `Iroh 路径（${p.kind}）`
}

/** 组标题里的路径一行。networkPath null 时结合 failureStage 区分（§4.5 #4）：transport_setup
 * → 「传输建立失败，未形成路径」；否则 → 「路径未知（旧 client 或未采集）」。 */
function pathLine(s: ArtifactPullSessionView): string {
  const np = s.networkPath
  if (np == null) {
    return s.failureStage === 'transport_setup' ? '传输建立失败，未形成路径' : '路径未知（旧 client 或未采集）'
  }
  if (np.transportKind === 'http') return '路径 HTTP'
  const selected = np.finalPaths.find((p) => p.selected) ?? null
  const base = selected !== null ? `路径 ${formatPathSample(selected)}` : '路径 当前选路未知'
  const extras: string[] = []
  if (np.selectedChangeCount > 0) extras.push(`切换 ${np.selectedChangeCount} 次`)
  // §4.5 #3：丢帧/截断必须显示「路径历史不完整」，不能把缺证据显示成「未切换」。
  if (np.missedEventCount > 0 || np.truncated) extras.push('路径历史不完整')
  return extras.length > 0 ? `${base} · ${extras.join(' · ')}` : base
}

function SessionGroup({
  session,
  defaultOpen,
  allItemsBySha,
}: {
  session: ArtifactPullSessionView
  defaultOpen: boolean
  allItemsBySha: Map<string, ArtifactPullItemView[]>
}) {
  const { locale } = useLocale()
  const isProblem = session.status !== 'succeeded'
  const np = session.networkPath
  // 完整候选/选中历史只在展开区显示，避免主列表变成网络调试器（§7.4 #8）。
  const hasPathDetails = np !== null && np !== undefined && (np.finalPaths.length > 0 || np.selectedHistory.length > 0)
  return (
    <Collapsible
      defaultOpen={defaultOpen}
      className={`rounded-lg border ${isProblem ? 'border-red-200 bg-red-50/40' : 'border-zinc-200 bg-white'}`}
    >
      <CollapsibleTrigger className="group flex w-full items-center justify-between gap-4 px-4 py-3 text-left">
        <div className="flex min-w-0 items-center gap-2">
          <ChevronDown className="size-4 shrink-0 text-zinc-400 transition-transform group-data-[state=closed]:-rotate-90" aria-hidden="true" />
          <span className="truncate text-sm">{sessionSummary(session, locale)}</span>
        </div>
        {/* §8.1：session 组标题显示最终 selected 路径；缺失时按 failureStage 区分三态。 */}
        <span data-testid="path-line" className="shrink-0 font-mono text-xs text-zinc-500">{pathLine(session)}</span>
      </CollapsibleTrigger>
      <CollapsibleContent>
        <div className="border-t border-zinc-200 px-4 py-2">
          {hasPathDetails && (
            <div className="mb-2 space-y-1.5 border-b border-zinc-100 pb-2">
              <div className="text-xs text-zinc-500">
                <span className="font-medium text-zinc-600"><Localized zh="路径候选" en="Path candidates" /></span>
                <span className="ml-2">{np!.transportKind === 'http' ? 'HTTP' : np!.finalPaths.map((p) => (p.selected ? '✓ ' : '') + formatPathSample(p)).join('　|　')}</span>
              </div>
              {np!.selectedHistory.length > 0 && (
                <div className="text-xs text-zinc-500">
                  <span className="font-medium text-zinc-600">切换历史（{np!.selectedChangeCount} 次）</span>
                  <ul data-testid="path-history" className="ml-2 mt-0.5 space-y-0.5">
                    {np!.selectedHistory.map((ev, i) => (
                      <li key={i} className="font-mono">
                        {ev.observedAtMs}ms → {formatPathSample(ev.path)}
                      </li>
                    ))}
                  </ul>
                </div>
              )}
              {(np!.missedEventCount > 0 || np!.truncated) && (
                <p className="text-xs text-amber-700">
                  ⚠ 历史不完整{np!.missedEventCount > 0 ? `：丢帧 ${np!.missedEventCount}` : ''}{np!.truncated ? '：已截断' : ''}
                </p>
              )}
            </div>
          )}
          {session.items.length === 0 ? (
            <p className="py-1 text-sm text-zinc-500">
              {session.failureStage !== null
                ? `${STAGE_DIAGNOSIS[session.failureStage]?.explain ?? '失败'}（无逐产物明细）`
                : '无逐产物明细'}
            </p>
          ) : (
            <div className="divide-y divide-zinc-100">
              {session.items.map((item) => (
                <ItemRow key={item.id} item={item} allItemsBySha={allItemsBySha} />
              ))}
            </div>
          )}
          {session.unattemptedCount > 0 && (
            <p className="py-1 text-xs text-zinc-500">另有 {session.unattemptedCount} 个产物未尝试（本次 pull 在它们之前就结束了）</p>
          )}
        </div>
      </CollapsibleContent>
    </Collapsible>
  )
}

export function ArtifactPullSection({ jobId }: { jobId: string }) {
  const { data, error, isLoading, refetch, isRefetching } = useQuery({
    queryKey: ['artifact-pulls', jobId],
    queryFn: () => api.artifactPulls(jobId),
    enabled: Boolean(jobId),
  })

  const sessions = data?.items ?? []
  const lostObservationCount = latestLostObservationCount(sessions)
  const transportAnomaly = transportAnomalyOf(sessions)
  const hasProblem = sessions.some((s) => s.status !== 'succeeded')

  // design/20 §4.2/§248：同 job/同 sha 重复 attempt 对比的数据源——用当前已加载的 session
  // 列表建索引，不发新请求（跨 job 基线才需要新查询，而那个方向已被文档否决）。
  const allItemsBySha = new Map<string, ArtifactPullItemView[]>()
  for (const s of sessions) {
    for (const it of s.items) {
      if (it.outcome !== 'succeeded') continue
      const list = allItemsBySha.get(it.artifactSha256) ?? []
      list.push(it)
      allItemsBySha.set(it.artifactSha256, list)
    }
  }

  // 有失败/部分成功时优先展开最近问题 session；全部成功时默认展开最近一次（§8.1）。
  const defaultOpenIndex = (() => {
    const problemIdx = sessions.findIndex((s) => s.status !== 'succeeded')
    return problemIdx >= 0 ? problemIdx : 0
  })()

  return (
    <section className="rounded-lg border border-zinc-200 bg-white" aria-labelledby="artifact-pull-title">
      <div className="flex items-center justify-between border-b border-zinc-200 px-5 py-4">
        <div>
          <h2 id="artifact-pull-title" className="font-medium"><Localized zh="产物拉取" en="Artifact pull" /></h2>
          <p className="mt-1 text-xs text-zinc-500"><Localized zh="客户端自报，可重复发生（终态之后仍可拉取）" en="Reported by the client; repeatable after a terminal state" /></p>
        </div>
        <Button variant="outline" size="sm" onClick={() => void refetch()} disabled={isRefetching}>
          <RefreshCw className="size-3.5" aria-hidden="true" />
          <Localized zh="刷新" en="Refresh" />
        </Button>
      </div>

      <div className="px-5 py-4">
        {isLoading ? (
          <p className="text-sm text-zinc-400"><Localized zh="加载中…" en="Loading…" /></p>
        ) : error ? (
          <div>
            <p className="text-sm text-red-700"><Localized zh="拉取诊断加载失败：" en="Failed to load pull diagnostics: " />{errorMessage(error)}</p>
            <Button variant="outline" size="sm" className="mt-2" onClick={() => void refetch()}>
              <Localized zh="重试" en="Retry" />
            </Button>
          </div>
        ) : sessions.length === 0 ? (
          // 空态第一/二态合并（§8.1）：「未见拉取上报」+ 解释性说明，不显示成可判定的第二态。
          <div>
            <p className="text-sm text-zinc-400"><Localized zh="未见拉取上报" en="No pull reports found" /></p>
            <p className="mt-1 text-xs text-zinc-500"><Localized zh="若使用的是旧版 client，拉取不会被记录。" en="Pulls from older clients are not recorded." /></p>
          </div>
        ) : (
          <div className="space-y-4">
            {lostObservationCount > 0 && (
              <p className="rounded-md border border-amber-200 bg-amber-50 px-4 py-3 text-sm text-amber-800">
                <Localized zh={<>⚠ 这台客户端有 {lostObservationCount} 条拉取观测没能上报（可能包含其它 job）——这些拉取真实发生过，但结果与耗时没有记录到本页。</>} en={<>⚠ This client has {lostObservationCount} pull observations that were not reported (possibly from other jobs). The pulls happened, but their results and timing are not shown here.</>} />
              </p>
            )}
            {transportAnomaly !== null && (
              <p className="rounded-md border border-amber-200 bg-amber-50 px-4 py-3 text-sm text-amber-800">
                <Localized zh={<>⚠ 传输建立异常：建立传输耗时 {formatDurationMs(transportAnomaly.transportSetupMs)}，远超产物传输 {formatDurationMs(transportAnomaly.itemSumMs)}（来自 {transportAnomaly.hostname} 的拉取）——慢不在产物本身，在建立传输这一段。</>} en={<>⚠ Transport setup is anomalous: setup took {formatDurationMs(transportAnomaly.transportSetupMs)}, far longer than artifact transfer {formatDurationMs(transportAnomaly.itemSumMs)} (pull from {transportAnomaly.hostname}). The delay is in setup.</>} />
              </p>
            )}
            <div className="text-sm text-zinc-700">
              <Localized zh="产物拉取健康：" en="Artifact pull health: " />
              {hasProblem ? (
                <span className="font-medium text-red-700"><Localized zh="⚠ 有问题" en="⚠ Has issues" /></span>
              ) : (
                <span className="font-medium text-emerald-700"><Localized zh="✓ 正常" en="✓ Healthy" /></span>
              )}
              <span className="text-zinc-500"> · {sessions.length} <Localized zh="次拉取" en="pulls" /></span>
            </div>
            <div className="space-y-2">
              {sessions.map((s, i) => (
                <SessionGroup key={s.pullId} session={s} defaultOpen={i === defaultOpenIndex} allItemsBySha={allItemsBySha} />
              ))}
            </div>
          </div>
        )}
      </div>
    </section>
  )
}
