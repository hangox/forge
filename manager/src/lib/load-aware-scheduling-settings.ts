// manager/src/lib/load-aware-scheduling-settings.ts
//
// 负载感知调度设置的进程内投影：settings 表是持久化真相源，调度读取这里的内存值，
// 不在每次决策时查库；管理 API 修改时先写库，再同步这个实例，做到热切换且不需要重启 manager。

import { eq } from 'drizzle-orm'
import type { Db } from '../db/client.ts'
import { settings } from '../db/schema.ts'
import { now } from './time.ts'

export const LOAD_AWARE_SCHEDULING_SETTING_KEY = 'loadAwareSchedulingEnabled'
export const LOAD_AWARE_SCHEDULING_THRESHOLD_KEY = 'loadAwareSchedulingThreshold'

function parseEnabled(value: string): boolean {
  if (value === 'true') return true
  if (value === 'false') return false
  throw new Error(
    `settings.${LOAD_AWARE_SCHEDULING_SETTING_KEY} 的值无效：期望 "true" 或 "false"，实际为 ${JSON.stringify(value)}`,
  )
}

function parseThreshold(value: string): number {
  const parsed = Number(value)
  if (!Number.isFinite(parsed) || parsed <= 0) {
    throw new Error(
      `settings.${LOAD_AWARE_SCHEDULING_THRESHOLD_KEY} 的值无效：期望正数，实际为 ${JSON.stringify(value)}`,
    )
  }
  return parsed
}

export interface LoadAwareSchedulingSettingsPatch {
  enabled?: boolean
  threshold?: number
}

export class LoadAwareSchedulingSettings {
  private readonly db: Db
  enabled: boolean
  threshold: number

  constructor(db: Db) {
    this.db = db
    const rows = db
      .select({ key: settings.key, value: settings.value })
      .from(settings)
      .where(eq(settings.key, LOAD_AWARE_SCHEDULING_SETTING_KEY))
      .all()
    const thresholdRow = db
      .select({ value: settings.value })
      .from(settings)
      .where(eq(settings.key, LOAD_AWARE_SCHEDULING_THRESHOLD_KEY))
      .get()
    const enabledRow = rows[0]
    if (!enabledRow) throw new Error(`缺少 settings.${LOAD_AWARE_SCHEDULING_SETTING_KEY} 种子行，拒绝启动`)
    if (!thresholdRow) throw new Error(`缺少 settings.${LOAD_AWARE_SCHEDULING_THRESHOLD_KEY} 种子行，拒绝启动`)
    this.enabled = parseEnabled(enabledRow.value)
    this.threshold = parseThreshold(thresholdRow.value)
  }

  set(patch: LoadAwareSchedulingSettingsPatch): void {
    if (patch.enabled === undefined && patch.threshold === undefined) {
      throw new Error('负载感知调度设置至少需要一个字段')
    }
    const timestamp = now()
    if (patch.threshold !== undefined && (!Number.isFinite(patch.threshold) || patch.threshold <= 0)) {
      throw new Error('负载感知调度 threshold 必须是正数')
    }
    const updates: Array<{ key: string; value: string }> = []
    if (patch.enabled !== undefined) updates.push({ key: LOAD_AWARE_SCHEDULING_SETTING_KEY, value: String(patch.enabled) })
    if (patch.threshold !== undefined) updates.push({ key: LOAD_AWARE_SCHEDULING_THRESHOLD_KEY, value: String(patch.threshold) })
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
    if (patch.enabled !== undefined) this.enabled = patch.enabled
    if (patch.threshold !== undefined) this.threshold = patch.threshold
  }

  setEnabled(enabled: boolean): void {
    this.set({ enabled })
  }
}
