// manager/src/lib/protocol.ts
//
// #58：manager↔runner 控制面协议的 observe 阶段。JSON request/response 都经 zod→typify 严格
// 解析，不能靠在 body 里新增“版本字段”协商（新旧任一端都可能因未知字段先拒绝）；因此使用
// 老版本自然忽略的 HTTP headers 传递观测信息。
//
// `_protocol.json` 的 digest 来自 schema/protocol.ts curated control contracts，而不是全仓库
// schema：管理页/client-only 的 schema 改动不应让 runner 误报漂移。清单自身由
// protocol-coverage.test.ts 反向验证所有 runner 控制路由都已登记。

import { eq } from 'drizzle-orm'
import protocolManifest from '../../../schema/_protocol.json'
import type { Db } from '../db/client.ts'
import { TUNNEL_WIRE_VERSION } from '../../schema/protocol.ts'

export { TUNNEL_WIRE_VERSION } from '../../schema/protocol.ts'
import { runners } from '../db/schema.ts'
import { now } from './time.ts'

export const RUNNER_PROTOCOL_DIGEST_HEADER = 'X-Forge-Runner-Control-Protocol-Digest'
export const RUNNER_PROTOCOL_REVISION_HEADER = 'X-Forge-Runner-Control-Protocol-Revision'
export const RUNNER_PROTOCOL_MIN_PEER_REVISION_HEADER = 'X-Forge-Runner-Control-Min-Peer-Revision'
export const MANAGER_PROTOCOL_DIGEST_HEADER = 'X-Forge-Manager-Control-Protocol-Digest'
export const MANAGER_PROTOCOL_REVISION_HEADER = 'X-Forge-Manager-Control-Protocol-Revision'
export const MANAGER_PROTOCOL_MIN_PEER_REVISION_HEADER = 'X-Forge-Manager-Control-Min-Peer-Revision'
export const RUNNER_TUNNEL_WIRE_VERSION_HEADER = 'X-Forge-Runner-Tunnel-Wire-Version'
export const MANAGER_TUNNEL_WIRE_VERSION_HEADER = 'X-Forge-Manager-Tunnel-Wire-Version'
export const RUNNER_CAPABILITIES_HEADER = 'X-Forge-Runner-Capabilities'
// D 档 T05：optional capability 的 digest 走独立 header（base64url(JSON)，形如
// `{"iroh-data-v1":"sha256:..."}`）。与 `RUNNER_CAPABILITIES_HEADER`（能力名）配套——
// optional capability 名在 capabilities 里、digest 在这里；per-job capability 只有名没有 digest。
// base64url 避免 JSON 里的逗号/冒号在 header 里转义（13-02 §7.1）。
export const RUNNER_CAPABILITY_DIGESTS_HEADER = 'X-Forge-Runner-Capability-Digests'

export const MANAGER_CONTROL_PROTOCOL = protocolManifest

// relay_protocol 是手写二进制帧协议，不属于 zod→JSON Schema 生成链；它必须独立演进，不能
// 因为控制面 digest 恰好相同就假定 WebSocket 多路复用帧也一定能互通。版本号仍从
// schema/protocol.ts 的同一份合同导入，避免 manager/runner 两侧各手写一份常量。

export interface ReportedRunnerProtocol {
  digest: string | null
  revision: number | null
  minPeerRevision: number | null
}

export type RunnerProtocolStatus = 'unknown' | 'compatible' | 'incompatible'

// 只用来抑制同一 runner 每 10 秒 heartbeat 的重复日志（ERROR=revision 不兼容 / WARN=digest 漂移），
// 不是协议真相源。manager 重启会自然清空它；manager digest 或 runner 自报任一变化也会换 key，
// 使一条已经打过的诊断在事实变化后能再次出现。
const lastLoggedObservationKeyByRunnerId = new Map<string, string>()

// 绑定到 Db 实例的协议观测节流缓存：协议签名未变化且距上次落库不足 60s 时跳过 SQLite 写事务，
// 避免每 10s 心跳和长轮询把 runners 表变成高竞争写热点；签名任一变化立即穿透落库。
const PROTOCOL_OBSERVE_THROTTLE_MS = 60_000
const protocolObserveCacheByDb = new WeakMap<
  Db,
  Map<string, { signature: string; observedAt: number }>
>()

function parseNonNegativeInt(raw: string | undefined): number | null {
  if (raw === undefined) return null
  const value = Number(raw)
  return Number.isInteger(value) && value >= 0 ? value : null
}

/** 从 request headers 提取 runner 自报版本。revision/min-peer 决定兼容性，缺任一即 legacy/unknown；
 *  digest 仅作漂移诊断，独立成可空字段——#74 起 compatible 判据只看 revision 区间，digest 缺失
 *  不再把 runner 打成 unknown。 */
export function readRunnerProtocol(getHeader: (name: string) => string | undefined): ReportedRunnerProtocol {
  const digest = getHeader(RUNNER_PROTOCOL_DIGEST_HEADER) ?? null
  const revision = parseNonNegativeInt(getHeader(RUNNER_PROTOCOL_REVISION_HEADER))
  const minPeerRevision = parseNonNegativeInt(getHeader(RUNNER_PROTOCOL_MIN_PEER_REVISION_HEADER))
  return { digest, revision, minPeerRevision }
}

export function readRunnerTunnelWireVersion(getHeader: (name: string) => string | undefined): number | null {
  return parseNonNegativeInt(getHeader(RUNNER_TUNNEL_WIRE_VERSION_HEADER))
}

/** 从 request headers 提取 runner 自报的 capability 集合。能力名（per-job + optional）在
 *  `X-Forge-Runner-Capabilities`（逗号分隔）；optional capability 的 digest 在
 *  `X-Forge-Runner-Capability-Digests`（base64url(JSON)）。缺 header（旧 runner）或空串都算空——
 *  一个没报能力的 runner 不满足任何需要能力的 job，调度时自然被排除；optional capability 缺
 *  digest 则被判 unknown（见 `runnerCapabilityStatus`）。 */
export interface ReportedRunnerCapabilities {
  names: string[]
  digests: Record<string, string>
}

export type RunnerCapabilityStatus = 'unknown' | 'compatible' | 'incompatible'

export function readRunnerCapabilities(
  getHeader: (name: string) => string | undefined,
): ReportedRunnerCapabilities {
  const raw = getHeader(RUNNER_CAPABILITIES_HEADER)
  const names = raw
    ? raw
        .split(',')
        .map((c) => c.trim())
        .filter((c) => c.length > 0)
    : []
  const digests = readRunnerCapabilityDigests(getHeader)
  return { names, digests }
}

/** 解析 `X-Forge-Runner-Capability-Digests`：base64url(JSON) → `Record<capabilityName, digest>`。
 *  非法 JSON / 非对象 / 缺 header 都算空 map（old runner / 未实现），不抛异常——观测字段，坏数据
 *  宁可当 unknown，不能让整个控制请求 500。 */
export function readRunnerCapabilityDigests(
  getHeader: (name: string) => string | undefined,
): Record<string, string> {
  const raw = getHeader(RUNNER_CAPABILITY_DIGESTS_HEADER)
  if (!raw) return {}
  try {
    const json = Buffer.from(raw, 'base64url').toString('utf8')
    const parsed: unknown = JSON.parse(json)
    if (parsed === null || typeof parsed !== 'object' || Array.isArray(parsed)) return {}
    const out: Record<string, string> = {}
    for (const [k, v] of Object.entries(parsed)) {
      if (typeof v === 'string') out[k] = v
    }
    return out
  } catch {
    return {}
  }
}

/** 判断 runner 对某个 optional capability 的观测状态（13-02 §7.1）：
 *  - 没声明该能力名 → `unknown`（不是 incompatible——旧 runner 没有 Iroh 是正常的，不该标红）；
 *  - 声明了、digest 与 manager 期望一致 → `compatible`；
 *  - 声明了、digest 缺失或不一致 → `incompatible`。 */
export function runnerCapabilityStatus(
  reported: ReportedRunnerCapabilities,
  capability: string,
): RunnerCapabilityStatus {
  if (!reported.names.includes(capability)) return 'unknown'
  // _protocol.json 的 JSON import 会把 optionalCapabilities 推断成字面量 key 类型（当前只有
  // iroh-data-v1），用 string 索引会报 TS7053——这里断言成通用 Record 形状（T02 加第二个 optional
  // capability 时 JSON 里自然多一个 key，这个断言不需要跟着改）。
  const optionalCapabilities = MANAGER_CONTROL_PROTOCOL.optionalCapabilities as
    | Record<string, { digest: string }>
    | undefined
  const expected = optionalCapabilities?.[capability]?.digest
  const actual = reported.digests[capability]
  if (expected === undefined) return 'unknown' // manager 不认识这个 capability，无法判断
  if (actual === undefined) return 'incompatible' // 声明了名字但没带 digest
  return actual === expected ? 'compatible' : 'incompatible'
}

/**
 * 记录 runner 本次控制请求自报的协议事实。缺 header 的旧 runner 同样写 observedAt，页面能区分
 * “从未见过”与“在线但 legacy unknown”；compatibility 则由查询时当前 manager manifest 现算。
 */
export function observeRunnerProtocol(
  db: Db,
  runnerId: string,
  reported: ReportedRunnerProtocol,
  tunnelWireVersion: number | null,
  capabilities: ReportedRunnerCapabilities,
): void {
  // 除了持久化事实，还要在首次观察到某一组不兼容/漂移事实时留结构化日志——页面有人看才
  // 知道的信号不够，2026-08-21 的事故正是靠临时开 runner 日志才摸到根因。compatibility
  // 始终按当前 manager manifest 即时计算，绝不持久化成陈旧布尔值。
  const nextStatus = runnerProtocolStatus(reported)
  const digestDrift =
    nextStatus === 'compatible' &&
    reported.digest !== null &&
    reported.digest !== MANAGER_CONTROL_PROTOCOL.digest

  const t = now()
  const signature = JSON.stringify([
    reported.digest,
    reported.revision,
    reported.minPeerRevision,
    tunnelWireVersion,
    capabilities.names,
    capabilities.digests,
  ])
  let dbCache = protocolObserveCacheByDb.get(db)
  if (!dbCache) {
    dbCache = new Map()
    protocolObserveCacheByDb.set(db, dbCache)
  }
  const prev = dbCache.get(runnerId)
  if (!prev || prev.signature !== signature || t - prev.observedAt >= PROTOCOL_OBSERVE_THROTTLE_MS) {
    db.update(runners)
      .set({
        controlProtocolDigest: reported.digest,
        controlProtocolRevision: reported.revision,
        controlProtocolMinPeerRevision: reported.minPeerRevision,
        tunnelWireVersion,
        protocolObservedAt: t,
        // #74：能力是独立维度，跟 protocol 一起持久化成「观测到的事实」，调度按它过滤，不参与兼容判定。
        runnerCapabilities: capabilities.names,
        // D 档 T05：optional capability 的 digest 也持久化（观测字段），页面据此区分
        // unknown/compatible/incompatible，不参与 baseline 兼容判定。
        capabilityDigests: capabilities.digests,
      })
      .where(eq(runners.id, runnerId))
      .run()
    dbCache.set(runnerId, { signature, observedAt: t })
  }

  const observationKey = [
    reported.digest ?? 'missing',
    reported.revision ?? 'missing',
    reported.minPeerRevision ?? 'missing',
    MANAGER_CONTROL_PROTOCOL.digest,
    MANAGER_CONTROL_PROTOCOL.revision,
    MANAGER_CONTROL_PROTOCOL.minPeerRevision,
  ].join('|')
  if (nextStatus === 'incompatible') {
    if (lastLoggedObservationKeyByRunnerId.get(runnerId) !== observationKey) {
      console.error(
        `[protocol] RUNNER_PROTOCOL_INCOMPATIBLE runnerId=${runnerId} ` +
          `reportedDigest=${reported.digest ?? 'missing'} reportedRevision=${reported.revision ?? 'missing'} ` +
          `reportedMinPeerRevision=${reported.minPeerRevision ?? 'missing'} ` +
          `managerDigest=${MANAGER_CONTROL_PROTOCOL.digest} managerRevision=${MANAGER_CONTROL_PROTOCOL.revision} ` +
          `managerMinPeerRevision=${MANAGER_CONTROL_PROTOCOL.minPeerRevision}`,
      )
      lastLoggedObservationKeyByRunnerId.set(runnerId, observationKey)
    }
  } else if (digestDrift) {
    // #74：revision 区间已满足（仍是 compatible），digest 不同只说明两端 schema 有漂移——降级为
    // 诊断证据，不阻塞调度。留 WARN 是为了保留 digest 锁步曾提供的那份"漂移可观测性"，只是不再
    // fail-closed。
    if (lastLoggedObservationKeyByRunnerId.get(runnerId) !== observationKey) {
      console.warn(
        `[protocol] control-plane schema drift (revision compatible) runnerId=${runnerId} ` +
          `reportedDigest=${reported.digest ?? 'missing'} managerDigest=${MANAGER_CONTROL_PROTOCOL.digest}`,
      )
      lastLoggedObservationKeyByRunnerId.set(runnerId, observationKey)
    }
  } else {
    lastLoggedObservationKeyByRunnerId.delete(runnerId)
  }
}

/** manager 在所有 /v1 响应上回写自己的期望值；旧 runner 忽略这些 headers，不改变旧 JSON body。 */
export function managerProtocolHeaders(): Record<string, string> {
  return {
    [MANAGER_PROTOCOL_DIGEST_HEADER]: MANAGER_CONTROL_PROTOCOL.digest,
    [MANAGER_PROTOCOL_REVISION_HEADER]: String(MANAGER_CONTROL_PROTOCOL.revision),
    [MANAGER_PROTOCOL_MIN_PEER_REVISION_HEADER]: String(MANAGER_CONTROL_PROTOCOL.minPeerRevision),
    [MANAGER_TUNNEL_WIRE_VERSION_HEADER]: String(TUNNEL_WIRE_VERSION),
  }
}

/**
 * #74：compatible 的判据是 revision 双向区间（`revision >= 对方 minPeerRevision`），不再要求
 * digest 相等——digest 锁步已降级为「构建/生成物漂移诊断」证据，不参与兼容判定（见下方
 * observeRunnerProtocol 里的 drift WARN）。revision/min-peer 是语义演进时明确抬升的人工声明：
 * 破坏性 wire 变化必须 bump revision，兼容性变化不 bump。注意：这条判据要真正安全，依赖
 * deny_unknown_fields 放宽（#84）——否则「兼容变化」仍会被旧 runner 因严格 DTO 拒绝。
 */
export function runnerProtocolStatus(reported: ReportedRunnerProtocol): RunnerProtocolStatus {
  if (reported.revision === null || reported.minPeerRevision === null) return 'unknown'
  const baselineCompatible =
    reported.revision >= MANAGER_CONTROL_PROTOCOL.minPeerRevision &&
    MANAGER_CONTROL_PROTOCOL.revision >= reported.minPeerRevision
  return baselineCompatible ? 'compatible' : 'incompatible'
}
