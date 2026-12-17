// manager/web/src/lib/disk.test.ts
//
// 固定磁盘观测的两个关键显示语义：`(0, 0)` 是未知，`(0, 正数)` 是真实 0% 空闲。

import { describe, expect, test } from 'vitest'
import { diskBarState } from './disk.ts'

describe('diskBarState', () => {
  test('(0, 0) 显示未知，不显示磁盘已满', () => {
    expect(diskBarState(0, 0)).toEqual({ kind: 'unknown' })
  })

  test('(0, 正数) 保留真实 0% 磁盘已满状态', () => {
    expect(diskBarState(0, 1)).toEqual({ kind: 'known', level: 'critical', freePct: 0 })
  })

  test('缺少总容量时也显示未知', () => {
    expect(diskBarState(5, null)).toEqual({ kind: 'unknown' })
  })
})
