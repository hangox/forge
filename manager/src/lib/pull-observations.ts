// manager/src/lib/pull-observations.ts —— 产物拉取观测（docs/design/20 §4/§6）的落库与查询。
//
// 【先讲意图】client 把每次 pull 的 session + items 报给 manager，manager 要做三件 client 做
// 不了的事，都在这一个模块里：
//   1. **canonical 校验**：item 的 name/sha/size 由 manager 从 job 的 canonical
//      artifactsResult 派生（§4.1），不信客户端重复自报——请求伪造产物元数据会被拒绝且不落
//      脏行（§9.1）。
//   2. **幂等**：outbox 会重放同一份 JSON，同一个 pullId 重放必须幂等 200；同一个 pullId
//      但内容不同是 client 把 id 重用于不同观测（bug 或伪造），409 OBSERVATION_CONFLICT
//      （§4.4）。
//   3. **session + items 同一事务落库**，避免页面看到互相矛盾的汇总（§4.1）。
//
// 查询走 append-only 表按 receivedAt 倒序分页，不碰 job 生命周期行（§4.3）。

import { and, asc, desc, eq, inArray, or, sql } from 'drizzle-orm'
import type { ArtifactPullItem, ArtifactPullItemView, ArtifactPullSession, ArtifactPullSessionView } from '../../schema/api.ts'
import type { ArtifactResultItem } from '../../schema/entities.ts'
import type { Db } from '../db/client.ts'
import { artifactPullObservations as obsTable, artifactPullSessions as sessionsTable, jobs as jobsTable } from '../db/schema.ts'
import { ApiError } from './errors.ts'
import { now } from './time.ts'

/** POST /v1/builds/:jobId/artifact-pull-observations 的输入：session + items（zod 已校验
 * 计数自洽：attempted = succeeded + failed，items.length = attempted）。 */
export interface PullObservationInput {
  session: ArtifactPullSession
  items: ArtifactPullItem[]
}

/** 幂等重放 / 冲突判定后的结果。 */
export interface PullObservationResult {
  pullId: string
  /** 本次调用新接受（落库）的 item 数；幂等重放时为 0。 */
  receivedCount: number
}

/**
 * 把一条 session + 它的 items 落库。job 归属由调用方（route）先做 projectAuth 校验，
 * 这里只负责 canonical 校验 + 幂等 + 事务落库。jobId/projectId 双校验仍然做一遍（防御性：
 * 不把归属校验这个安全边界完全押在调用方记得做上）。
 */
export function recordPullObservation(db: Db, jobId: string, projectId: string, input: PullObservationInput): PullObservationResult {
  const { session, items } = input
  const t = now()

  return db.transaction((tx) => {
    // ── canonical 校验：每个 item 的 artifactIndex 必须在 job 的 artifactsResult 里，派生
    //    name/sha/size。artifactsResult 是 runner POST /v1/jobs/:id/result 时实际报的内容
    //    （index/name/relativePath/size/sha256），是 manager 手里唯一权威的产物清单。
    const job = tx.select().from(jobsTable).where(eq(jobsTable.id, jobId)).get()
    if (!job || job.projectId !== projectId) throw new ApiError('JOB_NOT_FOUND', `job 不存在或不属于当前 project: ${jobId}`)

    const canonical = (job.artifactsResult ?? []) as ArtifactResultItem[]
    const canonicalByIndex = new Map(canonical.map((a) => [a.index, a]))
    const derivedItems = items.map((item) => {
      const canonicalItem = canonicalByIndex.get(item.artifactIndex)
      if (!canonicalItem) {
        // 伪造 artifact metadata（§9.1「新行由客户端声明产物大小」）：index 不在 canonical
        // 清单里。INVALID_BODY 而不是 NOT_FOUND——请求体结构合法，是内容与权威状态矛盾。
        throw new ApiError('INVALID_BODY', `artifactIndex ${item.artifactIndex} 不在 job 的 canonical artifactsResult 里`)
      }
      return {
        ...item,
        artifactName: canonicalItem.name,
        artifactSha256: canonicalItem.sha256,
        originalBytes: canonicalItem.size,
      }
    })

    // 幂等 / 冲突：同一 pullId 已存在时，逐字段比 client 自报字段。重放同一份 JSON → 200 幂等；
    // 内容不同 → 409。
    const existing = tx.select().from(sessionsTable).where(eq(sessionsTable.pullId, session.pullId)).get()
    if (existing) {
      if (sessionMatchesExisting(session, existing) && itemsMatchExisting(tx, session.pullId, items)) {
        return { pullId: session.pullId, receivedCount: 0 }
      }
      throw new ApiError('OBSERVATION_CONFLICT', `pullId ${session.pullId} 已存在且内容不一致——同一个 id 只能对应同一份观测`)
    }

    tx.insert(sessionsTable)
      .values({
        pullId: session.pullId,
        clientInvocationId: session.clientInvocationId,
        jobId,
        projectId,
        trigger: session.trigger,
        status: session.status,
        expectedCount: session.expectedCount,
        attemptedCount: session.attemptedCount,
        succeededCount: session.succeededCount,
        failedCount: session.failedCount,
        unattemptedCount: session.unattemptedCount,
        durationMs: session.durationMs,
        transportSetupMs: session.transportSetupMs,
        // networkPath 统一 `?? null` 归一化落库：旧 client 缺字段（undefined）与显式 null
        // 都落成 NULL，不把「缺字段」和「显式 null」在 DB 里写成两个值（§6.4）。
        networkPath: session.networkPath ?? null,
        failureStage: session.failureStage,
        failureCode: session.failureCode,
        lostObservationCount: session.lostObservationCount,
        clientStartedAt: session.clientStartedAt,
        receivedAt: t,
        clientEndpointId: session.clientEndpointId,
        hostname: session.hostname,
        clientVersion: session.clientVersion,
      })
      .run()

    if (derivedItems.length > 0) {
      tx.insert(obsTable)
        .values(
          derivedItems.map((item) => ({
            id: item.id,
            pullId: session.pullId,
            artifactIndex: item.artifactIndex,
            artifactName: item.artifactName,
            artifactSha256: item.artifactSha256,
            originalBytes: item.originalBytes,
            ordinal: item.ordinal,
            mode: item.mode,
            outcome: item.outcome,
            transferredBytes: item.transferredBytes,
            durationMs: item.durationMs,
            fallbackReason: item.fallbackReason,
            failureStage: item.failureStage,
            failureCode: item.failureCode,
            entriesChanged: item.entriesChanged,
            entriesTotal: item.entriesTotal,
          })),
        )
        .run()
    }

    return { pullId: session.pullId, receivedCount: derivedItems.length }
  })
}

/** session 的自报字段逐一对上（不含 manager 派生的 receivedAt）。 */
function sessionMatchesExisting(session: ArtifactPullSession, existing: typeof sessionsTable.$inferSelect): boolean {
  return (
    existing.clientInvocationId === session.clientInvocationId &&
    existing.trigger === session.trigger &&
    existing.status === session.status &&
    existing.expectedCount === session.expectedCount &&
    existing.attemptedCount === session.attemptedCount &&
    existing.succeededCount === session.succeededCount &&
    existing.failedCount === session.failedCount &&
    existing.unattemptedCount === session.unattemptedCount &&
    existing.durationMs === session.durationMs &&
    existing.transportSetupMs === session.transportSetupMs &&
    // networkPath 是 JSON 对象，`===` 永远 false——按 `?? null` 归一化后做规范 JSON 比较。
    // outbox 重放的是 finalizer 冻结的同一份 JSON，字段顺序稳定，stringify 后逐字节一致。
    normalizeNetworkPath(existing.networkPath) === normalizeNetworkPath(session.networkPath) &&
    existing.failureStage === session.failureStage &&
    existing.failureCode === session.failureCode &&
    existing.lostObservationCount === session.lostObservationCount &&
    existing.clientStartedAt === session.clientStartedAt &&
    existing.clientEndpointId === session.clientEndpointId &&
    existing.hostname === session.hostname &&
    existing.clientVersion === session.clientVersion
  )
}

/** networkPath 归一化：undefined / null 都归到 null；非空对象 stringify 后比较。这是幂等
 * 判定（不是查询），只要求「同一份 JSON 重放逐字节一致」，不要求跨实现规范化。 */
function normalizeNetworkPath(value: unknown): string {
  return value == null ? 'null' : JSON.stringify(value)
}

/** items 逐条对 client 自报字段。ordinal 是 pull 内的稳定顺序，按它配对；数量不同或任何
 * 一条自报字段不同都算冲突。 */
function itemsMatchExisting(tx: Parameters<Parameters<Db['transaction']>[0]>[0], pullId: string, items: ArtifactPullItem[]): boolean {
  const existingItems = tx.select().from(obsTable).where(eq(obsTable.pullId, pullId)).orderBy(asc(obsTable.ordinal)).all()
  if (existingItems.length !== items.length) return false
  for (let i = 0; i < items.length; i++) {
    // 长度相等已在上面判过，这里索引必在界内；noUncheckedIndexedAccess 下用 ! 显式断言。
    const existing = existingItems[i]!
    const item = items[i]!
    if (
      existing.id !== item.id ||
      existing.artifactIndex !== item.artifactIndex ||
      existing.ordinal !== item.ordinal ||
      existing.mode !== item.mode ||
      existing.outcome !== item.outcome ||
      existing.transferredBytes !== item.transferredBytes ||
      existing.durationMs !== item.durationMs ||
      existing.fallbackReason !== item.fallbackReason ||
      existing.failureStage !== item.failureStage ||
      existing.failureCode !== item.failureCode ||
      existing.entriesChanged !== item.entriesChanged ||
      existing.entriesTotal !== item.entriesTotal
    ) {
      return false
    }
  }
  return true
}

/** GET /api/jobs/:jobId/artifact-pulls 的分页游标——opaque 字符串，编码 (receivedAt, pullId)
 * 对。receivedAt 是整数毫秒，outbox 批量重放会让多条 session 共享同一个 receivedAt，所以
 * 必须带 pullId 做二级排序，否则同毫秒的多条会互相跳过。 */
interface PullCursor {
  receivedAt: number
  pullId: string
}

function encodeCursor(c: PullCursor): string {
  return Buffer.from(`${c.receivedAt}:${c.pullId}`).toString('base64url')
}

function decodeCursor(raw: string | undefined): PullCursor | null {
  if (!raw) return null
  try {
    const decoded = Buffer.from(raw, 'base64url').toString('utf8')
    const sep = decoded.indexOf(':')
    if (sep <= 0) return null
    return { receivedAt: Number(decoded.slice(0, sep)), pullId: decoded.slice(sep + 1) }
  } catch {
    return null
  }
}

/**
 * 按 receivedAt 倒序分页返回某个 job 的 pull session 视图（含 items）。nextCursor 为 null
 * 表示没有更多。游标比较用 (receivedAt, pullId) 复合键：receivedAt 更小，或 receivedAt 相等
 * 但 pullId 字典序更小——配合 ORDER BY receivedAt DESC, pullId DESC 稳定遍历不重不漏。
 */
export function listPullObservations(db: Db, jobId: string, cursor: string | undefined, pageSize: number): { items: ArtifactPullSessionView[]; nextCursor: string | null } {
  const parsed = decodeCursor(cursor)

  const rows = db
    .select()
    .from(sessionsTable)
    .where(
      parsed
        ? and(
            eq(sessionsTable.jobId, jobId),
            or(
              sql`${sessionsTable.receivedAt} < ${parsed.receivedAt}`,
              and(sql`${sessionsTable.receivedAt} = ${parsed.receivedAt}`, sql`${sessionsTable.pullId} < ${parsed.pullId}`),
            ),
          )
        : eq(sessionsTable.jobId, jobId),
    )
    .orderBy(desc(sessionsTable.receivedAt), desc(sessionsTable.pullId))
    .limit(pageSize + 1)
    .all()

  const hasMore = rows.length > pageSize
  const page = hasMore ? rows.slice(0, pageSize) : rows

  const allItems = page.length > 0
    ? db
        .select()
        .from(obsTable)
        .where(inArray(obsTable.pullId, page.map((s) => s.pullId)))
        .orderBy(asc(obsTable.ordinal))
        .all()
    : []

  const itemsByPull = new Map<string, ArtifactPullItemView[]>()
  for (const item of allItems) {
    const list = itemsByPull.get(item.pullId) ?? []
    list.push(item)
    itemsByPull.set(item.pullId, list)
  }

  const views: ArtifactPullSessionView[] = page.map((s) => ({
    pullId: s.pullId,
    jobId: s.jobId,
    projectId: s.projectId,
    clientInvocationId: s.clientInvocationId,
    trigger: s.trigger,
    status: s.status,
    expectedCount: s.expectedCount,
    attemptedCount: s.attemptedCount,
    succeededCount: s.succeededCount,
    failedCount: s.failedCount,
    unattemptedCount: s.unattemptedCount,
    durationMs: s.durationMs,
    transportSetupMs: s.transportSetupMs,
    networkPath: s.networkPath ?? null,
    failureStage: s.failureStage,
    failureCode: s.failureCode,
    lostObservationCount: s.lostObservationCount,
    clientStartedAt: s.clientStartedAt,
    receivedAt: s.receivedAt,
    clientEndpointId: s.clientEndpointId,
    hostname: s.hostname,
    clientVersion: s.clientVersion,
    items: itemsByPull.get(s.pullId) ?? [],
  }))

  const last = page[page.length - 1]
  const nextCursor = hasMore && last ? encodeCursor({ receivedAt: last.receivedAt, pullId: last.pullId }) : null
  return { items: views, nextCursor }
}
