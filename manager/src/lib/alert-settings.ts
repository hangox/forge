// manager/src/lib/alert-settings.ts
//
// Runner 告警阈值与外部链接的进程内热投影（对齐 load-aware-scheduling-settings.ts 模式）：
// settings 表是持久化真相源，巡检与通知读取这里的内存值，管理 API PATCH 写库后同步更新
// 本实例，立即影响下一次 15s 巡检与心跳判定，无需重启 manager。

import { eq } from 'drizzle-orm'
import type { Db } from '../db/client.ts'
import { settings } from '../db/schema.ts'
import { DISK_EMERGENCY_PCT } from './constants.ts'
import { now } from './time.ts'

export const ALERT_OFFLINE_THRESHOLD_SECONDS_KEY = 'alertOfflineThresholdSeconds'
export const ALERT_TUNNEL_THRESHOLD_SECONDS_KEY = 'alertTunnelThresholdSeconds'
export const ALERT_DISK_RECOVERY_PCT_KEY = 'alertDiskRecoveryPct'
export const MANAGER_PUBLIC_URL_KEY = 'managerPublicUrl'

export const MIN_OFFLINE_THRESHOLD_SECONDS = 30
export const MAX_OFFLINE_THRESHOLD_SECONDS = 3600
export const MIN_TUNNEL_THRESHOLD_SECONDS = 15
export const MAX_TUNNEL_THRESHOLD_SECONDS = 3600
export const MAX_DISK_RECOVERY_PCT = 90

function parseOfflineThresholdSeconds(value: string): number {
  const parsed = Number(value)
  if (!Number.isInteger(parsed) || parsed < MIN_OFFLINE_THRESHOLD_SECONDS || parsed > MAX_OFFLINE_THRESHOLD_SECONDS) {
    throw new Error(
      `settings.${ALERT_OFFLINE_THRESHOLD_SECONDS_KEY} 的值无效：期望 ${MIN_OFFLINE_THRESHOLD_SECONDS}~${MAX_OFFLINE_THRESHOLD_SECONDS} 的整数，实际为 ${JSON.stringify(value)}`,
    )
  }
  return parsed
}

function parseTunnelThresholdSeconds(value: string): number {
  const parsed = Number(value)
  if (!Number.isInteger(parsed) || parsed < MIN_TUNNEL_THRESHOLD_SECONDS || parsed > MAX_TUNNEL_THRESHOLD_SECONDS) {
    throw new Error(
      `settings.${ALERT_TUNNEL_THRESHOLD_SECONDS_KEY} 的值无效：期望 ${MIN_TUNNEL_THRESHOLD_SECONDS}~${MAX_TUNNEL_THRESHOLD_SECONDS} 的整数，实际为 ${JSON.stringify(value)}`,
    )
  }
  return parsed
}

function parseDiskRecoveryPct(value: string): number {
  const parsed = Number(value)
  if (!Number.isFinite(parsed) || parsed <= DISK_EMERGENCY_PCT || parsed > MAX_DISK_RECOVERY_PCT) {
    throw new Error(
      `settings.${ALERT_DISK_RECOVERY_PCT_KEY} 的值无效：期望 (${DISK_EMERGENCY_PCT}, ${MAX_DISK_RECOVERY_PCT}] 区间内的数字，实际为 ${JSON.stringify(value)}`,
    )
  }
  return parsed
}

export function normalizeManagerPublicUrl(value: string): string {
  const trimmed = value.trim()
  if (trimmed === '') return ''
  let parsed: URL
  try {
    parsed = new URL(trimmed)
  } catch {
    throw new Error(`managerPublicUrl 不是合法 URL：${JSON.stringify(value)}`)
  }
  if (parsed.protocol !== 'http:' && parsed.protocol !== 'https:') {
    throw new Error(`managerPublicUrl 只允许 http/https 协议：${parsed.protocol}`)
  }
  if (parsed.username || parsed.password) {
    throw new Error('managerPublicUrl 不允许包含用户名或密码')
  }
  return trimmed.replace(/\/+$/, '')
}

export interface AlertSettingsSnapshot {
  offlineThresholdSeconds: number
  tunnelThresholdSeconds: number
  diskRecoveryPct: number
  managerPublicUrl: string
}

export interface AlertSettingsPatch {
  offlineThresholdSeconds?: number
  tunnelThresholdSeconds?: number
  diskRecoveryPct?: number
  managerPublicUrl?: string
}

export class AlertSettings {
  private readonly db: Db
  offlineThresholdSeconds: number
  tunnelThresholdSeconds: number
  diskRecoveryPct: number
  managerPublicUrl: string

  constructor(db: Db) {
    this.db = db
    const readRequired = (key: string): string => {
      const row = db.select({ value: settings.value }).from(settings).where(eq(settings.key, key)).get()
      if (!row) throw new Error(`缺少 settings.${key} 种子行，拒绝启动`)
      return row.value
    }

    this.offlineThresholdSeconds = parseOfflineThresholdSeconds(readRequired(ALERT_OFFLINE_THRESHOLD_SECONDS_KEY))
    this.tunnelThresholdSeconds = parseTunnelThresholdSeconds(readRequired(ALERT_TUNNEL_THRESHOLD_SECONDS_KEY))
    this.diskRecoveryPct = parseDiskRecoveryPct(readRequired(ALERT_DISK_RECOVERY_PCT_KEY))
    this.managerPublicUrl = normalizeManagerPublicUrl(readRequired(MANAGER_PUBLIC_URL_KEY))
  }

  snapshot(): AlertSettingsSnapshot {
    return {
      offlineThresholdSeconds: this.offlineThresholdSeconds,
      tunnelThresholdSeconds: this.tunnelThresholdSeconds,
      diskRecoveryPct: this.diskRecoveryPct,
      managerPublicUrl: this.managerPublicUrl,
    }
  }

  runnerDetailUrl(runnerId: string): string | null {
    if (!this.managerPublicUrl) return null
    return `${this.managerPublicUrl}/runners/${encodeURIComponent(runnerId)}`
  }

  subscribeUrl(): string | null {
    if (!this.managerPublicUrl) return null
    return `${this.managerPublicUrl}/subscribe`
  }

  set(patch: AlertSettingsPatch): AlertSettingsSnapshot {
    if (
      patch.offlineThresholdSeconds === undefined &&
      patch.tunnelThresholdSeconds === undefined &&
      patch.diskRecoveryPct === undefined &&
      patch.managerPublicUrl === undefined
    ) {
      throw new Error('告警设置至少需要一个字段')
    }

    const nextOffline =
      patch.offlineThresholdSeconds !== undefined
        ? parseOfflineThresholdSeconds(String(patch.offlineThresholdSeconds))
        : this.offlineThresholdSeconds
    const nextTunnel =
      patch.tunnelThresholdSeconds !== undefined
        ? parseTunnelThresholdSeconds(String(patch.tunnelThresholdSeconds))
        : this.tunnelThresholdSeconds
    const nextDiskRecovery =
      patch.diskRecoveryPct !== undefined
        ? parseDiskRecoveryPct(String(patch.diskRecoveryPct))
        : this.diskRecoveryPct
    const nextPublicUrl =
      patch.managerPublicUrl !== undefined ? normalizeManagerPublicUrl(patch.managerPublicUrl) : this.managerPublicUrl

    const updates: Array<{ key: string; value: string }> = []
    if (patch.offlineThresholdSeconds !== undefined) {
      updates.push({ key: ALERT_OFFLINE_THRESHOLD_SECONDS_KEY, value: String(nextOffline) })
    }
    if (patch.tunnelThresholdSeconds !== undefined) {
      updates.push({ key: ALERT_TUNNEL_THRESHOLD_SECONDS_KEY, value: String(nextTunnel) })
    }
    if (patch.diskRecoveryPct !== undefined) {
      updates.push({ key: ALERT_DISK_RECOVERY_PCT_KEY, value: String(nextDiskRecovery) })
    }
    if (patch.managerPublicUrl !== undefined) {
      updates.push({ key: MANAGER_PUBLIC_URL_KEY, value: nextPublicUrl })
    }

    const timestamp = now()
    this.db.transaction((tx) => {
      for (const update of updates) {
        const result = tx
          .update(settings)
          .set({ value: update.value, updatedAt: timestamp })
          .where(eq(settings.key, update.key))
          .run()
        if (result.changes !== 1) throw new Error(`更新 settings.${update.key} 失败：目标行不存在`)
      }
    })

    this.offlineThresholdSeconds = nextOffline
    this.tunnelThresholdSeconds = nextTunnel
    this.diskRecoveryPct = nextDiskRecovery
    this.managerPublicUrl = nextPublicUrl
    return this.snapshot()
  }
}
