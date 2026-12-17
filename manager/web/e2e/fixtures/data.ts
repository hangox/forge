// manager/web/e2e/fixtures/data.ts —— 测试数据构造器
//
// 【设计意图】A 表（Reports 永久能力）需要"真实落在磁盘 + 真实落在 DB"的报告数据。报告必须
// 走真实 POST /v1/reports 上传（project token 鉴权 + 流式落盘），不能直接往 SQLite 塞行——
// 直接塞行会绕过 writeReportStream 的路径生成（`YYYY-MM-DD/<id>.gz`），让"磁盘事实"和"DB 事实"
// 各说各话，而 A 表恰恰要断言两者指向同一对象（19 §6.2）。所以这里的所有构造都是"真实副作用"。
//
// 用例先 `makeAdminClient` 登 admin、`createProject` 拿 project token，再 `seedReports` 上传，
// 最后断言四路一致。

import { gzipSync } from 'node:zlib'
import { mkdirSync, writeFileSync } from 'node:fs'
import { join } from 'node:path'
import type { ManagerClient } from './manager'
import type { ArtifactPullItemPayload, ArtifactPullSessionPayload, PullFailureStage, PullNetworkPathSamplePayload, PullNetworkPathSummaryPayload } from './manager'

/** 造一段真实 gzip 内容（gzip 魔数 + 可解压正文），大小由正文长度近似决定。 */
export function makeGzip(approxBytes: number, label = 'forge-e2e-report'): Buffer {
  const filler = `${label}:${'x'.repeat(Math.max(0, approxBytes - label.length - 16))}`
  return gzipSync(Buffer.from(filler, 'utf-8'))
}

export interface SeededReport {
  reportId: string
  sizeBytes: number
}

/** 用 project token 走真实上传路径，种 N 份报告。返回上传成功的 reportId 列表。 */
export async function seedReports(
  client: ManagerClient,
  projectToken: string,
  count: number,
  approxBytesEach = 1024,
): Promise<SeededReport[]> {
  const out: SeededReport[] = []
  for (let i = 0; i < count; i++) {
    const gz = makeGzip(approxBytesEach, `report-${i}`)
    const uploaded = await client.uploadReport(projectToken, gz, { hostname: `e2e-host-${i}` })
    out.push({ reportId: uploaded.reportId, sizeBytes: uploaded.sizeBytes })
  }
  return out
}

/** 在 reports 根目录放一个"未知哨兵"文件——A 表用它证明清空不会碰不属于报告的东西（19 §6.2）。 */
export function writeSentinelFile(reportsDir: string, name = 'not-a-report.txt', content = 'sentinel-do-not-delete'): string {
  const p = join(reportsDir, name)
  mkdirSync(reportsDir, { recursive: true })
  writeFileSync(p, content, 'utf-8')
  return p
}

// ── 产物拉取观测（design/20 §4.1/§8）数据构造器。只造客户端自报字段（name/sha/size 由
// manager 从 canonical artifactsResult 派生），并保证 session 计数自洽（attempted = success
// + failed，items.length = attempted——schema superRefine 强制）。──

let itemSeq = 0
let sessionSeq = 0

/** 造一条 artifact item（客户端自报）。 */
export function makePullItem(overrides: Partial<ArtifactPullItemPayload> = {}): ArtifactPullItemPayload {
  itemSeq += 1
  return {
    id: `apo_${Date.now().toString(36)}_${itemSeq}`,
    artifactIndex: 0,
    ordinal: 0,
    mode: 'full',
    outcome: 'succeeded',
    transferredBytes: 1024,
    durationMs: 500,
    fallbackReason: null,
    failureStage: null,
    failureCode: null,
    entriesChanged: null,
    entriesTotal: null,
    ...overrides,
  }
}

/** 造一条自洽的 session（item 数量 = attemptedCount，计数由 items 派生，不靠调用方心算）。 */
export function makePullSession(overrides: {
  pullId?: string
  clientInvocationId?: string | null
  trigger?: 'auto' | 'manual'
  status?: 'succeeded' | 'partial-failed' | 'failed'
  expectedCount?: number | null
  durationMs?: number
  transportSetupMs?: number | null
  lostObservationCount?: number
  failureStage?: PullFailureStage | null
  failureCode?: string | null
  hostname?: string | null
  clientVersion?: string
  networkPath?: PullNetworkPathSummaryPayload | null
  items?: ArtifactPullItemPayload[]
} = {}): ArtifactPullSessionPayload {
  sessionSeq += 1
  const items = overrides.items ?? [makePullItem()]
  const succeededCount = items.filter((i) => i.outcome === 'succeeded').length
  const failedCount = items.length - succeededCount
  const expectedCount = overrides.expectedCount === undefined ? items.length : overrides.expectedCount
  const unattemptedCount = Math.max(0, (expectedCount ?? items.length) - items.length)
  return {
    pullId: overrides.pullId ?? `pul_${Date.now().toString(36)}_${sessionSeq}`,
    clientInvocationId: overrides.clientInvocationId === undefined ? null : overrides.clientInvocationId,
    trigger: overrides.trigger ?? 'manual',
    status: overrides.status ?? (failedCount > 0 ? 'partial-failed' : 'succeeded'),
    expectedCount,
    attemptedCount: items.length,
    succeededCount,
    failedCount,
    unattemptedCount,
    durationMs: overrides.durationMs ?? items.reduce((s, i) => s + i.durationMs, 0),
    transportSetupMs: overrides.transportSetupMs === undefined ? null : overrides.transportSetupMs,
    lostObservationCount: overrides.lostObservationCount ?? 0,
    failureStage: overrides.failureStage ?? null,
    failureCode: overrides.failureCode ?? null,
    clientStartedAt: Date.now(),
    clientEndpointId: null,
    hostname: overrides.hostname === undefined ? null : overrides.hostname,
    clientVersion: overrides.clientVersion ?? '0.0.0-e2e',
    networkPath: overrides.networkPath === undefined ? null : overrides.networkPath,
    items,
  }
}

/** 造一条网络路径样本（design/20 §4.5）。 */
export function makeNetworkPathSample(overrides: Partial<PullNetworkPathSamplePayload> = {}): PullNetworkPathSamplePayload {
  return {
    kind: 'ip',
    localIp: '192.168.183.243',
    remoteIp: '192.168.183.46',
    relayUrl: null,
    interfaceName: 'zt7nnjodol',
    selected: false,
    rttMs: 57,
    ...overrides,
  }
}

/** 造一份网络路径摘要（design/20 §4.5）：默认两条候选、selected 为 ZeroTier DIRECT、
 * 无切换历史（⑨：selectedHistory 是纯切换日志，无初始条目）。 */
export function makeNetworkPath(overrides: Partial<PullNetworkPathSummaryPayload> = {}): PullNetworkPathSummaryPayload {
  const selected = makeNetworkPathSample({ selected: true })
  const alternate = makeNetworkPathSample({
    selected: false,
    localIp: '100.96.64.57',
    remoteIp: '10.211.219.45',
    interfaceName: 'tailscale0',
    rttMs: 180,
  })
  return {
    transportKind: 'iroh',
    finalPaths: [selected, alternate],
    selectedHistory: [],
    selectedChangeCount: 0,
    missedEventCount: 0,
    truncated: false,
    ...overrides,
  }
}
