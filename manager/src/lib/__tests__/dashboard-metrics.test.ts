import { describe, expect, test } from 'vitest'
import { calculateDashboardMetrics, DASHBOARD_SEVEN_DAYS_MS, type DashboardMetricJob } from '../dashboard-metrics.ts'

const AS_OF = 1_000_000_000

function job(overrides: Partial<DashboardMetricJob> = {}): DashboardMetricJob {
  return {
    status: 'succeeded',
    createdAt: AS_OF - 1_000,
    promotedAt: null,
    allocationStats: null,
    ...overrides,
  }
}

describe('calculateDashboardMetrics', () => {
  test('coldStart=true 但没有 promotedAt，不计入 queuedBuilds7d', () => {
    const result = calculateDashboardMetrics([
      job({ allocationStats: { sticky: false, coldStart: true, candidateCount: 1 } }),
    ], AS_OF)

    expect(result.queuedBuilds7d).toBe(0)
    expect(result.runnerSwitches7d).toBe(1)
  })

  test('promotedAt 有值时计入排队，并正确计算等待时长', () => {
    const result = calculateDashboardMetrics([
      job({ createdAt: AS_OF - 5_000, promotedAt: AS_OF - 2_000 }),
      job({ createdAt: AS_OF - 8_000, promotedAt: AS_OF - 4_000 }),
    ], AS_OF)

    expect(result.queuedBuilds7d).toBe(2)
    expect(result.queueWaitAvgMs7d).toBe(3_500)
    expect(result.queueWaitMaxMs7d).toBe(4_000)
  })

  test('当前仍为 waiting 的 job 计入 queuedBuilds7d', () => {
    const result = calculateDashboardMetrics([job({ status: 'waiting' })], AS_OF)

    expect(result.queuedBuilds7d).toBe(1)
    expect(result.queueWaitAvgMs7d).toBe(0)
    expect(result.queueWaitMaxMs7d).toBe(0)
  })

  test('负等待和未来 promotedAt 都不是有效 promoted 样本', () => {
    const result = calculateDashboardMetrics([
      job({ createdAt: AS_OF - 5_000, promotedAt: AS_OF - 6_000 }),
      job({ createdAt: AS_OF - 5_000, promotedAt: AS_OF + 1 }),
    ], AS_OF)

    expect(result.queuedBuilds7d).toBe(0)
    expect(result.queueWaitAvgMs7d).toBe(0)
    expect(result.queueWaitMaxMs7d).toBe(0)
  })

  test('真实生产形状：12 个等待样本与 125 个 runner 切换样本分别统计', () => {
    const rows = [
      ...Array.from({ length: 12 }, (_, index) => job({
        createdAt: AS_OF - index - 1,
        promotedAt: AS_OF - index,
        allocationStats: { sticky: true, coldStart: false, candidateCount: 1 },
      })),
      ...Array.from({ length: 125 }, (_, index) => job({
        createdAt: AS_OF - 100 - index,
        allocationStats: { sticky: false, coldStart: true, candidateCount: 1 },
      })),
    ]

    const result = calculateDashboardMetrics(rows, AS_OF)

    expect(result.builds7d).toBe(137)
    expect(result.queuedBuilds7d).toBe(12)
    expect(result.queueWaitRatio7d).toBe(12 / 137)
    expect(result.runnerSwitches7d).toBe(125)
    expect(result.runnerSwitchRatio7d).toBe(125 / 137)
  })

  test('7 天窗口包含左边界、不包含更早记录和未来记录', () => {
    const result = calculateDashboardMetrics([
      job({ createdAt: AS_OF - DASHBOARD_SEVEN_DAYS_MS, status: 'waiting' }),
      job({ createdAt: AS_OF - DASHBOARD_SEVEN_DAYS_MS - 1, status: 'waiting' }),
      job({ createdAt: AS_OF + 1, status: 'waiting' }),
    ], AS_OF)

    expect(result.builds7d).toBe(1)
    expect(result.queuedBuilds7d).toBe(1)
  })

  test('零分母和无 promoted 样本时相关指标为 0', () => {
    const result = calculateDashboardMetrics([], AS_OF)

    expect(result).toMatchObject({
      builds7d: 0,
      queuedBuilds7d: 0,
      queueWaitAvgMs7d: 0,
      queueWaitMaxMs7d: 0,
      queueWaitRatio7d: 0,
      runnerSwitches7d: 0,
      runnerSwitchRatio7d: 0,
    })
  })
})
