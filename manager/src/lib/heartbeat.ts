// manager/src/lib/heartbeat.ts
//
// POST /v1/runners/heartbeat 响应体里"状态机管不到"的那部分——cancelJobIds/reclaimTargets/
// activeReservations 都不是 Job/Runner 状态迁移，是心跳这一刻现查现算的台账信息（docs/manager/03
// 「水位回收的决策侧」「取消与 fence」）。B5 对账（epoch/execution 存活判断）已经在 reducer.ts
// 的 handleHeartbeat 里做了，这里只管响应体剩下的字段。
//
// 🔴 本文件里所有读 `jobs` 的查询都【不】过滤 `jobs.hiddenAt`（全仓只有三处读它：
// `routes/api-jobs.ts` 的列表、`routes/api-dashboard.ts` 的统计、`routes/api-projects.ts`
// 的工程维度构建计数——三处都是展示层）。
// 🔴 **本文件的三处 job 查询全部只取非终态**（`pendingCancels` 的 `assigned`/`running` +
// `cancelRequested`、`activeReservationsFor` 与 `pickLruWorkspaces` 里的 `ACTIVE_JOB_STATUSES`）
// ⇒ 它们**结构上不可能命中 hidden**，加过滤是纯冗余。⚠️ 注意它是**"等价重写"级的冗余**，
// 不是"少了一层防线"：**任何由 hide/unhide 产生的可达状态都改不了这三个查询的结果**
// ⇒ 那一处 mutation **没有可红的用例**，而这是**正确的绿**（§107 第 ③ 种假绿）。
// ⚠️ 冗余在这里不是无害的（与 `routes/api-dashboard.ts` 那个「正在运行」卡片**同一条理由**）：
// 它会让读代码的人以为"活跃 job 也能被隐藏"，进而去真正会读终态行的地方"对齐"。
// ⚠️ **2026-09-16 审查 F8 更正**：原文写的"被隐藏那台机器上的测试构建自己就跑不了了"**不存在**
// 那条路径（`busyWithProject` / `findActiveJob` 都只看非终态）；真实后果是「**落哪台机器变了**」，
// 理由的单一出处见 `db/schema.ts` 的 `hiddenAt` 列注释。见 `lib/job-hide.ts` 文件头与 38 号 §5.4。
// ⚠️ 拦住"顺手统一一下"的**在本文件这一支不是测试**（上面那条：没有可红的用例），只有这段注释
// 与上面那条同族理由；而在**真正会变**的那几支（`lib/queue.ts` 的 ETA 样本、`model-bridge.ts`
// 的装载器）拦住你的才是会红的测试——那两句别混用，混了就会以为这里也有一层网。
// ⚠️ **本文件里刻意写函数名、不写行号**：上一版这几处写的是 `:37` / `:58` / `:125`，
// 提交后**三处全部不落在它声称的那一行**（`:37`、`:125` 是空行，`:58` 是参数表）
// ——因为那次提交自己就给本文件加了注释块、把行号推了 2–5 行。§111：引用**本文件**的位置写性质。
//
// 【T9 已知简化，已经过 reviewer/team-lead 复核】
//   - releasedReservations 字段已删除（评审后的设计变更，见 docs/runner/02-API设计.md「续期：
//     随心跳对账，不设独立 endpoint」）：activeReservations 是全量列表，"在列表里的续期，
//     不在列表里的直接清除"——不需要一个专门的释放通知字段，也就不存在"待通知释放"表这个
//     设计缺口（原先的顾虑已经不成立）。activeReservationsFor 是独立查询、不从 byRunnerId
//     的 slice 派生，这条依赖关系必须保持，否则全量语义会不完整。
//   - activeReservations[].expiresAt 用 RESERVATION_TTL_MS 常量（30 分钟，docs/runner/02:175,199
//     的权威值，见 constants.ts）。
//   - markRunnerUnschedulable（磁盘 emergency 时把 runner 从调度候选里排除）没有实现：
//     那要改 core/model/picker.ts 的 defaultPickRunner，是 T4 冻结评审过的代码，T9 的
//     endpoint 清单没有把"调度候选排除逻辑"列进来，改它超出这批次范围，已汇报给 team-lead。

import { and, asc, eq, inArray, isNotNull, isNull, lt } from 'drizzle-orm'
import type { Db } from '../db/client.ts'
import { jobs as jobsTable, workspaces as workspacesTable } from '../db/schema.ts'
import { ACTIVE_JOB_STATUSES } from '../core/model/types.ts'
import { DISK_EMERGENCY_PCT, DISK_RECLAIM_WANTED_PCT, RESERVATION_TTL_MS, WORKSPACE_MIN_AGE_MS } from './constants.ts'

/** cancelJobIds 的真相源（manager/03「取消与 fence」）：现算，不维护内存队列，重启即恢复。 */
export function pendingCancels(db: Db, runnerId: string): string[] {
  const rows = db
    .select({ id: jobsTable.id })
    .from(jobsTable)
    .where(
      and(
        eq(jobsTable.runnerId, runnerId),
        inArray(jobsTable.status, ['assigned', 'running']),
        isNotNull(jobsTable.cancelRequestedAt),
        isNull(jobsTable.cancelAckAt),
      ),
    )
    .all()
  return rows.map((r) => r.id)
}

/** activeReservations：该 runner 上仍占槽且带 reservation 的 job，续一次期（心跳周期内有效）。 */
export function activeReservationsFor(
  db: Db,
  runnerId: string,
  now: number,
): { reservationId: string; expiresAt: number }[] {
  const rows = db
    .select({ reservationId: jobsTable.reservationId })
    .from(jobsTable)
    .where(and(eq(jobsTable.runnerId, runnerId), inArray(jobsTable.status, [...ACTIVE_JOB_STATUSES])))
    .all()
  return rows
    .filter((r): r is { reservationId: string } => r.reservationId !== null)
    .map((r) => ({ reservationId: r.reservationId, expiresAt: now + RESERVATION_TTL_MS }))
}

export interface DiskDecision {
  emergency: boolean
  wanted: boolean
}

/**
 * 低水位判定：只回答"这个**已知**读数该不该触发回收"。
 *
 * 🔴 入参收窄为 `number`，是因为"这个读数可不可信"不归它管——那一步由
 * `lib/disk-observation.ts` 的 `normalizeHeartbeatDisk` / `normalizeStoredDisk` 在**调用点之前**
 * 判完（四态：observed / unknown×2 / stale），不可信的一律不落到这里。
 *
 * 【合并记录】main 在 09-09（`2f01414`/`5b5d455`）曾独立发现同一个"哨兵误触发回收"缺陷，
 * 并给出过渡期实现：`effectiveDiskFreePct` 在消费侧归一化、`diskDecision` 收 `number | null`
 * 自带一道门、`compareDiskFreePctDescending` 让未知值"判平"。本分支的 T6（docs/design/32
 * §4.3）是同一问题的四态终态实现——**而 main 那段代码自己的注释就写着"退出条件：接入
 * ok/failed/unsupported/stale 四态后删除这个过渡判断"**，所以本次合并按该退出条件演进：
 * 删掉那三个过渡函数，判定权统一交给 `disk-observation.ts`。两处独立发现同一个缺陷这件事
 * 如实记录在此，不抹掉。
 */
export function diskDecision(diskFreePct: number): DiskDecision {
  return { emergency: diskFreePct < DISK_EMERGENCY_PCT, wanted: diskFreePct < DISK_RECLAIM_WANTED_PCT }
}

/**
 * 没有可信磁盘读数（`DiskObservation` 非 `observed`）时的判定：**不紧急、不回收**。
 *
 * 为什么需要一个显式常量、而不是让调用点各写一遍 `{ emergency: false, wanted: false }`：
 * 这是"数据缺失不触发删数据"这条安全规则唯一的落点（`routes/runners.ts` 的心跳回收门）。
 * 抽成一个具名值，是为了让"缺失该走哪条路"只有一种写法，且读代码的人一眼看到的是
 * "没有读数 ⇒ 不做决定"，而不是两个 `false` 字面量（§67）。
 */
export const NO_DISK_DECISION: DiskDecision = { emergency: false, wanted: false }

/**
 * pickLruWorkspaces（manager/03）：LRU 排序，排除有活跃 job 的 workspace，minAge 24h 保护。
 *
 * 🔴 2026-09-04（A2）：「这个 workspace 忙不忙」的判据从「project 名字」改成
 * `(projectId, project)` 复合键（同 `lib/queue.ts` 与 `model-bridge.ts` 那处先行修复）。
 * 迁移 0017 之后同名重建是活路径 ⇒ 只按名字判忙，会把**另一个租户**（归档项目的同名新租户）
 * 的活跃 job 当成本 workspace 在跑，于是这台机器的磁盘该回收却安静地不回收——
 * 现象是"水位一直下不去"，不是报错。`w.projectId` 就在同一个循环体里（下面 push 的就是它）。
 */
export function pickLruWorkspaces(
  db: Db,
  runnerId: string,
  now: number,
): { projectId: string; project: string; workspaceTag: string }[] {
  const candidates = db
    .select()
    .from(workspacesTable)
    .where(and(eq(workspacesTable.runnerId, runnerId), lt(workspacesTable.lastBuildAt, now - WORKSPACE_MIN_AGE_MS)))
    .orderBy(asc(workspacesTable.lastBuildAt))
    .all()

  if (candidates.length === 0) return []

  // 单次查询全部非终态任务的 (projectId, project)，替代按候选循环的 N+1 点查。
  // 使用嵌套 Map 避免字符串拼接分隔符冲突（同 model-bridge.ts:510）。
  const activeRows = db
    .select({ projectId: jobsTable.projectId, project: jobsTable.project })
    .from(jobsTable)
    .where(inArray(jobsTable.status, [...ACTIVE_JOB_STATUSES]))
    .all()
  const activeProjects = new Map<string, Set<string>>()
  for (const row of activeRows) {
    let projects = activeProjects.get(row.projectId)
    if (!projects) {
      projects = new Set()
      activeProjects.set(row.projectId, projects)
    }
    projects.add(row.project)
  }

  const result: { projectId: string; project: string; workspaceTag: string }[] = []
  for (const w of candidates) {
    const active = activeProjects.get(w.projectId)?.has(w.project) ?? false
    // workspaceTag 必须带上：workspace 是按 tag 分片的（ws/{projectId}/{project}/{tag}/src），
    // 不带 tag 的话 runner 只能退回"无 tag"路径，而那个目录在真机上根本不存在
    // （runner-linux-2 实测：2.0G 全在带 tag 的分片里）⇒ 回收会安静地删一个不存在的目录。
    if (!active) result.push({ projectId: w.projectId, project: w.project, workspaceTag: w.workspaceTag })
  }
  return result
}
