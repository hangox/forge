// manager/src/lib/alert-watcher.ts
//
// Runner 告警评估中枢与后台巡检器（docs/design/46 §三、§四）：
//   - 每 15s 后台巡检心跳离线（runner.offline）与反向隧道持续断连（runner.tunnel_disconnected）；
//   - 提供非阻塞事件钩子（onHeartbeat / onNativeHeartbeat / onJobTerminal / onRunnerFault /
//     onNativeProtocolObserved / onTunnelConnected / onRunnerDisabledOrRetired）；
//   - 统一负责启动宽限期护栏、磁盘 observed 可信门与滞回恢复、协议不兼容边沿指纹去重、
//     Runner 侧故障冷却聚合，并将触发的告警异步交给 WebhookDispatcher 投递。

import { and, eq, isNull } from 'drizzle-orm'
import { neverStarted, RUNNER_SIDE_ERROR_CODES } from '../core/model/picker.ts'
import { HEARTBEAT_OFFLINE_MS } from '../core/model/reducer.ts'
import type { Job } from '../core/model/types.ts'
import type { Db } from '../db/client.ts'
import { alertSubscriptions, runners as runnersTable, webhookTargets } from '../db/schema.ts'
import type { AlertSettings } from './alert-settings.ts'
import { AlertStateStore } from './alert-state-store.ts'
import { DISK_EMERGENCY_PCT } from './constants.ts'
import type { DiskObservation } from './disk-observation.ts'
import { isRunnerInDeployGrace } from './runner-grace.ts'
import {
  isNativeProtocolCompatible,
  NATIVE_CONTROL_PROTOCOL,
  type ReportedNativeProtocol,
} from './native-protocol.ts'
import {
  MANAGER_CONTROL_PROTOCOL,
  runnerProtocolStatus,
  TUNNEL_WIRE_VERSION,
} from './protocol.ts'
import { now as systemNow } from './time.ts'
import type { TunnelRegistry } from './tunnel-registry.ts'
import type { WebhookDispatcher } from './webhook-dispatcher.ts'
import type { AlertEventType, AlertRunnerInfo, AlertSeverity } from './webhook-formatters.ts'

export const DEFAULT_ALERT_TICK_INTERVAL_MS = 15_000
export const DEFAULT_STARTUP_GRACE_MS = 60_000
export const DEFAULT_DISK_PENDING_MS = 30_000
export const DEFAULT_FAULT_COOLDOWN_SECONDS = 300

const ALERT_KEY_OFFLINE = 'offline'
const ALERT_KEY_DISK_CRITICAL = 'disk_critical'
const ALERT_KEY_TUNNEL_DISCONNECTED = 'tunnel_disconnected'
const ALERT_KEY_PROTOCOL_INCOMPATIBLE = 'protocol_incompatible'

const EXCLUDED_FAULT_ERROR_CODES = new Set<string>(['EXECUTION_TIMEOUT', 'IDLE_TIMEOUT', 'LEASE_EXPIRED'])

export interface AlertWatcherOptions {
  tickIntervalMs?: number
  startupGraceMs?: number
  diskPendingMs?: number
  now?: () => number
  /** 后台巡检附带的状态机兜底维护回调（推进失联 leased/syncing 过期租约与 uncertain 标记）。 */
  onTickMaintenance?: (t: number) => void
}

export interface OnHeartbeatInput {
  runnerId: string
  disk: DiskObservation
  reclaimTargetsCount: number
  timestamp: number
}

export interface OnRunnerFaultInput {
  runnerId: string
  faultKind: string
  jobId: string | null
  project: string | null
  error: string | null
  errorCode: string | null
  timestamp: number
}

export interface OnJobTerminalInput {
  job: Pick<Job, 'id' | 'project' | 'workspaceTag' | 'status' | 'error' | 'errorCode' | 'startedAt' | 'syncStats'>
  runnerId: string
  timestamp: number
}

function isDbOpen(db: Db): boolean {
  try {
    return db.$client.open
  } catch {
    return false
  }
}

type RunnerRow = typeof runnersTable.$inferSelect

function toRunnerInfo(runner: RunnerRow): AlertRunnerInfo {
  return {
    id: runner.id,
    name: runner.name,
    hostname: runner.hostname,
    executorKind: runner.executorKind,
    tags: runner.tags,
  }
}

export class AlertWatcher {
  private readonly db: Db
  private readonly alertSettings: AlertSettings
  private readonly tunnelRegistry: TunnelRegistry
  private readonly dispatcher: WebhookDispatcher
  private readonly managerStartedAt: number
  private readonly startupGraceMs: number
  private readonly diskPendingMs: number
  private readonly now: () => number
  private readonly onTickMaintenance?: (t: number) => void
  readonly stateStore: AlertStateStore

  private readonly timer: NodeJS.Timeout
  private closed = false

  constructor(
    db: Db,
    alertSettings: AlertSettings,
    tunnelRegistry: TunnelRegistry,
    dispatcher: WebhookDispatcher,
    managerStartedAt: number,
    options: AlertWatcherOptions = {},
  ) {
    this.db = db
    this.alertSettings = alertSettings
    this.tunnelRegistry = tunnelRegistry
    this.dispatcher = dispatcher
    this.managerStartedAt = managerStartedAt
    this.startupGraceMs = options.startupGraceMs ?? DEFAULT_STARTUP_GRACE_MS
    this.diskPendingMs = options.diskPendingMs ?? DEFAULT_DISK_PENDING_MS
    this.now = options.now ?? systemNow
    this.onTickMaintenance = options.onTickMaintenance
    this.stateStore = new AlertStateStore(db)

    const tickIntervalMs = options.tickIntervalMs ?? DEFAULT_ALERT_TICK_INTERVAL_MS
    this.timer = setInterval(() => {
      this.tick()
    }, tickIntervalMs)
    this.timer.unref()
  }

  close(): void {
    this.closed = true
    clearInterval(this.timer)
  }

  /** 15s 后台巡检：检查心跳离线与反向隧道持续断连（含启动宽限期护栏与离线抑制）。 */
  tick(t = this.now()): void {
    if (this.closed || !isDbOpen(this.db)) {
      this.close()
      return
    }

    this.onTickMaintenance?.(t)

    const inStartupGrace = t - this.managerStartedAt < this.startupGraceMs
    const offlineThresholdMs = this.alertSettings.offlineThresholdSeconds * 1000
    const tunnelThresholdMs = this.alertSettings.tunnelThresholdSeconds * 1000

    const activeRunners = this.db
      .select()
      .from(runnersTable)
      .where(and(eq(runnersTable.state, 'active'), isNull(runnersTable.retiredAt)))
      .all()

    const statesByRunner = this.stateStore.getAllStatesByRunner()

    for (const runner of activeRunners) {
      if (runner.lastHeartbeatAt === null) continue

      const runnerStates = statesByRunner.get(runner.id)
      const tunnelState = runnerStates?.get(ALERT_KEY_TUNNEL_DISCONNECTED)

      // 计划内部署维护或 Runner 优雅退出宽限期间：抑制心跳离线与隧道断连误报；
      // 窗口过期或新 epoch 心跳到来后会自动恢复正常巡检。
      if (isRunnerInDeployGrace(runner, t)) {
        if (tunnelState?.status === 'pending') {
          this.stateStore.upsertState({
            runnerId: runner.id,
            alertKey: ALERT_KEY_TUNNEL_DISCONNECTED,
            status: 'ok',
            pendingSince: null,
            firedAt: tunnelState.firedAt,
            resolvedAt: tunnelState.resolvedAt,
            updatedAt: t,
          })
        }
        continue
      }

      const silentMs = t - runner.lastHeartbeatAt
      let offlineState = runnerStates?.get(ALERT_KEY_OFFLINE)

      if (silentMs >= offlineThresholdMs) {
        if (!inStartupGrace && offlineState?.status !== 'firing') {
          const silentSeconds = Math.floor(silentMs / 1000)
          const maintenanceExpired = runner.maintenanceUntil !== null && t >= runner.maintenanceUntil
          const gracefulExpired =
            !maintenanceExpired && runner.gracefulShutdownUntil !== null && t >= runner.gracefulShutdownUntil
          const summary = maintenanceExpired
            ? `Runner ${runner.name} 部署维护窗口已超时仍离线（已失联 ${silentSeconds}s）`
            : gracefulExpired
              ? `Runner ${runner.name} 优雅退出后超时未恢复（已失联 ${silentSeconds}s）`
              : `Runner ${runner.name} 心跳超时离线（已失联 ${silentSeconds}s）`
          const details: Record<string, unknown> = {
            lastHeartbeatAt: runner.lastHeartbeatAt,
            silentSeconds,
            thresholdSeconds: this.alertSettings.offlineThresholdSeconds,
          }
          if (maintenanceExpired) {
            if (runner.maintenanceReason) details.maintenanceReason = runner.maintenanceReason
            details.maintenanceExpiredAt = runner.maintenanceUntil
          } else if (gracefulExpired) {
            details.gracefulShutdownExpiredAt = runner.gracefulShutdownUntil
          }
          this.fireStateAndDispatch(
            runner,
            ALERT_KEY_OFFLINE,
            'runner.offline',
            'critical',
            summary,
            details,
            t,
          )
          offlineState = { ...(offlineState ?? ({} as never)), status: 'firing' }
        }
      }

      // 隧道持续断连检测：仅针对支持反向隧道（tunnelWireVersion 非空）且心跳在线的 runner。
      if (runner.tunnelWireVersion === null) continue

      const isHeartbeatOnline = silentMs <= HEARTBEAT_OFFLINE_MS

      if (!isHeartbeatOnline || offlineState?.status === 'firing') {
        // 整机断网时抑制隧道告警；若此前尚在 pending，静默重置，待上线后重新计时。
        if (tunnelState?.status === 'pending') {
          this.stateStore.upsertState({
            runnerId: runner.id,
            alertKey: ALERT_KEY_TUNNEL_DISCONNECTED,
            status: 'ok',
            pendingSince: null,
            firedAt: tunnelState.firedAt,
            resolvedAt: tunnelState.resolvedAt,
            updatedAt: t,
          })
        }
        continue
      }

      const tunnelConnected = this.tunnelRegistry.get(runner.id) !== undefined
      if (tunnelConnected) {
        if (tunnelState?.status === 'firing') {
          const downtimeMs = tunnelState.firedAt !== null ? Math.max(0, t - tunnelState.firedAt) : null
          this.resolveStateAndDispatch(
            runner,
            ALERT_KEY_TUNNEL_DISCONNECTED,
            'runner.tunnel_recovered',
            `Runner ${runner.name} 反向隧道已恢复连接`,
            { downtimeMs, recoveredAt: t },
            t,
          )
        } else if (tunnelState?.status === 'pending') {
          this.stateStore.upsertState({
            runnerId: runner.id,
            alertKey: ALERT_KEY_TUNNEL_DISCONNECTED,
            status: 'ok',
            pendingSince: null,
            firedAt: tunnelState.firedAt,
            resolvedAt: tunnelState.resolvedAt,
            updatedAt: t,
          })
        }
        continue
      }

      // 心跳在线但隧道缺席
      if (inStartupGrace) continue
      if (tunnelState?.status === 'firing') continue

      if (tunnelState?.status === 'pending' && tunnelState.pendingSince !== null) {
        if (t - tunnelState.pendingSince >= tunnelThresholdMs) {
          const disconnectedSeconds = Math.floor((t - tunnelState.pendingSince) / 1000)
          this.fireStateAndDispatch(
            runner,
            ALERT_KEY_TUNNEL_DISCONNECTED,
            'runner.tunnel_disconnected',
            'warning',
            `Runner ${runner.name} 反向隧道持续断开（${disconnectedSeconds}s）`,
            {
              disconnectedSeconds,
              thresholdSeconds: this.alertSettings.tunnelThresholdSeconds,
              tunnelWireVersion: runner.tunnelWireVersion,
            },
            t,
          )
        }
      } else {
        this.stateStore.upsertState({
          runnerId: runner.id,
          alertKey: ALERT_KEY_TUNNEL_DISCONNECTED,
          status: 'pending',
          pendingSince: t,
          firedAt: tunnelState?.firedAt ?? null,
          resolvedAt: tunnelState?.resolvedAt ?? null,
          updatedAt: t,
        })
      }
    }
  }

  /** Docker v1 心跳完成落库后调用：处理离线恢复、磁盘危急/滞回恢复、v1 协议观测。 */
  onHeartbeat(input: OnHeartbeatInput): void {
    if (this.closed || !isDbOpen(this.db)) return
    const runner = this.db.select().from(runnersTable).where(eq(runnersTable.id, input.runnerId)).get()
    if (!runner || runner.state !== 'active' || runner.retiredAt !== null) return

    this.handleOfflineRecovery(runner, input.timestamp)
    this.handleDiskObservation(runner, input.disk, input.reclaimTargetsCount, input.timestamp)
    this.handleDockerProtocolObservation(runner, input.timestamp)
  }

  /** Native v2 心跳完成落库后调用：处理离线恢复。 */
  onNativeHeartbeat(runnerId: string, timestamp: number): void {
    if (this.closed || !isDbOpen(this.db)) return
    const runner = this.db.select().from(runnersTable).where(eq(runnersTable.id, runnerId)).get()
    if (!runner || runner.state !== 'active' || runner.retiredAt !== null) return

    this.handleOfflineRecovery(runner, timestamp)
  }

  /** Native v2 协议头观测（在 409 拒绝之前调用，确保版本不兼容也能推送告警）。 */
  onNativeProtocolObserved(runnerId: string, reported: ReportedNativeProtocol, timestamp: number): void {
    if (this.closed || !isDbOpen(this.db)) return
    const runner = this.db.select().from(runnersTable).where(eq(runnersTable.id, runnerId)).get()
    if (!runner || runner.state !== 'active' || runner.retiredAt !== null) return

    const protocolStatus: 'unknown' | 'compatible' | 'incompatible' =
      reported.revision === null || reported.minPeerRevision === null
        ? 'unknown'
        : isNativeProtocolCompatible(reported)
          ? 'compatible'
          : 'incompatible'

    const fingerprint = `native:${protocolStatus}:${reported.revision ?? 'missing'}:${reported.minPeerRevision ?? 'missing'}:${NATIVE_CONTROL_PROTOCOL.revision}`
    this.evaluateProtocolState(
      runner,
      {
        protocolStatus,
        tunnelStatus: 'unknown',
        fingerprint,
        details: {
          executorKind: 'native',
          protocolStatus,
          reportedRevision: reported.revision,
          reportedMinPeerRevision: reported.minPeerRevision,
          managerRevision: NATIVE_CONTROL_PROTOCOL.revision,
          managerMinPeerRevision: NATIVE_CONTROL_PROTOCOL.minPeerRevision,
        },
      },
      timestamp,
    )
  }

  /** 隧道 WS 建连成功后调用：若此前处于断连告警中，立即发恢复通知。 */
  onTunnelConnected(runnerId: string, timestamp: number): void {
    if (this.closed || !isDbOpen(this.db)) return
    const runner = this.db.select().from(runnersTable).where(eq(runnersTable.id, runnerId)).get()
    if (!runner || runner.state !== 'active' || runner.retiredAt !== null) return

    const prev = this.stateStore.getState(runnerId, ALERT_KEY_TUNNEL_DISCONNECTED)
    if (prev?.status === 'firing') {
      const downtimeMs = prev.firedAt !== null ? Math.max(0, timestamp - prev.firedAt) : null
      this.resolveStateAndDispatch(
        runner,
        ALERT_KEY_TUNNEL_DISCONNECTED,
        'runner.tunnel_recovered',
        `Runner ${runner.name} 反向隧道已恢复连接`,
        { downtimeMs, recoveredAt: timestamp },
        timestamp,
      )
    } else if (prev?.status === 'pending') {
      this.stateStore.upsertState({
        runnerId,
        alertKey: ALERT_KEY_TUNNEL_DISCONNECTED,
        status: 'ok',
        pendingSince: null,
        firedAt: prev.firedAt,
        resolvedAt: prev.resolvedAt,
        updatedAt: timestamp,
      })
    }
  }

  /**
   * 任务终态上报后调用：评估机器侧错误码与 neverStarted。
   * 2026-12-16 降噪决策：同一 workspace 连续无改动业务失败保留在 `picker.ts` 调度软降级中，
   * 不再触发 `runner.fault (SOFT_DEMOTED)` 告警（历史 `SOFT_DEMOTED` 展示与格式化兼容保留）。
   */
  onJobTerminal(input: OnJobTerminalInput): void {
    if (this.closed || !isDbOpen(this.db)) return
    const { job, runnerId, timestamp } = input

    if (job.status === 'succeeded' || job.status === 'canceled' || job.status === 'expired') return
    if (job.errorCode !== null && EXCLUDED_FAULT_ERROR_CODES.has(job.errorCode)) {
      return
    }

    if (job.errorCode !== null && RUNNER_SIDE_ERROR_CODES.has(job.errorCode)) {
      this.onRunnerFault({
        runnerId,
        faultKind: job.errorCode,
        jobId: job.id,
        project: job.project,
        error: job.error,
        errorCode: job.errorCode,
        timestamp,
      })
      return
    }

    if (neverStarted(job as Job)) {
      this.onRunnerFault({
        runnerId,
        faultKind: 'NEVER_STARTED',
        jobId: job.id,
        project: job.project,
        error: job.error,
        errorCode: null,
        timestamp,
      })
      return
    }
  }

  /** 触发瞬时事件型 Runner 故障告警（按 `(runnerId, faultKind)` 冷却与聚合抑制计数）。 */
  onRunnerFault(input: OnRunnerFaultInput): void {
    if (this.closed || !isDbOpen(this.db)) return
    const runner = this.db.select().from(runnersTable).where(eq(runnersTable.id, input.runnerId)).get()
    if (!runner || runner.state !== 'active' || runner.retiredAt !== null) return

    const alertKey = `fault:${input.faultKind}`
    const prev = this.stateStore.getState(runner.id, alertKey)

    if (prev?.cooldownUntil !== null && prev?.cooldownUntil !== undefined && input.timestamp < prev.cooldownUntil) {
      this.stateStore.upsertState({
        runnerId: runner.id,
        alertKey,
        status: 'ok',
        firedAt: prev.firedAt,
        resolvedAt: prev.resolvedAt,
        cooldownUntil: prev.cooldownUntil,
        suppressedCount: (prev.suppressedCount ?? 0) + 1,
        lastPayloadJson: JSON.stringify({
          faultKind: input.faultKind,
          lastJobId: input.jobId,
          project: input.project,
        }),
        updatedAt: input.timestamp,
      })
      return
    }

    const priorSuppressedCount = prev?.suppressedCount ?? 0
    const cooldownMs = this.resolveFaultCooldownMs(runner)
    const nextCooldownUntil = cooldownMs > 0 ? input.timestamp + cooldownMs : null
    const severity: AlertSeverity = input.faultKind === 'SOFT_DEMOTED' ? 'warning' : 'critical'
    const suppressedNote = priorSuppressedCount > 0 ? `（此前冷却期内抑制 ${priorSuppressedCount} 次）` : ''
    const summary = `Runner ${runner.name} 发生机器侧故障 ${input.faultKind}${suppressedNote}`
    const details = {
      faultKind: input.faultKind,
      jobId: input.jobId,
      project: input.project,
      errorCode: input.errorCode,
      error: input.error,
      suppressedCount: priorSuppressedCount,
    }

    this.stateStore.upsertState({
      runnerId: runner.id,
      alertKey,
      status: 'ok',
      firedAt: input.timestamp,
      resolvedAt: prev?.resolvedAt ?? null,
      cooldownUntil: nextCooldownUntil,
      suppressedCount: 0,
      lastPayloadJson: JSON.stringify({ event: 'runner.fault', severity, summary, details }),
      updatedAt: input.timestamp,
    })

    this.dispatcher.enqueue({
      event: 'runner.fault',
      severity,
      occurredAt: input.timestamp,
      summary,
      runner: toRunnerInfo(runner),
      details,
      links: this.buildAlertLinks(runner.id),
      faultKind: input.faultKind,
    })
  }

  /** 管理员禁用或退役 runner 时清零该机器的活跃告警，不发送恢复通知。 */
  onRunnerDisabledOrRetired(runnerId: string, timestamp: number): void {
    if (this.closed || !isDbOpen(this.db)) return
    this.stateStore.clearAllActiveForRunner(runnerId, timestamp)
  }

  /** 进入部署维护窗口或优雅退出宽限时，静默复位尚未触发的隧道断连 pending 计时。 */
  onRunnerDeployGraceStarted(runnerId: string, timestamp: number): void {
    if (this.closed || !isDbOpen(this.db)) return
    const prev = this.stateStore.getState(runnerId, ALERT_KEY_TUNNEL_DISCONNECTED)
    if (prev?.status === 'pending') {
      this.stateStore.upsertState({
        runnerId,
        alertKey: ALERT_KEY_TUNNEL_DISCONNECTED,
        status: 'ok',
        pendingSince: null,
        firedAt: prev.firedAt,
        resolvedAt: prev.resolvedAt,
        updatedAt: timestamp,
      })
    }
  }

  private buildAlertLinks(runnerId: string): { runnerUrl: string | null; manageUrl: string | null } {
    return {
      runnerUrl: this.alertSettings.runnerDetailUrl(runnerId),
      manageUrl: this.alertSettings.subscribeUrl(),
    }
  }

  private resolveFaultCooldownMs(runner: RunnerRow): number {
    const targets = this.db.select().from(webhookTargets).where(eq(webhookTargets.enabled, true)).all()
    const matchingCooldowns = targets
      .filter(
        (target) =>
          target.events.includes('runner.fault') &&
          (target.runnerTagsFilter.length === 0 || target.runnerTagsFilter.some((tag) => runner.tags.includes(tag))),
      )
      .map((t) => t.cooldownSeconds)

    const hasActivePopoAppBot = targets.some((t) => t.format === 'popo_app' && t.appKey && t.secret)
    if (hasActivePopoAppBot) {
      const subs = this.db.select().from(alertSubscriptions).where(eq(alertSubscriptions.enabled, true)).all()
      for (const sub of subs) {
        if (
          sub.events.includes('runner.fault') &&
          (sub.runnerTagsFilter.length === 0 || sub.runnerTagsFilter.some((tag) => runner.tags.includes(tag)))
        ) {
          matchingCooldowns.push(sub.cooldownSeconds)
        }
      }
    }

    if (matchingCooldowns.length === 0) return DEFAULT_FAULT_COOLDOWN_SECONDS * 1000
    const minSeconds = Math.min(...matchingCooldowns)
    return Math.max(0, minSeconds) * 1000
  }

  private handleOfflineRecovery(runner: RunnerRow, timestamp: number): void {
    const prev = this.stateStore.getState(runner.id, ALERT_KEY_OFFLINE)
    if (prev?.status === 'firing') {
      const downtimeMs = prev.firedAt !== null ? Math.max(0, timestamp - prev.firedAt) : null
      this.resolveStateAndDispatch(
        runner,
        ALERT_KEY_OFFLINE,
        'runner.recovered',
        `Runner ${runner.name} 已恢复在线心跳`,
        { downtimeMs, recoveredAt: timestamp },
        timestamp,
      )
    }
  }

  private handleDiskObservation(
    runner: RunnerRow,
    disk: DiskObservation,
    reclaimTargetsCount: number,
    timestamp: number,
  ): void {
    if (disk.status !== 'observed') return

    const freePct = disk.freePct
    const prev = this.stateStore.getState(runner.id, ALERT_KEY_DISK_CRITICAL)

    if (freePct < DISK_EMERGENCY_PCT) {
      if (prev?.status === 'firing') return

      if (reclaimTargetsCount === 0) {
        this.fireStateAndDispatch(
          runner,
          ALERT_KEY_DISK_CRITICAL,
          'runner.disk_critical',
          'critical',
          `Runner ${runner.name} 磁盘空间危急（剩余 ${freePct.toFixed(1)}%，且无 LRU 可回收目标）`,
          {
            freePct,
            emergencyThresholdPct: DISK_EMERGENCY_PCT,
            noReclaimTarget: true,
          },
          timestamp,
        )
        return
      }

      if (prev?.status === 'pending' && prev.pendingSince !== null) {
        if (timestamp - prev.pendingSince >= this.diskPendingMs) {
          this.fireStateAndDispatch(
            runner,
            ALERT_KEY_DISK_CRITICAL,
            'runner.disk_critical',
            'critical',
            `Runner ${runner.name} 磁盘空间持续危急（剩余 ${freePct.toFixed(1)}%，回收后仍低于 ${DISK_EMERGENCY_PCT}%）`,
            {
              freePct,
              emergencyThresholdPct: DISK_EMERGENCY_PCT,
              noReclaimTarget: false,
            },
            timestamp,
          )
        }
      } else {
        this.stateStore.upsertState({
          runnerId: runner.id,
          alertKey: ALERT_KEY_DISK_CRITICAL,
          status: 'pending',
          pendingSince: timestamp,
          firedAt: prev?.firedAt ?? null,
          resolvedAt: prev?.resolvedAt ?? null,
          updatedAt: timestamp,
        })
      }
      return
    }

    if (freePct >= this.alertSettings.diskRecoveryPct) {
      if (prev?.status === 'firing') {
        this.resolveStateAndDispatch(
          runner,
          ALERT_KEY_DISK_CRITICAL,
          'runner.disk_recovered',
          `Runner ${runner.name} 磁盘空间已恢复（当前剩余 ${freePct.toFixed(1)}%）`,
          {
            freePct,
            recoveryThresholdPct: this.alertSettings.diskRecoveryPct,
          },
          timestamp,
        )
      } else if (prev?.status === 'pending') {
        this.stateStore.upsertState({
          runnerId: runner.id,
          alertKey: ALERT_KEY_DISK_CRITICAL,
          status: 'ok',
          pendingSince: null,
          firedAt: prev.firedAt,
          resolvedAt: prev.resolvedAt,
          updatedAt: timestamp,
        })
      }
    }
    // [DISK_EMERGENCY_PCT, diskRecoveryPct) 区间为滞回静默区，保持现状避免震荡抖动。
  }

  private handleDockerProtocolObservation(runner: RunnerRow, timestamp: number): void {
    const protocolStatus = runnerProtocolStatus({
      digest: runner.controlProtocolDigest,
      revision: runner.controlProtocolRevision,
      minPeerRevision: runner.controlProtocolMinPeerRevision,
    })
    const tunnelStatus: 'unknown' | 'compatible' | 'incompatible' =
      runner.tunnelWireVersion === null
        ? 'unknown'
        : runner.tunnelWireVersion === TUNNEL_WIRE_VERSION
          ? 'compatible'
          : 'incompatible'

    const fingerprint = `docker:${protocolStatus}:${tunnelStatus}:${runner.controlProtocolRevision ?? 'missing'}:${runner.controlProtocolMinPeerRevision ?? 'missing'}:${MANAGER_CONTROL_PROTOCOL.revision}:${runner.tunnelWireVersion ?? 'missing'}:${TUNNEL_WIRE_VERSION}`
    this.evaluateProtocolState(
      runner,
      {
        protocolStatus,
        tunnelStatus,
        fingerprint,
        details: {
          executorKind: 'docker',
          protocolStatus,
          tunnelStatus,
          reportedRevision: runner.controlProtocolRevision,
          reportedMinPeerRevision: runner.controlProtocolMinPeerRevision,
          managerRevision: MANAGER_CONTROL_PROTOCOL.revision,
          managerMinPeerRevision: MANAGER_CONTROL_PROTOCOL.minPeerRevision,
          tunnelWireVersion: runner.tunnelWireVersion,
          managerTunnelWireVersion: TUNNEL_WIRE_VERSION,
        },
      },
      timestamp,
    )
  }

  private evaluateProtocolState(
    runner: RunnerRow,
    obs: {
      protocolStatus: 'unknown' | 'compatible' | 'incompatible'
      tunnelStatus: 'unknown' | 'compatible' | 'incompatible'
      fingerprint: string
      details: Record<string, unknown>
    },
    timestamp: number,
  ): void {
    const prev = this.stateStore.getState(runner.id, ALERT_KEY_PROTOCOL_INCOMPATIBLE)
    const isIncompatible = obs.protocolStatus === 'incompatible' || obs.tunnelStatus === 'incompatible'

    if (isIncompatible) {
      if (prev?.status === 'firing' && prev.fingerprint === obs.fingerprint) return

      const summary = `Runner ${runner.name} 控制面或隧道协议不兼容（protocol=${obs.protocolStatus}, tunnel=${obs.tunnelStatus}）`
      this.stateStore.upsertState({
        runnerId: runner.id,
        alertKey: ALERT_KEY_PROTOCOL_INCOMPATIBLE,
        status: 'firing',
        pendingSince: null,
        firedAt: timestamp,
        resolvedAt: null,
        fingerprint: obs.fingerprint,
        lastPayloadJson: JSON.stringify({
          event: 'runner.protocol_incompatible',
          severity: 'warning',
          summary,
          details: obs.details,
        }),
        updatedAt: timestamp,
      })
      this.dispatcher.enqueue({
        event: 'runner.protocol_incompatible',
        severity: 'warning',
        occurredAt: timestamp,
        summary,
        runner: toRunnerInfo(runner),
        details: obs.details,
        links: this.buildAlertLinks(runner.id),
      })
      return
    }

    const isCompatibleNow = obs.protocolStatus === 'compatible' && obs.tunnelStatus !== 'incompatible'
    if (prev?.status === 'firing' && isCompatibleNow) {
      this.resolveStateAndDispatch(
        runner,
        ALERT_KEY_PROTOCOL_INCOMPATIBLE,
        'runner.protocol_recovered',
        `Runner ${runner.name} 协议版本已恢复兼容`,
        obs.details,
        timestamp,
      )
    }
  }

  private fireStateAndDispatch(
    runner: RunnerRow,
    alertKey: string,
    event: AlertEventType,
    severity: AlertSeverity,
    summary: string,
    details: Record<string, unknown>,
    timestamp: number,
  ): void {
    this.stateStore.upsertState({
      runnerId: runner.id,
      alertKey,
      status: 'firing',
      pendingSince: null,
      firedAt: timestamp,
      resolvedAt: null,
      lastPayloadJson: JSON.stringify({ event, severity, summary, details }),
      updatedAt: timestamp,
    })
    this.dispatcher.enqueue({
      event,
      severity,
      occurredAt: timestamp,
      summary,
      runner: toRunnerInfo(runner),
      details,
      links: this.buildAlertLinks(runner.id),
    })
  }

  private resolveStateAndDispatch(
    runner: RunnerRow,
    alertKey: string,
    event: AlertEventType,
    summary: string,
    details: Record<string, unknown>,
    timestamp: number,
  ): void {
    const prev = this.stateStore.getState(runner.id, alertKey)
    this.stateStore.upsertState({
      runnerId: runner.id,
      alertKey,
      status: 'ok',
      pendingSince: null,
      firedAt: prev?.firedAt ?? null,
      resolvedAt: timestamp,
      fingerprint: null,
      lastPayloadJson: null,
      updatedAt: timestamp,
    })
    this.dispatcher.enqueue({
      event,
      severity: 'info',
      occurredAt: timestamp,
      summary,
      runner: toRunnerInfo(runner),
      details,
      links: this.buildAlertLinks(runner.id),
    })
  }
}
