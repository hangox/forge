// manager/src/lib/queue.ts
//
// workspaceQueuePosition / runnerQueuePosition / etaSeconds 的推导查询——manager/01
// 「queue_position 与 eta 的推导（不落库）」原样照抄成 drizzle 查询。这些值不进 Model
// （状态机不关心"第几个"，只关心状态怎么迁移），所以不走 reduce()，HTTP 层直接查库。
//
// 🔴 本文件里所有读 `jobs` 的查询都【不】过滤 `jobs.hiddenAt`（全仓只有三处读它：
// `routes/api-jobs.ts` 的列表、`routes/api-dashboard.ts` 的统计、`routes/api-projects.ts`
// 的工程维度构建计数——三处都是展示层）。
// **调度/排队口径必须照常看见全部 job**。⚠️ **2026-09-16 审查 F8 更正**：原文那句"抹掉它会让
// 被隐藏那台机器上的测试构建自己就跑不了"**不存在**那条路径。本文件里两支要**分开说**：
//   · `workspaceQueuePosition` / `runnerQueuePosition`（排队位次）**只取非终态** ⇒ 加过滤是
//     no-op（排队位次与 hidden 结构上无关，被隐藏的行永远是终态行）；
//   · 🔴 `medianDurationForWaiting` / `medianDurationForRunner` 的 **ETA 样本经 `sampleDurations`
//     按 `status='succeeded'` 取行——它读的就是终态行** ⇒ 加过滤会改变中位数、样本不足
//     `MIN_SAMPLES` 时还会让 ETA 直接变 `null`。**是估计值变了，不是"跑不了"。**
//     ✅ 这一支**已有测试覆盖**（2026-09-16 F10 补上）：`src/lib/__tests__/queue-project-key.test.ts`
//     里**两条**用例——窄档（按 `(runnerId, projectId, project)` 取样本）与 **wide 退化档**
//     （窄档 < `MIN_SAMPLES` 时退到"该 runner 全部成功构建的中位数"）。⚠️ **wide 那条不是凑数量**：
//     窄档不足是**新工程头几次构建的常态**，那时 wide 是唯一的 ETA 来源（`lib/build-snapshot.ts`
//     与 `routes/builds.ts` 都调这一支），被过滤就**静默变 `null`**、界面不再显示 ETA 且不报错。
//     两条各自做过单独变异：只过滤窄档 ⇒ 红在窄档那条；**只过滤 wide ⇒ 红在 wide 那条**
//     （"补这条之前是 0 红"这一格是**审查实测**的，不是我测的——我这次只测了"补完能红"）。
//     它在这之前整支是**已知缺口**（审查实测加过滤 0 红）。
//     ⚠️ **仍未覆盖的一格（刻意不补）**：**窄档与 wide 都不足 `MIN_SAMPLES` ⇒ 返回 `null`** 那条
//     路里涉及 hidden 的形状（夹具要**恰好 2 条可见 + 1 条被隐藏**才卡到边界）。生产可达性低，
//     所以团队决定不补用例——但**它是"没覆盖"，不是"等价重写"**：读到这里的下一个人别以为这一支全绿。
//     ——⚠️ 别把这段当防线，拦住你的是那两条测试。
// ⚠️ **本文件里刻意写函数名、不写行号**：上一版这几处写的是 `:59-66` / `:78` / `:106` / `:125`
// / `:133`，提交后**五处里四处不落在它声称的那一行**（只有 `:133` 恰好是 ETA 那行的过滤器）
// ——因为那次提交自己就给本文件加了注释块、把行号推了 2–5 行。§111：引用**本文件**的位置写性质
// 或名字，行号只对不会动的东西成立。
// 想"顺手统一一下过滤逻辑"的：不要。见 `lib/job-hide.ts` 文件头与 docs/design/38 §5.4。
// ⚠️ 拦住这个写法的是一条会红的测试，不是这段注释。
//
// 【ETA 的两个使用场景，公式细节 01 篇原文只写了 waiting 一种，这里按同一套道理推广到 queued】
// 01 篇："waiting 阶段的 eta 用同一组样本，乘以 workspaceQueuePosition + 1（还要算上自己前面
// 那个正在跑的）"。queued 阶段（已经在某个 runner 上排队，见 postReady 响应）没有单独给公式，
// 这里按相同道理处理：乘数换成 runnerQueuePosition + 1。waiting 阶段还没选定 runner，样本
// 只能按 project 取（不筛 runner_id）；queued/ready 阶段 runner 已定，样本按
// (runnerId,project) 取，不足 3 条时退化到只筛 runnerId（01 篇写的"该 runner 全部
// 成功构建的中位数"）。身份模型改造（决策 2）：队列维度从旧 (device,project) 收敛为 project，
// projectId 由查询参数显式带入，防止同名 project 跨租户混算。

import { and, desc, eq, inArray, lt, or, sql, type SQL } from 'drizzle-orm'
import type { Db } from '../db/client.ts'
import { jobs as jobsTable } from '../db/schema.ts'
import { ACTIVE_JOB_STATUSES } from '../core/model/types.ts'

const MIN_SAMPLES = 3
const SAMPLE_LIMIT = 10

function median(values: number[]): number | null {
  if (values.length === 0) return null
  const sorted = [...values].sort((a, b) => a - b)
  const mid = Math.floor(sorted.length / 2)
  return sorted.length % 2 === 0 ? (sorted[mid - 1]! + sorted[mid]!) / 2 : sorted[mid]!
}

/**
 * ① workspaceQueuePosition（01 篇 SQL①）：同 project 前面还有几个。
 *
 * 🔴 2026-09-04（A2）：归属键从「project 名字」改成 `(projectId, project)` 复合键，形态照
 * `model-bridge.ts` 的 `loadDeviceProjectJobsAndForeignSlotHolders`（同一个缺陷的先行修复）。
 * `jobs.project` 存的是名字，而迁移 0017 之后 `projects_name` 唯一索引只约束 `state='active'`
 * 的行 ⇒ 「归档一个项目再用同一个名字重建」是活路径，会留下两行 `projects` 同名不同 id。
 * 只按名字数位次 = 把已归档项目（= 别的租户）的活跃 job 算进"我前面排了几个"，进而把 ETA
 * 一起抬高；不报错、只是数字不对。`projectId` 由调用方从鉴权结果传入（`projectAuth` 已解出）。
 */
export function workspaceQueuePosition(
  db: Db,
  projectId: string,
  project: string,
  myCreatedAt: number,
): number {
  const activeStatuses = [...ACTIVE_JOB_STATUSES]
  const row = db
    .select({ n: sql<number>`count(*)` })
    .from(jobsTable)
    .where(
      and(
        eq(jobsTable.projectId, projectId),
        eq(jobsTable.project, project),
        or(
          inArray(jobsTable.status, activeStatuses),
          and(eq(jobsTable.status, 'waiting'), lt(jobsTable.createdAt, myCreatedAt)),
        ),
      ),
    )
    .get()
  return row?.n ?? 0
}

/** ② runnerQueuePosition（01 篇 SQL②）：同 runner 上比我早 ready 的 queued job 数。 */
export function runnerQueuePosition(db: Db, runnerId: string, myReadyAt: number): number {
  const row = db
    .select({ n: sql<number>`count(*)` })
    .from(jobsTable)
    .where(and(eq(jobsTable.runnerId, runnerId), eq(jobsTable.status, 'queued'), lt(jobsTable.readyAt, myReadyAt)))
    .get()
  return row?.n ?? 0
}

function sampleDurations(db: Db, where: SQL | undefined): number[] {
  const rows = db
    .select({ startedAt: jobsTable.startedAt, finishedAt: jobsTable.finishedAt })
    .from(jobsTable)
    .where(where)
    .orderBy(desc(jobsTable.finishedAt))
    .limit(SAMPLE_LIMIT)
    .all()
  return rows
    .filter((r): r is { startedAt: number; finishedAt: number } => r.startedAt !== null && r.finishedAt !== null)
    .map((r) => r.finishedAt - r.startedAt)
}

/**
 * waiting 阶段的 eta 中位耗时（毫秒）：还没有 runner，样本按 project 取。
 * 🔴 2026-09-04（A2）：样本键同 `workspaceQueuePosition`——按 `(projectId, project)`，
 * 否则同名重建后新租户的 ETA 会被**上一个租户的历史耗时**抬高（数字看着合理，无处可查）。
 */
export function medianDurationForWaiting(db: Db, projectId: string, project: string): number | null {
  const durations = sampleDurations(
    db,
    and(
      eq(jobsTable.projectId, projectId),
      eq(jobsTable.project, project),
      eq(jobsTable.status, 'succeeded'),
    ),
  )
  if (durations.length < MIN_SAMPLES) return null
  return median(durations)
}

/**
 * queued/ready 阶段的 eta 中位耗时（毫秒）：runner 已定，(runner,project) 样本不足 3 条退化到全 runner。
 * 🔴 2026-09-04（A2）：窄样本按 `(projectId, project)`。⚠️ **退化那一档（`wide`）刻意不带
 * project 维度**——它是"该 runner 全部成功构建的中位数"（01 篇原文），跨租户混着算是有意的，
 * 不要把复合键"顺手"补上去：那会让窄档不足 3 条时直接没有 ETA，改变的是既有语义。
 */
export function medianDurationForRunner(db: Db, runnerId: string, projectId: string, project: string): number | null {
  const narrow = sampleDurations(
    db,
    and(
      eq(jobsTable.runnerId, runnerId),
      eq(jobsTable.projectId, projectId),
      eq(jobsTable.project, project),
      eq(jobsTable.status, 'succeeded'),
    ),
  )
  if (narrow.length >= MIN_SAMPLES) return median(narrow)

  const wide = sampleDurations(db, and(eq(jobsTable.runnerId, runnerId), eq(jobsTable.status, 'succeeded')))
  if (wide.length < MIN_SAMPLES) return null
  return median(wide)
}

export function etaSecondsFromMedian(medianMs: number | null, position: number): number | null {
  if (medianMs === null) return null
  return Math.round((medianMs / 1000) * (position + 1))
}
