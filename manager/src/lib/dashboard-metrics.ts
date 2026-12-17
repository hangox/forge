import type { jobs as jobsTable } from '../db/schema.ts'

const SEVEN_DAYS_MS = 7 * 24 * 60 * 60 * 1000

export const DASHBOARD_SEVEN_DAYS_MS = SEVEN_DAYS_MS

export type DashboardMetricJob = Pick<
  typeof jobsTable.$inferSelect,
  'status' | 'createdAt' | 'promotedAt' | 'allocationStats'
>

export type DashboardMetrics = {
  builds7d: number
  queuedBuilds7d: number
  queueWaitAvgMs7d: number
  queueWaitMaxMs7d: number
  queueWaitRatio7d: number
  runnerSwitches7d: number
  runnerSwitchRatio7d: number
}

/**
 * 计算管理页最近 7 天的指标。
 *
 * 排队等待与 runner 切换是两种不同的事实：有效的 promotedAt 表示 job 走过等待队列，
 * allocationStats.coldStart 只表示最终 runner 没命中原始首选 runner。
 * 当前模型没有 waitingAt，因此 canceled/expired 且从未 promoted 的历史 job 无法可靠
 * 回溯它是否曾进入等待路径；这里不把它们猜算进去。当前仍为 waiting 的 job 是现存的
 * 正向证据，所以会计入 queuedBuilds7d。
 */
export function calculateDashboardMetrics(rows: readonly DashboardMetricJob[], asOf: number): DashboardMetrics {
  const since = asOf - SEVEN_DAYS_MS
  const recentRows = rows.filter((row) => row.createdAt >= since && row.createdAt <= asOf)
  const builds7d = recentRows.length

  const isValidPromotedSample = (row: DashboardMetricJob) =>
    row.promotedAt !== null && row.promotedAt <= asOf && row.promotedAt >= row.createdAt
  const promotedRows = recentRows.filter(isValidPromotedSample)
  const queuedRows = recentRows.filter((row) => isValidPromotedSample(row) || row.status === 'waiting')
  const waitTimes = promotedRows.map((row) => row.promotedAt! - row.createdAt)
  const waitTotalMs = waitTimes.reduce((total, waitMs) => total + waitMs, 0)
  const runnerSwitches7d = recentRows.filter((row) => row.allocationStats?.coldStart === true).length

  return {
    builds7d,
    queuedBuilds7d: queuedRows.length,
    queueWaitAvgMs7d: waitTimes.length === 0 ? 0 : waitTotalMs / waitTimes.length,
    queueWaitMaxMs7d: waitTimes.length === 0 ? 0 : Math.max(...waitTimes),
    queueWaitRatio7d: builds7d === 0 ? 0 : queuedRows.length / builds7d,
    runnerSwitches7d,
    runnerSwitchRatio7d: builds7d === 0 ? 0 : runnerSwitches7d / builds7d,
  }
}
