// manager/src/routes/api-dashboard.ts —— GET /api/dashboard
//
// 一次请求给足首页数据（docs/manager/02-API设计.md 第三组）。时间窗口以 job.createdAt
// 为准，排队等待与 runner 切换必须分开统计：
//   - queuedBuilds7d：有 promotedAt，或当前仍为 waiting 的 job 数；
//   - queueWaitAvg/MaxMs7d：有 promotedAt 的 job 的 promotedAt-createdAt；
//   - runnerSwitches7d：allocationStats.coldStart=true，表示最终 runner 未命中原始首选 runner，
//     不是“job 曾经等待”。
//   - successRate7d：finishedAt 落在最近 7 天窗口内、终态是 succeeded/failed 的 job 里，
//     succeeded 的占比——用完成时间衡量（"这周完成的构建里有多少成功"），分母不含
//     canceled/expired（那两种不代表"构建本身失败"，纳入会稀释这个指标的信号）。
// 这条解释已经报过 team-lead（见 #39 沟通记录），实现先按此落地。

import { and, desc, gte, inArray, isNull, sql } from 'drizzle-orm'
import { Hono } from 'hono'
import type { AppDeps } from '../deps.ts'
import { jobs as jobsTable } from '../db/schema.ts'
import { SLOT_OCCUPYING_STATUSES } from '../core/model/types.ts'
import { jobRowToSummary } from '../lib/job-summary.ts'
import { calculateDashboardMetrics, DASHBOARD_SEVEN_DAYS_MS } from '../lib/dashboard-metrics.ts'
import { sessionAuth, type SessionVariables } from '../middleware/session-auth.ts'
import { now } from '../lib/time.ts'

const RECENT_JOBS_LIMIT = 10

export function apiDashboardRoute(deps: AppDeps) {
  const { db, config } = deps
  const app = new Hono<{ Variables: SessionVariables }>()

  app.get('/', sessionAuth(db, config), (c) => {
    const currentTime = now()
    const since = currentTime - DASHBOARD_SEVEN_DAYS_MS

    // ── 被隐藏的 job（docs/design/38 §5.4）不去污染这三处统计/列表 ──────────────────
    // 它们全是**展示层**读数，而合成测试构建（那台测试机每跑一次 CI 就留一条，其中 38%
    // 是故意失败的）恰恰会把读数拉偏——成功率那一处被污染得最重。
    // 🔴 **下面那个"正在运行"卡片刻意【不】加这个过滤**，理由见它的注释。
    // ⚠️ 全仓只有三处读 `hidden_at`：这里、`api-jobs.ts` 的列表、`api-projects.ts` 的
    // 工程维度构建计数。调度层（`db/model-bridge.ts`
    // 的全表扫 / `lib/queue.ts` / `lib/heartbeat.ts`）**绝不**加——见那些位置各自的注释。
    const visible = isNull(jobsTable.hiddenAt)

    // 仅选 calculateDashboardMetrics 所需的 4 个窄列，避免把 7 天全部大 JSON（config/command/artifactsResult）拉进内存。
    const submitted7d = db
      .select({
        status: jobsTable.status,
        createdAt: jobsTable.createdAt,
        promotedAt: jobsTable.promotedAt,
        allocationStats: jobsTable.allocationStats,
      })
      .from(jobsTable)
      .where(and(gte(jobsTable.createdAt, since), visible))
      .all()
    const metrics = calculateDashboardMetrics(submitted7d, currentTime)

    // SQL 直接聚合 7 天成功数与终态总数，走 jobs_finished_status_idx(status, finished_at) 覆盖聚合，免全量行回表拉取。
    const finishedAgg = db
      .select({
        total: sql<number>`count(*)`,
        succeeded: sql<number>`coalesce(sum(case when ${jobsTable.status} = 'succeeded' then 1 else 0 end), 0)`,
      })
      .from(jobsTable)
      .where(and(gte(jobsTable.finishedAt, since), inArray(jobsTable.status, ['succeeded', 'failed']), visible))
      .get()
    const totalFinished7d = finishedAgg?.total ?? 0
    const succeeded7d = finishedAgg?.succeeded ?? 0
    const successRate7d = totalFinished7d === 0 ? 0 : succeeded7d / totalFinished7d

    // 「正在运行」卡片 = 占槽位的活跃 job（口径与系统权威定义同源：SLOT_OCCUPYING_STATUSES，
    // 六个状态——leased/syncing/ready/queued/assigned/running）。⚠️ 这里**刻意不手写状态子集**：
    // 2026-08-28 真机实测这张卡曾用 ['running','assigned'] 手写子集，导致一条 syncing 的
    // job 挂在"最近构建"列表里、卡片却显示"0 active / 当前空闲"——而这张卡恰好是"有没有
    // 活跃构建"最显眼的入口（§53 事故的教训就是"这个判断必须查 manager 侧"，结果 manager
    // 侧自己给的答案是错的）。集合从 types.ts import，SLOT_OCCUPYING_STATUSES 将来变化时
    // 这里自动跟上；回归测试（api-main-path）直接断言两者一致，手抄子集会当场红。
    //
    // 🔴 **这里【不】加 `hidden_at IS NULL`，也不要"顺手统一一下过滤逻辑"**：这个查询按
    // SLOT_OCCUPYING_STATUSES 查，而那六个状态**全是非终态**，`hidden_at` 只可能出现在终态
    // 行上（`lib/job-hide.ts` 的终态护栏是结构性的）⇒ **它命中的行不可能是 hidden，加了是
    // 纯冗余**。冗余在这里不是无害的：它会让读代码的人以为"活跃 job 也能被隐藏"，进而去
    // `db/model-bridge.ts` 那边"对齐"——那一对齐就真把调度弄坏了。⚠️ **2026-09-16 审查 F8 更正**：
    // 原文写的后果是"被隐藏那台机器上的测试构建自己就跑不了了"，**那条路径不存在**；真实后果是
    // 「**落哪台机器变了**」。理由的单一出处见 `db/schema.ts` 的 `hiddenAt` 列注释。
    const runningRows = db
      .select()
      .from(jobsTable)
      .where(inArray(jobsTable.status, [...SLOT_OCCUPYING_STATUSES]))
      .orderBy(desc(jobsTable.startedAt))
      .all()

    // 展示层的第三处（同属"不去污染读数"那一类）：首页「最近构建」列表——它是用户打开首页
    // 第一眼看到的东西，合成构建混在里面正是这次要修的现象本身（38 号 §一）。
    const recentRows = db
      .select()
      .from(jobsTable)
      .where(visible)
      .orderBy(desc(jobsTable.createdAt), desc(jobsTable.id))
      .limit(RECENT_JOBS_LIMIT)
      .all()

    return c.json({
      metrics: { ...metrics, successRate7d },
      runningJobs: runningRows.map(jobRowToSummary),
      recentJobs: recentRows.map(jobRowToSummary),
    })
  })

  return app
}
