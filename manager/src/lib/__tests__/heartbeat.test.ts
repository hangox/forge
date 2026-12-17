// manager/src/lib/__tests__/heartbeat.test.ts
//
// 磁盘观测失败时，manager 必须把它与真实低磁盘区分开：失败不触发回收，
// 真实的 0%（总容量为正）仍保留 emergency/wanted 语义。
//
// 【合并记录】本文件原由 main 09-09（`2f01414`）创建，针对它的过渡期实现
// （`effectiveDiskFreePct` + 可空 `diskDecision`）断言。按 A1 裁决把实现统一到四态
// （`lib/disk-observation.ts` + 数字入参的 `diskDecision` + `NO_DISK_DECISION`）后，
// **断言的行为一条没少**，只是改成走新入口——保留这个文件而不是删掉，是因为它覆盖的
// "失败 ≠ 满盘"正是这次两条线各自独立修的那个缺陷。

import { describe, expect, test } from 'vitest'
import { diskDecision, NO_DISK_DECISION } from '../heartbeat.ts'
import { normalizeHeartbeatDisk, observedFreePct } from '../disk-observation.ts'

/** 心跳读数 → 当前可信百分比（非 Observed 恒 null），一次写完免得各用例重复展开。 */
function currentPct(freePct: number, totalBytes: number): number | null {
  return observedFreePct(normalizeHeartbeatDisk(freePct, totalBytes))
}

describe('磁盘观测消费', () => {
  test('总容量为 0 时，任意百分比都归一化为未知', () => {
    expect(currentPct(0, 0)).toBeNull()
    expect(currentPct(5, 0)).toBeNull()
  })

  test('总容量为正时保留真实百分比，包括真实 0%', () => {
    expect(currentPct(0, 1)).toBe(0)
    expect(currentPct(42, 1)).toBe(42)
  })

  test('未知磁盘观测不触发 emergency 或 workspace 回收', () => {
    // 哨兵 (0, 0) 在门这一侧的产物：不紧急、不回收（回收门的 `else` 分支就是这个常量）。
    expect(NO_DISK_DECISION).toEqual({ emergency: false, wanted: false })
  })

  test('真实 0%（总容量为正）仍触发 emergency 和 workspace 回收', () => {
    const pct = currentPct(0, 1)
    expect(pct).toBe(0)
    expect(diskDecision(pct as number)).toEqual({ emergency: true, wanted: true })
  })
})
