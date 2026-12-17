// manager/src/lib/__tests__/disk-observation.test.ts
//
// T6（docs/design/32 §4.3）磁盘四态归一化的分支覆盖。
//
// 【为什么每个分支都要单独钉】这张状态机下游挂着"删工作区"这个不可逆动作，而它的四种输入在
// 数值上高度相似——`total=0` 和 `freePct=0` 都带一个 0，`never-observed` 和 `legacy-unmeasurable`
// 都表示"没有可用数值"。**把任意两个分支写反，输出仍然是一个结构完全正常的状态**，不会报错、
// 不会崩，只会在某台机器上静默地删掉不该删的东西或漏掉该删的。⇒ 每条分支一条用例。

import { describe, expect, test } from 'vitest'
import { normalizeHeartbeatDisk, normalizeStoredDisk, observedFreePct } from '../disk-observation.ts'
import { HEARTBEAT_OFFLINE_MS } from '../../core/model/reducer.ts'

describe('normalizeHeartbeatDisk —— 心跳边界（刚到的 wire 读数）', () => {
  test('freePct=0 且 totalBytes>0 ⇒ Observed(0)：真实满盘必须保留，判据是 total 不是 freePct', () => {
    expect(normalizeHeartbeatDisk(0, 1_000_000)).toEqual({ status: 'observed', freePct: 0 })
  })

  test('常见合法读数 ⇒ Observed，值原样透传', () => {
    expect(normalizeHeartbeatDisk(5, 1_000_000)).toEqual({ status: 'observed', freePct: 5 })
    expect(normalizeHeartbeatDisk(100, 1_000_000)).toEqual({ status: 'observed', freePct: 100 })
  })

  test('🔴 totalBytes=0 ⇒ Unknown(legacy-unmeasurable)：旧失败哨兵，不是"0% 空闲"', () => {
    expect(normalizeHeartbeatDisk(0, 0)).toEqual({ status: 'unknown', reason: 'legacy-unmeasurable' })
  })

  test('🔴 totalBytes=0 时即使 freePct 看着正常，也仍是哨兵（判据只有 total 一个）', () => {
    expect(normalizeHeartbeatDisk(50, 0)).toEqual({ status: 'unknown', reason: 'legacy-unmeasurable' })
  })

  test('值域外的读数 ⇒ Unknown（wire 侧已被 percentage 挡住，这里防手工写库/未来漂移）', () => {
    expect(normalizeHeartbeatDisk(101, 1_000_000)).toEqual({ status: 'unknown', reason: 'legacy-unmeasurable' })
    expect(normalizeHeartbeatDisk(-1, 1_000_000)).toEqual({ status: 'unknown', reason: 'legacy-unmeasurable' })
    expect(normalizeHeartbeatDisk(Number.NaN, 1_000_000)).toEqual({ status: 'unknown', reason: 'legacy-unmeasurable' })
    expect(normalizeHeartbeatDisk(Number.POSITIVE_INFINITY, 1_000_000)).toEqual({ status: 'unknown', reason: 'legacy-unmeasurable' })
  })
})

describe('normalizeStoredDisk —— 持久化边界（从 runners 行重建）', () => {
  const fresh = { diskFreePct: 30, diskTotalBytes: 1_000_000, lastHeartbeatAt: 1_000 }
  const at = (t: number) => ({ ...fresh, lastHeartbeatAt: t })

  test('注册后尚无磁盘记录（两列皆 null）⇒ Unknown(never-observed)', () => {
    expect(normalizeStoredDisk({ diskFreePct: null, diskTotalBytes: null, lastHeartbeatAt: null }, 1_000)).toEqual({
      status: 'unknown',
      reason: 'never-observed',
    })
  })

  test('只有一列有值（理论不可达的残缺行）也归 never-observed，不当成有读数', () => {
    expect(normalizeStoredDisk({ diskFreePct: 30, diskTotalBytes: null, lastHeartbeatAt: 1_000 }, 1_000)).toEqual({
      status: 'unknown',
      reason: 'never-observed',
    })
    expect(normalizeStoredDisk({ diskFreePct: null, diskTotalBytes: 1_000_000, lastHeartbeatAt: 1_000 }, 1_000)).toEqual({
      status: 'unknown',
      reason: 'never-observed',
    })
  })

  test('🔴 存量哨兵行（total=0，本修复前写下的）⇒ Unknown(legacy-unmeasurable)，不是 Observed(0)', () => {
    expect(normalizeStoredDisk({ diskFreePct: 0, diskTotalBytes: 0, lastHeartbeatAt: 1_000 }, 1_000)).toEqual({
      status: 'unknown',
      reason: 'legacy-unmeasurable',
    })
  })

  // 存量侧的第二道守卫（值域）。它与心跳侧的那条**是两条独立的判断**：删掉任意一条，只靠另一条
  // 都拦不住这个形状（reviewer 变异验证：删掉存量侧这条，18/18 全绿 ⇒ 必须有本条用例）。
  // 今天不可达（wire 层 percentage 已限死 [0,100]，写路径又把非法值写 NULL），留它是防
  // "有人手工写库"和"未来某条新写路径绕过归一化"这两种情形。
  test.each([
    ['低于下界', -5],
    ['高于上界', 101],
  ])('存量行读数越界（%s）⇒ Unknown，不放行非法读数', (_label, freePct) => {
    expect(normalizeStoredDisk({ diskFreePct: freePct, diskTotalBytes: 1_000_000, lastHeartbeatAt: 1_000 }, 1_000)).toEqual({
      status: 'unknown',
      reason: 'legacy-unmeasurable',
    })
  })

  test('freePct=0 且 total>0 的存量行 ⇒ Observed(0)（跟哨兵行只差 total，必须分得开）', () => {
    expect(normalizeStoredDisk({ diskFreePct: 0, diskTotalBytes: 1_000_000, lastHeartbeatAt: 1_000 }, 1_000)).toEqual({
      status: 'observed',
      freePct: 0,
    })
  })

  test('心跳新鲜 ⇒ Observed；陈旧期边界含等号（与 online 字段同一阈值）', () => {
    expect(normalizeStoredDisk(at(1_000), 1_000)).toEqual({ status: 'observed', freePct: 30 })
    expect(normalizeStoredDisk(at(1_000), 1_000 + HEARTBEAT_OFFLINE_MS)).toEqual({ status: 'observed', freePct: 30 })
    expect(normalizeStoredDisk(at(1_000), 1_000 + HEARTBEAT_OFFLINE_MS + 1)).toEqual({
      status: 'stale',
      lastFreePct: 30,
      lastObservedAt: 1_000,
    })
  })

  test('有存量读数但 lastHeartbeatAt 缺失 ⇒ Stale 且 lastObservedAt 为 null（不编时间戳）', () => {
    expect(normalizeStoredDisk({ diskFreePct: 30, diskTotalBytes: 1_000_000, lastHeartbeatAt: null }, 1_000)).toEqual({
      status: 'stale',
      lastFreePct: 30,
      lastObservedAt: null,
    })
  })
})

describe('observedFreePct —— "非 observed 一律缺席"的唯一出口', () => {
  test('Observed 返回数字，0 也不例外', () => {
    expect(observedFreePct({ status: 'observed', freePct: 0 })).toBe(0)
    expect(observedFreePct({ status: 'observed', freePct: 42 })).toBe(42)
  })

  test('Unknown / Stale 一律 null——即使 Stale 手上有历史值', () => {
    expect(observedFreePct({ status: 'unknown', reason: 'never-observed' })).toBeNull()
    expect(observedFreePct({ status: 'unknown', reason: 'legacy-unmeasurable' })).toBeNull()
    expect(observedFreePct({ status: 'stale', lastFreePct: 30, lastObservedAt: 1_000 })).toBeNull()
  })
})
