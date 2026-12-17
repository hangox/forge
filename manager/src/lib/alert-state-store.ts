// manager/src/lib/alert-state-store.ts
//
// Runner 告警状态持久化封装（docs/design/46 §5.1 runner_alert_states）。
// 维护每台 runner × 每类告警键的 ok / pending / firing 三态、防抖计时、冷却计时、
// 抑制计数与活跃告警列表投影。

import { and, desc, eq, inArray, isNull } from 'drizzle-orm'
import type { Db } from '../db/client.ts'
import { runnerAlertStates, runners } from '../db/schema.ts'

export type AlertStateStatus = 'ok' | 'pending' | 'firing'

export type RunnerAlertStateRow = typeof runnerAlertStates.$inferSelect

export interface UpsertAlertStateInput {
  runnerId: string
  alertKey: string
  status: AlertStateStatus
  pendingSince?: number | null
  firedAt?: number | null
  resolvedAt?: number | null
  cooldownUntil?: number | null
  suppressedCount?: number
  fingerprint?: string | null
  lastPayloadJson?: string | null
  updatedAt: number
}

export interface ActiveAlertRecord {
  runnerId: string
  runnerName: string
  runnerHostname: string
  executorKind: 'docker' | 'native'
  runnerTags: string[]
  alertKey: string
  firedAt: number
  summary: string
  severity: 'info' | 'warning' | 'critical'
  eventType: string
  details: Record<string, unknown>
}

export class AlertStateStore {
  private readonly db: Db

  constructor(db: Db) {
    this.db = db
  }

  getState(runnerId: string, alertKey: string): RunnerAlertStateRow | undefined {
    return this.db
      .select()
      .from(runnerAlertStates)
      .where(and(eq(runnerAlertStates.runnerId, runnerId), eq(runnerAlertStates.alertKey, alertKey)))
      .get()
  }

  /** 批量加载全量告警状态并按 runnerId -> alertKey 分组，消除 tick() 对每台 runner 的多次点查。 */
  getAllStatesByRunner(): Map<string, Map<string, RunnerAlertStateRow>> {
    const rows = this.db.select().from(runnerAlertStates).all()
    const map = new Map<string, Map<string, RunnerAlertStateRow>>()
    for (const row of rows) {
      let byKey = map.get(row.runnerId)
      if (!byKey) {
        byKey = new Map()
        map.set(row.runnerId, byKey)
      }
      byKey.set(row.alertKey, row)
    }
    return map
  }

  listByAlertKeyAndStatus(alertKey: string, status: AlertStateStatus): RunnerAlertStateRow[] {
    return this.db
      .select()
      .from(runnerAlertStates)
      .where(and(eq(runnerAlertStates.alertKey, alertKey), eq(runnerAlertStates.status, status)))
      .all()
  }

  upsertState(input: UpsertAlertStateInput): void {
    this.db
      .insert(runnerAlertStates)
      .values({
        runnerId: input.runnerId,
        alertKey: input.alertKey,
        status: input.status,
        pendingSince: input.pendingSince ?? null,
        firedAt: input.firedAt ?? null,
        resolvedAt: input.resolvedAt ?? null,
        cooldownUntil: input.cooldownUntil ?? null,
        suppressedCount: input.suppressedCount ?? 0,
        fingerprint: input.fingerprint ?? null,
        lastPayloadJson: input.lastPayloadJson ?? null,
        updatedAt: input.updatedAt,
      })
      .onConflictDoUpdate({
        target: [runnerAlertStates.runnerId, runnerAlertStates.alertKey],
        set: {
          status: input.status,
          pendingSince: input.pendingSince ?? null,
          firedAt: input.firedAt ?? null,
          resolvedAt: input.resolvedAt ?? null,
          cooldownUntil: input.cooldownUntil ?? null,
          suppressedCount: input.suppressedCount ?? 0,
          fingerprint: input.fingerprint ?? null,
          lastPayloadJson: input.lastPayloadJson ?? null,
          updatedAt: input.updatedAt,
        },
      })
      .run()
  }

  /** 管理员禁用或退役 runner 时立即清零所有 pending/firing 状态，不发恢复通知。 */
  clearAllActiveForRunner(runnerId: string, timestamp: number): number {
    return this.db
      .update(runnerAlertStates)
      .set({
        status: 'ok',
        pendingSince: null,
        resolvedAt: timestamp,
        suppressedCount: 0,
        fingerprint: null,
        updatedAt: timestamp,
      })
      .where(and(eq(runnerAlertStates.runnerId, runnerId), inArray(runnerAlertStates.status, ['pending', 'firing'])))
      .run().changes
  }

  /** 查询当前所有处于 firing 状态的活跃告警（仅返回 active 且未退役 runner）。 */
  listActiveFiringAlerts(): ActiveAlertRecord[] {
    const rows = this.db
      .select({
        runnerId: runnerAlertStates.runnerId,
        alertKey: runnerAlertStates.alertKey,
        firedAt: runnerAlertStates.firedAt,
        updatedAt: runnerAlertStates.updatedAt,
        lastPayloadJson: runnerAlertStates.lastPayloadJson,
        runnerName: runners.name,
        runnerHostname: runners.hostname,
        executorKind: runners.executorKind,
        runnerTags: runners.tags,
      })
      .from(runnerAlertStates)
      .innerJoin(runners, eq(runnerAlertStates.runnerId, runners.id))
      .where(and(eq(runnerAlertStates.status, 'firing'), eq(runners.state, 'active'), isNull(runners.retiredAt)))
      .orderBy(desc(runnerAlertStates.firedAt))
      .all()

    return rows.map((row) => {
      let parsed: { summary?: string; severity?: 'info' | 'warning' | 'critical'; event?: string; details?: Record<string, unknown> } = {}
      if (row.lastPayloadJson) {
        try {
          parsed = JSON.parse(row.lastPayloadJson) as typeof parsed
        } catch {
          parsed = {}
        }
      }
      return {
        runnerId: row.runnerId,
        runnerName: row.runnerName,
        runnerHostname: row.runnerHostname,
        executorKind: row.executorKind,
        runnerTags: row.runnerTags,
        alertKey: row.alertKey,
        firedAt: row.firedAt ?? row.updatedAt,
        summary: parsed.summary ?? `${row.runnerName}: ${row.alertKey}`,
        severity: parsed.severity ?? 'warning',
        eventType: parsed.event ?? `runner.${row.alertKey}`,
        details: parsed.details ?? {},
      }
    })
  }
}
