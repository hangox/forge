// manager/src/lib/job-hide.ts
//
// 「隐藏合成测试构建」：把 CI 冒烟脚本留在生产库里的那些 job 从**展示层**拿掉。
// 起因、数据与完整设计见 docs/design/38；实现形态照 lib/runner-removal.ts（同一个形状：
// 一个事务内核定前置 → 写台账列 → 幂等不刷新审计时间）。
//
// 🔴 **它不是删除，也不影响调度**：
//   · 行、产物、日志、详情（`GET /api/jobs/:id`）、`forge pull` 全都照常可用——只从
//     **列表**（`api-jobs` 列表，机器下拉同源）与 **dashboard 统计**里消失；
//   · 调度层（`db/model-bridge.ts` 的装载器 / `lib/queue.ts` / `lib/heartbeat.ts`）
//     **绝不读**这一列。那三处的"不改"有一条独立的变异守卫（docs/design/38 §七 的 MUT-3），
//     不是靠这段注释。
//     ⚠️ **但别把这条写成"否则被隐藏那台机器上的测试构建自己就跑不了了"——那条路径不存在**
//     （独立的四个入口实测下来，`busyWithProject` / `findActiveJob` 那几处只看非终态）。
//     真实后果是「**落哪台机器变了**」：`core/model/picker.ts` 在**终态行**上做两个决策——
//     `runnerSideFailedRecently`（runner 侧失败软降级）与 `preferredRunnerId`（粘性）——
//     少看几条终态行，同一台机器就会在两条路径上被判成不同的状态。
//     ⚠️ 这里刻意写**函数名**：同一批改动里我写下的行号（`:249-271` / `:275-287`）两个区间的
//     结尾都落在下一个函数的文档注释里（真实跨度是 `:249-268` / `:275-283`），而**行号会漂**。
//     §111：引用**别的**文件的位置时优先写名字；写行号就必须带基准，且基准要能在共享历史里解析。
//     （2026-09-16 独立审查的 F8：原话结论方向对、机制写错，而"结论对"的推理没人回头查。）
//
// 🔴 **终态护栏**：只隐藏已终态的 job（判据是 `TERMINAL_STATUSES`，取自
// `core/model/types.ts`，当前 = succeeded / failed / **expired** / canceled），非终态自动跳过并报数。
// ⚠️ 别在这里手抄状态名：2026-09-16 审查发现这段注释原先漏写了 `expired`（实现是对的、注释少一个）
// ——手抄的集合迟早会和真判据分叉，写"判据是谁"比写"判据是什么"耐放。
// 依据是结构性的、不是"小心一点"：`core/model/types.ts` 的 `SLOT_OCCUPYING_STATUSES` 与
// `ACTIVE_JOB_STATUSES` **是同一个集合、且全部是非终态** ⇒ 终态 job 本来就不占槽、不参与
// 任何调度决策 ⇒ **隐藏它们对系统的影响在结构上是零**。反过来，允许隐藏一个在跑的 job 会让
// "影响为零"这个前提不再可判定（也就没有判据可依了）。
//
// 🔴 **幂等**：已隐藏的行再 hide 是 no-op，**不刷新 `hidden_at`**（同 `runner-removal.ts`
// 的 `retiredAt`）。这一列的含义是"第一次被隐藏的时刻"，被刷新就变成"最近一次 hide 命令的
// 时刻"——那是另一个字段，不是这个。
import { and, eq, inArray, isNotNull, isNull, notInArray, sql, type SQL } from 'drizzle-orm'
import { TERMINAL_STATUSES } from '../core/model/types.ts'
import type { Db } from '../db/client.ts'
import { jobs } from '../db/schema.ts'
import { ApiError } from './errors.ts'

/** 三个**可组合的筛选条件**（不是实体标记）。按 project 批量隐藏只是同一个 API 的另一个参数。 */
export type JobHideCriteria = {
  hostname?: string
  clientEndpointId?: string
  project?: string
}

/** 事务句柄的类型——跟 `lib/network-endpoints.ts` / `lib/relay-list.ts` / `db/model-bridge.ts`
 *  同一写法（`Db['transaction']` 的入参再取一次入参）。 */
type Tx = Parameters<Parameters<Db['transaction']>[0]>[0]

/** 见 schema/api.ts 的 `jobHideResult`：三个计数各自的含义与"为什么不能只报一个数"写在那里。
 *
 *  🔴 **两个入口共用这一个形状，但 `skippedNonTerminal` 的语义只在 hide 侧成立**
 *     （2026-09-16 审查 F7 补的是契约；下面第二条经 F9 更正——**上一版写的是一句事实错误**）：
 *       · `performJobHide` —— 它是真跳过：非终态行**命中条件但被终态护栏拦下**，所以报出来。
 *       · `performJobUnhide` —— 🔴 **它不是 0，别再写"结构上恒为 0"**：它的**计数**用的是
 *         **纯条件** `countWhere(tx, where, nonTerminal())`，**没有**带 `hidden_at IS NOT NULL`
 *         ⇒ 只要有非终态行命中条件，它就会 > 0。证据在树内、且是绿的：
 *         `src/__tests__/api-job-hide.test.ts` 的「unhide：恢复可见、报同一形状的三计数」里，
 *         同一条 `running` 行让 **hide 与 unhide 报出完全相同**的
 *         `{matched:3, hidden:2, skippedNonTerminal:1}`。
 *     🔴 **"影响面恒为空"与"计数恒为 0"是两件事，不能拿后者当前者写**：
 *       · 影响面确实恒为空 —— `performJobUnhide` 的 **UPDATE** 条件是
 *         `where AND hidden_at IS NOT NULL` ⇒ 非终态行**永远不会被改**（这才是 hide 侧那道
 *         终态护栏的对称面）；
 *       · 但**计数**照旧把命中条件的非终态行算进去 ⇒ 这个数**不能**反过来当证据用：
 *         既不能拿它证明"非终态也能被隐藏"，也不能拿它证明"恢复会误伤非终态"。
 *     ⇒ 判据落在 **UPDATE 的 WHERE** 上，不在计数上。
 *     共享形状是**刻意**的（两个方向对称、消费方按同一套字段解析，与 hide/unhide 共用
 *     `jobHideCriteria` 同一个理由）；真正要挡住的那个错误推理是"**原来非终态也能被隐藏、
 *     只是不许恢复**"——**那是反的**，而且会误导他去给 hide 的护栏"补一个对称的"。
 *     ⚠️ F9 的教训：**我写下"恒为 0"的时候，树里已经有一条绿的测试断言的正好相反**
 *     ——注释比测试更"敢说"，而绿的测试没有触发的理由，所以没人会去读它。 */
export type JobHideResult = {
  matched: number
  hidden: number
  skippedNonTerminal: number
}

/** 把可选条件拼成 WHERE。🔴 **空条件是错误，不是"对全表生效"**——见下面的 throw。 */
function criteriaWhere(criteria: JobHideCriteria): SQL {
  const conditions = [
    criteria.hostname !== undefined ? eq(jobs.submittedByHostname, criteria.hostname) : undefined,
    criteria.clientEndpointId !== undefined ? eq(jobs.clientEndpointId, criteria.clientEndpointId) : undefined,
    criteria.project !== undefined ? eq(jobs.project, criteria.project) : undefined,
  ].filter((cond) => cond !== undefined)

  const where = conditions.length > 0 ? and(...conditions) : undefined
  if (where === undefined) {
    // 🔴 第二道拒绝（第一道在 route 的 zod `.refine` 上）。这里刻意重复：**这个函数会被
    // 脚本和未来的调用方直接调用**，不能指望每一次都经过 HTTP 层。空条件不会有编译错、
    // 不会有类型错——它会安静地对全表生效，正是本仓库最怕的那一类。
    throw new ApiError(
      'INVALID_BODY',
      '至少要给一个筛选条件（hostname / clientEndpointId / project）；空条件等于对整张表生效，不是"全部隐藏"的意思',
    )
  }
  return where
}

function countWhere(tx: Tx, where: SQL, extra?: SQL): number {
  const full = extra === undefined ? where : and(where, extra)
  return tx.select({ n: sql<number>`count(*)` }).from(jobs).where(full).get()?.n ?? 0
}

/** 终态那一半的条件——两个入口共用，避免"隐藏按终态过滤、恢复按别的过滤"这类漂移。 */
function nonTerminal(): SQL {
  return notInArray(jobs.status, [...TERMINAL_STATUSES])
}

/**
 * 隐藏命中条件的**已终态** job。
 *
 * 返回的三个计数满足恒等式 `matched = hidden + skippedNonTerminal + 本来已隐藏的条数`
 * ——最后那一项没有单独的字段，它就是差值（幂等的 no-op）。见 schema/api.ts 的说明。
 */
export function performJobHide(db: Db, criteria: JobHideCriteria, timestamp: number): JobHideResult {
  return db.transaction((tx) => {
    const where = criteriaWhere(criteria)
    const matched = countWhere(tx, where)
    const skippedNonTerminal = countWhere(tx, where, nonTerminal())
    // `isNull(hidden_at)` 是幂等那一半：已经隐藏过的行不进这次 UPDATE ⇒ `hidden_at` 不被刷新。
    const result = tx
      .update(jobs)
      .set({ hiddenAt: timestamp })
      .where(and(where, inArray(jobs.status, [...TERMINAL_STATUSES]), isNull(jobs.hiddenAt)))
      .run()
    return { matched, hidden: result.changes, skippedNonTerminal }
  })
}

/**
 * 恢复命中条件的 job 为可见。
 *
 * ⚠️ **这一侧不需要终态护栏，而且是结构性的**：非终态的 job 永远不可能被隐藏（hide 那道护栏
 * 保证了这一点），所以"当前被隐藏"蕴含"已终态"——UPDATE 只按 `hidden_at IS NOT NULL` 过滤，
 * 不具备再犯那个错的机会。（写一个 `status IN (终态)` 在这里只是冗余，且会让人以为
 * "非终态也能被隐藏，只是不许恢复"。）
 */
export function performJobUnhide(db: Db, criteria: JobHideCriteria): JobHideResult {
  return db.transaction((tx) => {
    const where = criteriaWhere(criteria)
    const matched = countWhere(tx, where)
    const skippedNonTerminal = countWhere(tx, where, nonTerminal())
    const result = tx.update(jobs).set({ hiddenAt: null }).where(and(where, isNotNull(jobs.hiddenAt))).run()
    return { matched, hidden: result.changes, skippedNonTerminal }
  })
}
