// manager/src/lib/__tests__/alert-watcher.test.ts
import type Database from 'better-sqlite3'
import { afterEach, beforeEach, describe, expect, test, vi } from 'vitest'
import { closeDb, openDb, type Db } from '../../db/client.ts'
import { jobs as jobsTable, projects as projectsTable, runners as runnersTable, webhookTargets } from '../../db/schema.ts'
import { AlertSettings } from '../alert-settings.ts'
import { AlertWatcher } from '../alert-watcher.ts'
import { newJobId, newProjectId, newRunnerId, newWebhookTargetId } from '../id.ts'
import { MANAGER_CONTROL_PROTOCOL, TUNNEL_WIRE_VERSION } from '../protocol.ts'
import { NATIVE_CONTROL_PROTOCOL } from '../native-protocol.ts'
import { TunnelRegistry } from '../tunnel-registry.ts'
import { WebhookDispatcher } from '../webhook-dispatcher.ts'
import { SUBSCRIBABLE_ALERT_EVENT_TYPES, type AlertEvent } from '../webhook-formatters.ts'

let sqlite: Database.Database
let db: Db
let tunnelRegistry: TunnelRegistry
let dispatcher: WebhookDispatcher
let watcher: AlertWatcher
let alertSettings: AlertSettings
let capturedEvents: AlertEvent[]

const BASE_TIME = 1_800_000_000_000

beforeEach(() => {
  vi.useFakeTimers()
  vi.setSystemTime(BASE_TIME)
  capturedEvents = []

  const opened = openDb(':memory:')
  sqlite = opened.sqlite
  db = opened.db

  alertSettings = new AlertSettings(db)
  tunnelRegistry = new TunnelRegistry()
  dispatcher = new WebhookDispatcher(db, {
    retryDelaysMs: [],
    fetchFn: async (_url, init) => {
      capturedEvents.push(JSON.parse(String(init?.body ?? '{}')) as AlertEvent)
      return new Response('{"ok":true}', { status: 200 })
    },
  })

  db.insert(webhookTargets)
    .values({
      id: newWebhookTargetId(),
      name: 'generic-all',
      format: 'generic',
      url: 'http://127.0.0.1:9999/hook',
      secret: null,
      enabled: true,
      events: [...SUBSCRIBABLE_ALERT_EVENT_TYPES],
      runnerTagsFilter: [],
      cooldownSeconds: 300,
      createdAt: BASE_TIME,
      updatedAt: BASE_TIME,
    })
    .run()

  watcher = new AlertWatcher(db, alertSettings, tunnelRegistry, dispatcher, BASE_TIME)
})

afterEach(() => {
  watcher.close()
  dispatcher.close()
  closeDb(sqlite)
  vi.useRealTimers()
})

function insertRunner(overrides: Partial<typeof runnersTable.$inferInsert> = {}) {
  const row: typeof runnersTable.$inferInsert = {
    id: newRunnerId(),
    name: 'runner-linux-1',
    hostname: 'gl1.local',
    httpUrl: 'http://10.0.0.1:7979',
    labels: [],
    tags: ['acme-app-android'],
    maxConcurrent: 1,
    workspaceRoot: '/srv/forge',
    executorKind: 'docker',
    state: 'active',
    lastHeartbeatAt: BASE_TIME,
    tunnelWireVersion: null,
    createdAt: BASE_TIME,
    ...overrides,
  }
  db.insert(runnersTable).values(row).run()
  return row
}

function insertProject(name = 'acme_android') {
  const id = newProjectId()
  db.insert(projectsTable).values({ id, name, state: 'active', createdAt: BASE_TIME }).run()
  return id
}

describe('AlertWatcher 状态机与防误报守卫（A1 ~ A7）', () => {
  test('A1 & A2：离线防抖（60s）、启动宽限期防重启风暴、恢复通知带 downtimeMs', async () => {
    const rActive = insertRunner({ name: 'r-active', lastHeartbeatAt: BASE_TIME - 90_000 })
    const rDisabled = insertRunner({ name: 'r-disabled', state: 'disabled', lastHeartbeatAt: BASE_TIME - 90_000 })
    const rNever = insertRunner({ name: 'r-never', lastHeartbeatAt: null })
    const rPreFiring = insertRunner({ name: 'r-prefiring', lastHeartbeatAt: BASE_TIME - 10_000 })

    // 模拟 manager 重启前该 runner 已处于 firing
    watcher.stateStore.upsertState({
      runnerId: rPreFiring.id,
      alertKey: 'offline',
      status: 'firing',
      firedAt: BASE_TIME - 120_000,
      updatedAt: BASE_TIME - 120_000,
    })

    // T+15s（仍在 60s 启动宽限期内）：不新报 rActive，但允许 rPreFiring 恢复
    await vi.advanceTimersByTimeAsync(15_000)
    await dispatcher.flush()
    expect(capturedEvents.filter((e) => e.event === 'runner.offline')).toHaveLength(0)

    const hbTime = Date.now()
    sqlite.prepare('UPDATE runners SET last_heartbeat_at = ? WHERE id = ?').run(hbTime, rPreFiring.id)
    watcher.onHeartbeat({
      runnerId: rPreFiring.id,
      disk: { status: 'observed', freePct: 50 },
      reclaimTargetsCount: 0,
      timestamp: hbTime,
    })
    await dispatcher.flush()
    expect(capturedEvents.map((e) => e.event)).toEqual(['runner.recovered'])
    expect(capturedEvents[0]!.runner!.id).toBe(rPreFiring.id)

    // T+60s 宽限期刚过：rPreFiring 正常保持在线（刷新心跳），rActive 超过 60s 触发 1 次 offline；disabled/never 不触发
    sqlite.prepare('UPDATE runners SET last_heartbeat_at = ? WHERE id = ?').run(BASE_TIME + 55_000, rPreFiring.id)
    await vi.advanceTimersByTimeAsync(45_000)
    await dispatcher.flush()
    const offlines = capturedEvents.filter((e) => e.event === 'runner.offline')
    expect(offlines).toHaveLength(1)
    expect(offlines[0]!.runner!.id).toBe(rActive.id)
    expect(offlines.some((e) => e.runner!.id === rDisabled.id || e.runner!.id === rNever.id)).toBe(false)

    // 再过 15s（T+75s）巡检：rActive 已 firing 不重复发，rPreFiring 仍在 60s 内
    sqlite.prepare('UPDATE runners SET last_heartbeat_at = ? WHERE id = ?').run(BASE_TIME + 70_000, rPreFiring.id)
    await vi.advanceTimersByTimeAsync(15_000)
    await dispatcher.flush()
    expect(capturedEvents.filter((e) => e.event === 'runner.offline')).toHaveLength(1)

    // rActive 恢复心跳：立即发 recovered 且带 downtimeMs
    watcher.onHeartbeat({
      runnerId: rActive.id,
      disk: { status: 'observed', freePct: 50 },
      reclaimTargetsCount: 0,
      timestamp: Date.now(),
    })
    await dispatcher.flush()
    const recovered = capturedEvents.filter((e) => e.event === 'runner.recovered' && e.runner!.id === rActive.id)
    expect(recovered).toHaveLength(1)
    expect(recovered[0]!.details.downtimeMs).toBe(15_000)
  })

  test('A3：人工禁用或退役自动清零活跃告警且不发恢复通知', async () => {
    const r = insertRunner({ name: 'r-manual', lastHeartbeatAt: BASE_TIME })
    await vi.advanceTimersByTimeAsync(60_000)
    await dispatcher.flush()
    expect(capturedEvents.filter((e) => e.event === 'runner.offline')).toHaveLength(1)
    expect(watcher.stateStore.listActiveFiringAlerts()).toHaveLength(1)

    watcher.onRunnerDisabledOrRetired(r.id, Date.now())
    await dispatcher.flush()
    expect(watcher.stateStore.listActiveFiringAlerts()).toHaveLength(0)
    expect(capturedEvents.filter((e) => e.event === 'runner.recovered')).toHaveLength(0)
  })

  test('A4：磁盘仅 observed 触发、有回收目标 30s 防抖、10%~15% 滞回区间静默不震荡', async () => {
    const r = insertRunner({ name: 'r-disk' })

    // unknown / stale 严禁触发
    watcher.onHeartbeat({
      runnerId: r.id,
      disk: { status: 'unknown', reason: 'legacy-unmeasurable' },
      reclaimTargetsCount: 0,
      timestamp: BASE_TIME + 1_000,
    })
    watcher.onHeartbeat({
      runnerId: r.id,
      disk: { status: 'stale', lastFreePct: 2, lastObservedAt: BASE_TIME - 60_000 },
      reclaimTargetsCount: 0,
      timestamp: BASE_TIME + 2_000,
    })
    await dispatcher.flush()
    expect(capturedEvents).toHaveLength(0)

    // 有 LRU 目标：先进入 pending，未满 30s 不报警
    watcher.onHeartbeat({
      runnerId: r.id,
      disk: { status: 'observed', freePct: 8 },
      reclaimTargetsCount: 2,
      timestamp: BASE_TIME + 10_000,
    })
    watcher.onHeartbeat({
      runnerId: r.id,
      disk: { status: 'observed', freePct: 8 },
      reclaimTargetsCount: 2,
      timestamp: BASE_TIME + 30_000,
    })
    await dispatcher.flush()
    expect(capturedEvents).toHaveLength(0)

    // 满 30s 仍 <10%：升级为 firing
    watcher.onHeartbeat({
      runnerId: r.id,
      disk: { status: 'observed', freePct: 8 },
      reclaimTargetsCount: 2,
      timestamp: BASE_TIME + 40_000,
    })
    await dispatcher.flush()
    expect(capturedEvents.map((e) => e.event)).toEqual(['runner.disk_critical'])

    // 震荡区间 12% → 9% → 13%：不发恢复，也不重复发告警
    watcher.onHeartbeat({
      runnerId: r.id,
      disk: { status: 'observed', freePct: 12 },
      reclaimTargetsCount: 0,
      timestamp: BASE_TIME + 50_000,
    })
    watcher.onHeartbeat({
      runnerId: r.id,
      disk: { status: 'observed', freePct: 9 },
      reclaimTargetsCount: 0,
      timestamp: BASE_TIME + 60_000,
    })
    watcher.onHeartbeat({
      runnerId: r.id,
      disk: { status: 'observed', freePct: 13 },
      reclaimTargetsCount: 0,
      timestamp: BASE_TIME + 70_000,
    })
    await dispatcher.flush()
    expect(capturedEvents.map((e) => e.event)).toEqual(['runner.disk_critical'])

    // 回升至 >= 15%：发 disk_recovered
    watcher.onHeartbeat({
      runnerId: r.id,
      disk: { status: 'observed', freePct: 16 },
      reclaimTargetsCount: 0,
      timestamp: BASE_TIME + 80_000,
    })
    await dispatcher.flush()
    expect(capturedEvents.map((e) => e.event)).toEqual(['runner.disk_critical', 'runner.disk_recovered'])

    // 无可回收目标时立即触发
    const r2 = insertRunner({ name: 'r-disk-notarget' })
    watcher.onHeartbeat({
      runnerId: r2.id,
      disk: { status: 'observed', freePct: 5 },
      reclaimTargetsCount: 0,
      timestamp: BASE_TIME + 90_000,
    })
    await dispatcher.flush()
    expect(capturedEvents.at(-1)!.event).toBe('runner.disk_critical')
    expect(capturedEvents.at(-1)!.details.noReclaimTarget).toBe(true)
  })

  test('A5：Runner 侧故障（RUNNER_SIDE_ERROR_CODES / NEVER_STARTED）与冷却抑制；单 workspace 连续无改动失败降噪不告警；严格排除超时/编译失败/取消/LEASE_EXPIRED', async () => {
    const projectId = insertProject()
    const r = insertRunner({ name: 'r-fault' })

    const excludedCases: Array<{
      status: 'failed' | 'canceled' | 'expired'
      errorCode: string | null
      startedAt: number | null
    }> = [
      { status: 'failed', errorCode: 'EXECUTION_TIMEOUT', startedAt: BASE_TIME },
      { status: 'failed', errorCode: 'IDLE_TIMEOUT', startedAt: BASE_TIME },
      { status: 'failed', errorCode: null, startedAt: BASE_TIME }, // 普通编译失败
      { status: 'canceled', errorCode: null, startedAt: null },
      { status: 'expired', errorCode: 'LEASE_EXPIRED', startedAt: null },
    ]
    for (const c of excludedCases) {
      watcher.onJobTerminal({
        runnerId: r.id,
        timestamp: BASE_TIME + 1_000,
        job: {
          id: newJobId(),
          project: 'acme_android',
          workspaceTag: 'wst_1',
          status: c.status,
          error: null,
          errorCode: c.errorCode as never,
          startedAt: c.startedAt,
          syncStats: null,
        },
      })
    }
    await dispatcher.flush()
    expect(capturedEvents).toHaveLength(0)

    // IMAGE_FAILED 在 300s 冷却期内连续触发 3 次：仅第 1 次发 Webhook，后 2 次计入 suppressedCount
    for (let i = 0; i < 3; i++) {
      watcher.onJobTerminal({
        runnerId: r.id,
        timestamp: BASE_TIME + 2_000 + i * 10_000,
        job: {
          id: newJobId(),
          project: 'acme_android',
          workspaceTag: 'wst_1',
          status: 'failed',
          error: 'pull failed',
          errorCode: 'IMAGE_FAILED',
          startedAt: null,
          syncStats: null,
        },
      })
    }
    await dispatcher.flush()
    expect(capturedEvents).toHaveLength(1)
    expect(capturedEvents[0]!.details.faultKind).toBe('IMAGE_FAILED')
    expect(capturedEvents[0]!.details.suppressedCount).toBe(0)

    // 过 300s 冷却期后再次发生：触发并携带上一周期被抑制次数 2
    vi.setSystemTime(BASE_TIME + 305_000)
    watcher.onJobTerminal({
      runnerId: r.id,
      timestamp: BASE_TIME + 305_000,
      job: {
        id: newJobId(),
        project: 'acme_android',
        workspaceTag: 'wst_1',
        status: 'failed',
        error: 'pull failed again',
        errorCode: 'IMAGE_FAILED',
        startedAt: null,
        syncStats: null,
      },
    })
    await dispatcher.flush()
    expect(capturedEvents).toHaveLength(2)
    expect(capturedEvents[1]!.details.suppressedCount).toBe(2)

    // 其他 RUNNER_SIDE_ERROR_CODES（如 WORKSPACE_NOT_WRITABLE）与 NEVER_STARTED 必须继续触发 runner.fault
    watcher.onJobTerminal({
      runnerId: r.id,
      timestamp: BASE_TIME + 310_000,
      job: {
        id: newJobId(),
        project: 'acme_android',
        workspaceTag: 'wst_1',
        status: 'failed',
        error: 'workspace permission denied',
        errorCode: 'WORKSPACE_NOT_WRITABLE',
        startedAt: null,
        syncStats: null,
      },
    })
    watcher.onJobTerminal({
      runnerId: r.id,
      timestamp: BASE_TIME + 311_000,
      job: {
        id: newJobId(),
        project: 'acme_android',
        workspaceTag: 'wst_1',
        status: 'failed',
        error: 'container exited before start',
        errorCode: null,
        startedAt: null,
        syncStats: null,
      },
    })
    await dispatcher.flush()
    expect(capturedEvents).toHaveLength(4)
    expect(capturedEvents[2]!.event).toBe('runner.fault')
    expect(capturedEvents[2]!.details.faultKind).toBe('WORKSPACE_NOT_WRITABLE')
    expect(capturedEvents[3]!.event).toBe('runner.fault')
    expect(capturedEvents[3]!.details.faultKind).toBe('NEVER_STARTED')

    // 2026-12-16 降噪决策：同一 workspace 连续两次无改动普通业务失败（errorCode: null, syncStats.mode: 'none'）
    // 仅由 picker.ts 做调度软降级，不再触发 runner.fault / SOFT_DEMOTED 告警
    const eventsBeforeSoftDemoteCheck = capturedEvents.length
    const j1 = newJobId()
    const j2 = newJobId()
    db.insert(jobsTable)
      .values([
        {
          id: j1,
          projectId,
          project: 'acme_android',
          workspaceTag: 'wst_soft',
          runnerId: r.id,
          command: ['echo'],
          artifacts: [],
          config: { mounts: [], dockerArgs: {}, env: {}, sync: { exclude: [] }, image: { source: 'registry' as const, image: 'a:1' }, relay: { enabled: false, role: 'client' as const }, tags: [] },
          syncRulesHash: 'h',
          status: 'failed' as const,
          jobSecret: 'js_1',
          createdAt: BASE_TIME + 10_000,
          startedAt: BASE_TIME + 10_100,
          finishedAt: BASE_TIME + 11_000,
          syncStats: { mode: 'full' as const, files: 1, bytes: 1 },
        },
        {
          id: j2,
          projectId,
          project: 'acme_android',
          workspaceTag: 'wst_soft',
          runnerId: r.id,
          command: ['echo'],
          artifacts: [],
          config: { mounts: [], dockerArgs: {}, env: {}, sync: { exclude: [] }, image: { source: 'registry' as const, image: 'a:1' }, relay: { enabled: false, role: 'client' as const }, tags: [] },
          syncRulesHash: 'h',
          status: 'failed' as const,
          jobSecret: 'js_2',
          createdAt: BASE_TIME + 20_000,
          startedAt: BASE_TIME + 20_100,
          finishedAt: BASE_TIME + 21_000,
          syncStats: { mode: 'none' as const, files: 0, bytes: 0 },
        },
      ])
      .run()

    watcher.onJobTerminal({
      runnerId: r.id,
      timestamp: BASE_TIME + 320_000,
      job: {
        id: j2,
        project: 'acme_android',
        workspaceTag: 'wst_soft',
        status: 'failed',
        error: 'compile error',
        errorCode: null,
        startedAt: BASE_TIME + 20_100,
        syncStats: { mode: 'none', files: 0, bytes: 0 },
      },
    })
    await dispatcher.flush()
    expect(capturedEvents).toHaveLength(eventsBeforeSoftDemoteCheck)
    expect(capturedEvents.some((e) => e.details.faultKind === 'SOFT_DEMOTED')).toBe(false)
  })

  test('A6：反向隧道断连告警、整机离线抑制、无 tunnelWireVersion 豁免与重连恢复', async () => {
    const rTunnel = insertRunner({ name: 'r-tunnel', tunnelWireVersion: TUNNEL_WIRE_VERSION, lastHeartbeatAt: BASE_TIME })
    insertRunner({ name: 'r-legacy', tunnelWireVersion: null, lastHeartbeatAt: BASE_TIME })
    const rOffline = insertRunner({ name: 'r-off', tunnelWireVersion: TUNNEL_WIRE_VERSION, lastHeartbeatAt: BASE_TIME - 120_000 })

    // 推进过启动宽限期（60s）
    await vi.advanceTimersByTimeAsync(60_000)
    capturedEvents = []
    sqlite.exec('DELETE FROM runner_alert_states')
    const t0 = Date.now()
    db.update(runnersTable).set({ lastHeartbeatAt: t0 }).run()
    // rOffline 保持失联 120s
    sqlite.prepare('UPDATE runners SET last_heartbeat_at = ? WHERE id = ?').run(t0 - 120_000, rOffline.id)

    // T0：首次检测到隧道缺席进入 pending
    watcher.tick(t0)
    await dispatcher.flush()
    expect(capturedEvents.filter((e) => e.event === 'runner.tunnel_disconnected')).toHaveLength(0)

    // T0 + 60s：维持心跳在线，但隧道仍缺席 -> 触发 rTunnel；rLegacy 豁免；rOffline 只报 offline 不报 tunnel
    const t1 = t0 + 60_000
    sqlite.prepare('UPDATE runners SET last_heartbeat_at = ? WHERE id != ?').run(t1, rOffline.id)
    watcher.tick(t1)
    await dispatcher.flush()

    const tunnelAlerts = capturedEvents.filter((e) => e.event === 'runner.tunnel_disconnected')
    expect(tunnelAlerts).toHaveLength(1)
    expect(tunnelAlerts[0]!.runner!.id).toBe(rTunnel.id)
    expect(capturedEvents.some((e) => e.event === 'runner.offline' && e.runner!.id === rOffline.id)).toBe(true)

    // 隧道重连：立即发 tunnel_recovered
    watcher.onTunnelConnected(rTunnel.id, t1 + 5_000)
    await dispatcher.flush()
    expect(capturedEvents.filter((e) => e.event === 'runner.tunnel_recovered')).toHaveLength(1)
  })

  test('A7：Docker / Native 协议不兼容边沿指纹去重与恢复，unknown 不误报', async () => {
    const rDocker = insertRunner({
      name: 'r-docker-proto',
      executorKind: 'docker',
      controlProtocolRevision: null,
      controlProtocolMinPeerRevision: null,
      tunnelWireVersion: null,
    })

    // unknown 不报警
    watcher.onHeartbeat({
      runnerId: rDocker.id,
      disk: { status: 'observed', freePct: 50 },
      reclaimTargetsCount: 0,
      timestamp: BASE_TIME + 1_000,
    })
    await dispatcher.flush()
    expect(capturedEvents).toHaveLength(0)

    // 不兼容（revision 过高或过低）：触发 1 次，同一版本指纹不重复推送
    sqlite
      .prepare('UPDATE runners SET control_protocol_revision = ?, control_protocol_min_peer_revision = ? WHERE id = ?')
      .run(MANAGER_CONTROL_PROTOCOL.revision + 99, MANAGER_CONTROL_PROTOCOL.revision + 99, rDocker.id)

    watcher.onHeartbeat({
      runnerId: rDocker.id,
      disk: { status: 'observed', freePct: 50 },
      reclaimTargetsCount: 0,
      timestamp: BASE_TIME + 2_000,
    })
    watcher.onHeartbeat({
      runnerId: rDocker.id,
      disk: { status: 'observed', freePct: 50 },
      reclaimTargetsCount: 0,
      timestamp: BASE_TIME + 12_000,
    })
    await dispatcher.flush()
    expect(capturedEvents.filter((e) => e.event === 'runner.protocol_incompatible')).toHaveLength(1)

    // 恢复兼容：发 protocol_recovered
    sqlite
      .prepare('UPDATE runners SET control_protocol_revision = ?, control_protocol_min_peer_revision = ? WHERE id = ?')
      .run(MANAGER_CONTROL_PROTOCOL.revision, MANAGER_CONTROL_PROTOCOL.minPeerRevision, rDocker.id)
    watcher.onHeartbeat({
      runnerId: rDocker.id,
      disk: { status: 'observed', freePct: 50 },
      reclaimTargetsCount: 0,
      timestamp: BASE_TIME + 22_000,
    })
    await dispatcher.flush()
    expect(capturedEvents.filter((e) => e.event === 'runner.protocol_recovered')).toHaveLength(1)

    // Native v2 不兼容边沿去重与恢复
    const rNative = insertRunner({ name: 'r-native-proto', executorKind: 'native' })
    watcher.onNativeProtocolObserved(
      rNative.id,
      { digest: null, revision: NATIVE_CONTROL_PROTOCOL.revision + 50, minPeerRevision: NATIVE_CONTROL_PROTOCOL.revision + 50 },
      BASE_TIME + 30_000,
    )
    watcher.onNativeProtocolObserved(
      rNative.id,
      { digest: null, revision: NATIVE_CONTROL_PROTOCOL.revision + 50, minPeerRevision: NATIVE_CONTROL_PROTOCOL.revision + 50 },
      BASE_TIME + 40_000,
    )
    await dispatcher.flush()
    expect(capturedEvents.filter((e) => e.event === 'runner.protocol_incompatible' && e.runner!.id === rNative.id)).toHaveLength(1)

    watcher.onNativeProtocolObserved(
      rNative.id,
      { digest: NATIVE_CONTROL_PROTOCOL.digest, revision: NATIVE_CONTROL_PROTOCOL.revision, minPeerRevision: NATIVE_CONTROL_PROTOCOL.minPeerRevision },
      BASE_TIME + 50_000,
    )
    await dispatcher.flush()
    expect(capturedEvents.filter((e) => e.event === 'runner.protocol_recovered' && e.runner!.id === rNative.id)).toHaveLength(1)
  })

  test('A8：部署维护窗口期内抑制离线与隧道告警并复位 pending 隧道计时，超时仍离线则带原因告警', async () => {
    const start = BASE_TIME + 120_000 // 越过 90s 启动宽限期
    const runner = insertRunner({
      name: 'runner-mac-1-ios-host',
      lastHeartbeatAt: start,
      tunnelWireVersion: TUNNEL_WIRE_VERSION,
      maintenanceUntil: start + 300_000,
      maintenanceReason: '升级 runner v0.30.5',
      maintenanceStartEpoch: 3,
    })

    // 先模拟进入维护前若没有维护窗口本来会累计 tunnel pending：通知一次 deploy grace started 应清空 pending
    watcher.onRunnerDeployGraceStarted(runner.id, start)

    // 维护期内（即使最后心跳已经超过 60s 阈值且无 tunnel 连接），也不应触发 offline 或 tunnel_disconnected
    watcher.tick(start + 90_000)
    await dispatcher.flush()
    expect(capturedEvents.filter((e) => e.event === 'runner.offline' || e.event === 'runner.tunnel_disconnected')).toHaveLength(0)

    // 模拟维护窗口自然到期但进程仍未恢复上线：立刻触发带维护原因的 runner.offline
    const afterExpire = start + 301_000
    watcher.tick(afterExpire)
    await dispatcher.flush()

    const offlineAlerts = capturedEvents.filter((e) => e.event === 'runner.offline' && e.runner?.id === runner.id)
    expect(offlineAlerts).toHaveLength(1)
    expect(offlineAlerts[0]!.summary).toContain('部署维护窗口已超时仍离线')
    expect(offlineAlerts[0]!.details).toMatchObject({
      lastHeartbeatAt: start,
      maintenanceReason: '升级 runner v0.30.5',
      maintenanceExpiredAt: start + 300_000,
    })
  })

  test('A9：优雅退出宽限期内抑制离线与隧道告警，超时未恢复则按优雅退出超时触发 runner.offline', async () => {
    const start = BASE_TIME + 120_000
    const runner = insertRunner({
      name: 'runner-linux-2',
      lastHeartbeatAt: start,
      tunnelWireVersion: TUNNEL_WIRE_VERSION,
      gracefulShutdownUntil: start + 180_000,
      gracefulShutdownEpoch: 5,
    })

    // 宽限期内即使失联 120s 也不误报
    watcher.tick(start + 120_000)
    await dispatcher.flush()
    expect(capturedEvents).toHaveLength(0)

    // 宽限期过期且仍未有新心跳恢复：触发明确文案的 runner.offline
    watcher.tick(start + 181_000)
    await dispatcher.flush()

    const offlineAlerts = capturedEvents.filter((e) => e.event === 'runner.offline' && e.runner?.id === runner.id)
    expect(offlineAlerts).toHaveLength(1)
    expect(offlineAlerts[0]!.summary).toContain('优雅退出后超时未恢复')
    expect(offlineAlerts[0]!.details).toMatchObject({
      lastHeartbeatAt: start,
      gracefulShutdownExpiredAt: start + 180_000,
    })
  })
})
