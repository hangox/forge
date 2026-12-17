// manager/src/lib/network-endpoints.ts
//
// D 档 T07：Endpoint 绑定的事务与查询（13-02 §4.4/§6.2）。唯一性真相源在 networkEndpoints 表
// （endpointId 主键 = 全局唯一，(entityKind, entityId) 唯一 = 一个实体仅一个 active Endpoint），
// runners.irohEndpointId 是「页面与热查询投影」——绑定/撤销必须在同一个 `BEGIN IMMEDIATE`
// 事务里维护两处，不能只写 registry 不写投影（或反过来）。

import { and, eq, isNull } from 'drizzle-orm'
import { randomBytes } from 'node:crypto'
import { networkChallenges, networkEndpoints, runners } from '../db/schema.ts'
import type { Db } from '../db/client.ts'
import type { EndpointDescriptor } from '../../schema/network.ts'
import { HEARTBEAT_OFFLINE_MS } from '../core/model/reducer.ts'
import { ApiError } from './errors.ts'
import { buildEndpointBindingMessage, verifyEndpointProof } from './endpoint-proof.ts'
import { newNetworkChallengeId } from './id.ts'
import { MANAGER_CONTROL_PROTOCOL, runnerCapabilityStatus, runnerProtocolStatus } from './protocol.ts'
import { expandRelayAliases } from './relay-list.ts'
import { now } from './time.ts'

// challenge 有效期：客户端拿到 challenge 后要在过期前完成签名+绑定。13-02 §3.1 没有单列
// challenge TTL 配置项（只有 capability/endpoint address TTL），这里用固定 5 分钟。
export const NETWORK_CHALLENGE_TTL_MS = 5 * 60 * 1000

type EntityKind = 'runner' // M1（docs/design/16 §三）：machine 分支已删，只留 runner

export interface NetworkChallengeResponse {
  challengeId: string
  nonce: string
  expiresAt: number
}

/** 生成一个 endpoint 绑定 challenge。nonce 固定 32 字节（13-01 §4.3），DB 存 hex、响应给 base64url。 */
export function createChallenge(db: Db, entityKind: EntityKind, entityId: string): NetworkChallengeResponse {
  const challengeId = newNetworkChallengeId()
  const nonce = randomBytes(32)
  const expiresAt = now() + NETWORK_CHALLENGE_TTL_MS
  db.insert(networkChallenges)
    .values({
      id: challengeId,
      entityKind,
      entityId,
      nonce: nonce.toString('hex'),
      expiresAt,
      createdAt: now(),
    })
    .run()
  return { challengeId, nonce: nonce.toString('base64url'), expiresAt }
}

function activeEndpointForRunner(db: Db, runnerId: string): string | null {
  const row = db
    .select({ endpointId: networkEndpoints.endpointId })
    .from(networkEndpoints)
    .where(
      and(
        eq(networkEndpoints.kind, 'runner'),
        eq(networkEndpoints.runnerId, runnerId!),
        isNull(networkEndpoints.revokedAt),
      ),
    )
    .get()
  return row?.endpointId ?? null
}

/**
 * 取一个「新鲜可用的」runner Endpoint descriptor（13-02 §4.4）。拒绝：
 * - 未绑定 / revoked / descriptor null → ENDPOINT_NOT_BOUND；
 * - 地址过期（t - updatedAt > ttlMs）→ RUNNER_ENDPOINT_STALE（503 retryable，等重报地址）；
 * - runner 没声明 iroh-data-v1 → RUNNER_CAPABILITY_UNAVAILABLE；
 * - capability digest 与 Manager 当前 optional digest 不符 → RUNNER_CAPABILITY_INCOMPATIBLE。
 * 通过则返回 runner 上报的 irohEndpointAddr（EndpointDescriptor）。
 */
export function requireFreshRunnerEndpoint(
  db: Db,
  runnerId: string,
  t: number,
  ttlMs: number,
): EndpointDescriptor {
  const row = db
    .select({
      endpointId: runners.irohEndpointId,
      endpointRevokedAt: runners.irohEndpointRevokedAt,
      endpointAddr: runners.irohEndpointAddr,
      endpointUpdatedAt: runners.irohEndpointUpdatedAt,
      capabilities: runners.runnerCapabilities,
      capabilityDigests: runners.capabilityDigests,
    })
    .from(runners)
    .where(eq(runners.id, runnerId))
    .get()

  if (!row || !row.endpointId || row.endpointRevokedAt !== null || !row.endpointAddr) {
    throw new ApiError('ENDPOINT_NOT_BOUND', 'runner Endpoint 未绑定或已撤销')
  }
  if (row.endpointUpdatedAt === null || t - row.endpointUpdatedAt > ttlMs) {
    throw new ApiError('RUNNER_ENDPOINT_STALE', 'runner Endpoint 地址已过期')
  }
  // capability 观测（T05）：没声明 iroh-data-v1 或 digest 不符，都不能签 capability。
  const reported = { names: row.capabilities ?? [], digests: row.capabilityDigests ?? {} }
  if (!reported.names.includes('iroh-data-v1')) {
    throw new ApiError('RUNNER_CAPABILITY_UNAVAILABLE', 'runner 未声明 iroh-data-v1 能力')
  }
  if (runnerCapabilityStatus(reported, 'iroh-data-v1') !== 'compatible') {
    throw new ApiError('RUNNER_CAPABILITY_INCOMPATIBLE', 'runner iroh-data-v1 digest 与 Manager 不符')
  }
  // 别名分组展开（docs/manager/08 方案①c）：只在这里、响应给 client 的这一刻展开，DB 里
  // runners.irohEndpointAddr 存的仍是 runner 自己上报的原始 relayUrls（下面必须新建对象，
  // 不能原地 mutate row.endpointAddr——那是从 drizzle 读出来的同一份引用，改了它就等于
  // 悄悄把展开结果污染回"数据库里的原始事实"这个概念里，其它读它的地方全部躺枪）。
  return { ...row.endpointAddr, relayUrls: expandRelayAliases(db, row.endpointAddr.relayUrls, runnerId) }
}


/**
 * 取「任一台 online + control 协议 compatible」的 runner id——workspace capability 的**全新 project
 * 兜底**。没有 workspace 记录时（首次同步），退化成任一台可用的 runner，而不是 NO_RUNNER 卡死
 * 纯 Iroh 新 workspace 的首次同步（client 拿不到 capability → 无法 sync → 永远没有 workspace 记录的死循环）。
 * 返回 null 表示没有可用 runner（调用方继续抛 NO_RUNNER）。
 *
 * 这里只做「online + control 协议 compatible」两层过滤；数据面就绪（fresh endpoint + iroh-data-v1）
 * 由调用方紧接着的 `requireFreshRunnerEndpoint` 校验——那层会给出更具体的错误码（STALE /
 * UNAVAILABLE / INCOMPATIBLE），不该在这里重复判定。
 */
export function pickAnyOnlineCompatibleRunnerId(db: Db, t: number): string | null {
  const candidate = db
    .select()
    .from(runners)
    .all()
    .filter(
      (r) => r.state === 'active' && r.lastHeartbeatAt !== null && t - r.lastHeartbeatAt <= HEARTBEAT_OFFLINE_MS,
    )
    .filter(
      (r) =>
        runnerProtocolStatus({
          digest: r.controlProtocolDigest,
          revision: r.controlProtocolRevision,
          minPeerRevision: r.controlProtocolMinPeerRevision,
        }) === 'compatible',
    )
    // 稳定排序：最近心跳优先（同一时刻按 id 兜底），避免「任一台」在不同请求间跳变。
    .sort((a, b) => (b.lastHeartbeatAt ?? 0) - (a.lastHeartbeatAt ?? 0) || a.id.localeCompare(b.id))[0]
  return candidate?.id ?? null
}

/**
 * 判断某个 runner 是否「online + control 协议 compatible」——与 `pickAnyOnlineCompatibleRunnerId`
 * 的过滤口径**逐条一致**（`state=active` + 心跳在 `HEARTBEAT_OFFLINE_MS` 内 + revision 双向区间
 * compatible），只是针对单个 runner。workspace capability 的 ws 亲和分支用它过滤「disabled/离线但
 * endpoint 仍新鲜」的 runner（WRONG_RUNNER 的触发路径之一），跟兜底分支的严格程度对齐。
 */
export function isRunnerOnlineCompatible(db: Db, runnerId: string, t: number): boolean {
  const runner = db.select().from(runners).where(eq(runners.id, runnerId)).get()
  if (!runner) return false
  if (runner.state !== 'active' || runner.lastHeartbeatAt === null || t - runner.lastHeartbeatAt > HEARTBEAT_OFFLINE_MS) {
    return false
  }
  return (
    runnerProtocolStatus({
      digest: runner.controlProtocolDigest,
      revision: runner.controlProtocolRevision,
      minPeerRevision: runner.controlProtocolMinPeerRevision,
    }) === 'compatible'
  )
}

export interface BindEndpointInput {
  kind: EntityKind // 'machine' | 'runner'
  runnerId: string | null // runner 必填；machine 为 null
  label: string | null // hostname，仅展示
  endpointId: string
  challengeId: string
  signatureB64: string
  replace: boolean
}

export interface BindEndpointResult {
  endpointId: string
  boundAt: number
}

/**
 * 绑定一个 Endpoint。整个流程（challenge 校验 → proof → 唯一绑定 → 旧 Endpoint 撤销 →
 * projection → consume）在一个 `BEGIN IMMEDIATE` 事务里（13-02 §6.2 明确要求）。
 *
 * 三层分离后（定稿 15 决策 A）：machine 的 Endpoint 无任何实体归属（一台机器一行、可做任意多
 * project）；runner 与 Endpoint 是真 1:1。所以「轮换需确认」「replace 删旧行」只对 runner 生效，
 * machine 不存在「实体已有别的 Endpoint」这回事。
 */
export function bindEndpoint(db: Db, input: BindEndpointInput): BindEndpointResult {
  return db.transaction(
    (tx) => {
      const { kind, runnerId, label, endpointId, challengeId, signatureB64, replace } = input

      // machine 的 challenge entityId = endpointId（机器自己的公钥）；runner 的 = runnerId。
      const entityId = runnerId! // M1：machine 分支已删，entityId 恒为 runnerId

      // 1. 查 challenge：kind/entityId 一致、未消费、未过期。
      const challenge = tx
        .select()
        .from(networkChallenges)
        .where(eq(networkChallenges.id, challengeId))
        .get()
      // 这三个码是"凭证已死"类（schema/errors.ts ERROR_RETRYABLE 的同组注释）：重发同一
      // 个绑定请求永远不会成功，正确下一步是**重新申请一个 challenge**——错误消息必须把
      // 下一步说出来，不能让用户以为是自己的用法错了或"稍后再试就好"。
      if (!challenge) throw new ApiError('CHALLENGE_NOT_FOUND', 'challenge 不存在——重新申请一个再试')
      if (challenge.entityKind !== kind || challenge.entityId !== entityId) {
        throw new ApiError('ENDPOINT_PROOF_INVALID', 'challenge 实体不匹配')
      }
      if (challenge.consumedAt !== null) throw new ApiError('CHALLENGE_CONSUMED', 'challenge 已被消费——重新申请一个再试')
      if (challenge.expiresAt < now()) throw new ApiError('CHALLENGE_EXPIRED', 'challenge 已过期——重新申请一个再试')

      // 2~4. decode nonce → 构造固定消息 → 验签（消息字节与 Rust endpoint_binding_message 逐字节一致）。
      const nonce = Buffer.from(challenge.nonce, 'hex')
      if (nonce.length !== 32) throw new ApiError('ENDPOINT_PROOF_INVALID', 'challenge nonce 长度非法')
      const message = buildEndpointBindingMessage({ entityKind: kind, entityId, challengeId, nonce })
      if (!verifyEndpointProof(endpointId, message, signatureB64)) {
        throw new ApiError('ENDPOINT_PROOF_INVALID', 'endpoint proof 验签失败')
      }

      // 5. 查 endpoint registry：endpointId 主键全局唯一（同一 endpoint 不能绑两个实体）。
      const existing = tx
        .select()
        .from(networkEndpoints)
        .where(eq(networkEndpoints.endpointId, endpointId))
        .get()
      if (existing) {
        if (existing.kind === kind && existing.runnerId === runnerId) {
          // 幂等——但 label 要刷新，不能"已存在就原样返回"。
          //
          // 【为什么这条是必要的，不是顺手优化】label 是机器的 hostname（纯展示）。原来这个
          // 分支**只 return、不 update**，于是：① 机器改名后管理页永远显示旧名字；② 更现实
          // 的是 2026-08-26 撞到的场景——client 侧一直没往上传 label（那边硬编码了 None，
          // 已一并修），历史三行 label 全是 NULL，**即使把 client 修好，这些机器重新绑定也
          // 不会回填**，因为绑定走的正是这个幂等分支。修了 client 却看不到效果，比没修更
          // 让人困惑。
          //
          // ⚠️ 条件是 `label !== null`，不是 `label !== undefined`：路由层已经把缺省的 label
          // 归一成了 `null`（`routes/device-network.ts` 的 `body.label ?? null`），到这里
          // **拿不到"没带"和"显式传 null"的区别**。所以判空必须用 null——用 undefined 判会
          // 让一个没带 label 的绑定请求（老版本 client）把已经登记好的机器名抹成 NULL，
          // 那正是这段代码想避免的事。
          if (label !== null && label !== existing.label) {
            tx.update(networkEndpoints).set({ label }).where(eq(networkEndpoints.endpointId, endpointId)).run()
          }
          return { endpointId, boundAt: existing.boundAt }
        }
        throw new ApiError('ENDPOINT_ALREADY_BOUND', 'endpointId 已绑定到其它实体')
      }

      // 6. 轮换需确认——只对 runner（machine 的 Endpoint 是其自身私钥，不存在「实体已有别的 Endpoint」）。
      let currentEndpointId: string | null = null
      if (kind === 'runner') {
        const currentRow = tx
          .select({ endpointId: networkEndpoints.endpointId })
          .from(networkEndpoints)
          .where(
            and(
              eq(networkEndpoints.kind, 'runner'),
              eq(networkEndpoints.runnerId, runnerId!),
              isNull(networkEndpoints.revokedAt),
            ),
          )
          .get()
        currentEndpointId = currentRow?.endpointId ?? null
        if (currentEndpointId !== null && currentEndpointId !== endpointId && !replace) {
          throw new ApiError('ENDPOINT_ROTATION_REQUIRES_CONFIRMATION', 'runner 已有 Endpoint，轮换需 replace=true')
        }
      }

      const boundAt = now()

      // 7. replace 删旧行——只对 runner（machine 无旧行可删）。
      if (kind === 'runner' && currentEndpointId !== null && currentEndpointId !== endpointId) {
        tx.delete(networkEndpoints)
          .where(and(eq(networkEndpoints.kind, 'runner'), eq(networkEndpoints.runnerId, runnerId!)))
          .run()
      }

      // 8. insert 新 registry + projection（runner 才需要投影，machine 无投影）。
      tx.insert(networkEndpoints)
        .values({ endpointId, kind, runnerId, label, boundAt })
        .run()
      setProjection(tx, kind, runnerId, endpointId, boundAt)

      // 9. challenge consumed。
      tx.update(networkChallenges).set({ consumedAt: boundAt }).where(eq(networkChallenges.id, challengeId)).run()

      // 10. 返回。
      return { endpointId, boundAt }
    },
    { behavior: 'immediate' },
  )
}

// ─── projection 维护（runners.irohEndpointId）───
// machine 无投影（Endpoint 是机器自身身份，不挂在任何实体上）；只有 runner 需要把 Endpoint 投影到
// runners 表，供 manager 把 runner 地址塞进 capability。

type Tx = Parameters<Parameters<Db['transaction']>[0]>[0]

function setProjection(
  tx: Tx,
  kind: EntityKind,
  runnerId: string | null,
  endpointId: string,
  boundAt: number,
): void {
  if (kind === 'runner' && runnerId) {
    tx.update(runners)
      .set({ irohEndpointId: endpointId, irohEndpointBoundAt: boundAt, irohEndpointRevokedAt: null })
      .where(eq(runners.id, runnerId))
      .run()
  }
}


    // 与绑定的setProjection同归此模块维护；调用方必须传入自己的事务，不能只撤销registry。
    export function revokeRunnerEndpoints(tx: Tx, runnerId: string, timestamp: number): void {
      const runner = tx.select({ endpointId: runners.irohEndpointId, revokedAt: runners.irohEndpointRevokedAt })
        .from(runners).where(eq(runners.id, runnerId)).get()
      const endpoints = tx.select().from(networkEndpoints)
        .where(and(eq(networkEndpoints.kind, 'runner'), eq(networkEndpoints.runnerId, runnerId))).all()
      for (const endpoint of endpoints) {
        if (endpoint.revokedAt === null) {
          tx.update(networkEndpoints).set({ revokedAt: timestamp })
            .where(eq(networkEndpoints.endpointId, endpoint.endpointId)).run()
        }
      }
      if (runner?.endpointId && runner.revokedAt === null) {
        // registry已先撤销时沿用它的首次时间；投影缺失registry时也必须明确失效。
        const revokedAt = endpoints.find(endpoint => endpoint.endpointId === runner.endpointId)?.revokedAt ?? timestamp
        tx.update(runners).set({ irohEndpointRevokedAt: revokedAt })
          .where(eq(runners.id, runnerId)).run()
      }
    }
