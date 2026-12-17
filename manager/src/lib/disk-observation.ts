// manager/src/lib/disk-observation.ts
//
// 磁盘读数的四态归一化（docs/design/32 §4.3「磁盘留baseline，manager内统一，不迁回收协议」）。
//
// 【意图，先讲这个再看分支】磁盘**不改传输方式**：runner 仍走旧心跳的 `diskFreePct` /
// `diskTotalBytes`（不迁 CPU/内存那条 telemetry 通道）。但 manager 内部必须跟新信号一样区分
// 「有可信读数」与「读不出 / 没读过 / 过期」——因为磁盘下游挂着一件会**删数据**的事：
// `routes/runners.ts` 的低水位回收。
//
// 【为什么非做不可，不是洁癖】旧 wire 用 `diskFreePct=0, diskTotalBytes=0` 表示"测不出磁盘"
// （磁盘总量不可能是 0，这是既有的失败哨兵语义）。修复前那行代码把这个 0 直接喂给
// `diskDecision()` ⇒ `0 < 10` ⇒ `emergency=true, wanted=true` ⇒ 立刻返回 `reclaimTargets`
// 让 runner 去删工作区。**把"测不出"当成了"快满了"**，是真实的数据丢失风险。
//
// ⇒ 本模块的唯一职责：给任意来源的磁盘输入一个**不会把缺失伪装成数字**的规范状态。
// 消费方据此决定"能不能拿它当低水位判据"，而不是自己去猜 0 是什么意思。

import { HEARTBEAT_OFFLINE_MS } from '../core/model/reducer.ts'

/** `schema/common.ts` 的 `percentage` 值域——合法磁盘读数的定义域。 */
const MIN_FREE_PCT = 0
const MAX_FREE_PCT = 100

/**
 * 磁盘读数的规范状态（`32-runner负载感知调度设计.md` §4.3 的四行表格逐一对应）。
 *
 * 🔴 `observed` 之外的任何状态，**当前数值都必须缺席**（消费方一律拿 `null`），
 * 绝不允许把缺失压成 0 或 100 再代入判据——那会让"没数据"被公式系统性地优待或惩罚。
 */
export type DiskObservation =
  | { status: 'observed'; freePct: number }
  | { status: 'unknown'; reason: 'legacy-unmeasurable' | 'never-observed' }
  /**
   * 以前有效、但已超过陈旧期。`lastFreePct` 只供"历史值单独显示"用，**不得**拿来当当前值
   * 参与评分/回收（`32-runner负载感知调度设计.md` §4.3 原话：「不拿来冒充当前数值」）。
   *
   * `lastObservedAt` 为 `null` = 有存量读数但无法确定观测时刻（列有值而 `lastHeartbeatAt`
   * 为空）。当前写路径结构上产生不了这个形状（磁盘列与 lastHeartbeatAt 由同一次心跳写入），
   * 这里如实表达"不知道什么时候观测的"，而不是编一个时间戳出来。
   */
  | { status: 'stale'; lastFreePct: number; lastObservedAt: number | null }

function isValidFreePct(value: number): boolean {
  return Number.isFinite(value) && value >= MIN_FREE_PCT && value <= MAX_FREE_PCT
}

/**
 * 心跳边界：**刚刚到达**的 wire 读数（`HeartbeatRequest.diskFreePct` / `diskTotalBytes`）。
 *
 * 这次读数就是最新的一次，所以本函数只会产出 `observed` / `unknown`，不会产出 `stale`
 * 分支——但消费方仍要按全部三态处理，不要假设"心跳来的必然新鲜"（那是调用方的假设，
 * 不是本函数的契约）。
 *
 * ⚠️ **`freePct=0` 且 `totalBytes>0` 是真实满盘，必须原样保留为 `observed`**——"所有 0 都当
 * 错误"是这条线上另一类要防的懒判据（会把真的满了的机器从低水位判断里静默摘掉）。
 * 判别哨兵的**唯一**依据是 `totalBytes`，不是 `freePct`。
 */
export function normalizeHeartbeatDisk(freePct: number, totalBytes: number): DiskObservation {
  if (totalBytes <= 0) return { status: 'unknown', reason: 'legacy-unmeasurable' }
  // 值域外的读数只可能来自旧代码/手工写库（wire 侧 `percentage` 已保证 [0,100]）。跟哨兵同属
  // "存量、不可信读数"，归入同一 reason，不再新造一个文档表格里没有的状态。
  if (!isValidFreePct(freePct)) return { status: 'unknown', reason: 'legacy-unmeasurable' }
  return { status: 'observed', freePct }
}

/**
 * 持久化边界：从 `runners` 行的磁盘列重建状态（`db/model-bridge.ts` 投影 Model 时用）。
 *
 * 【陈旧期为什么不另设一个窗口】磁盘随心跳到达，"这台机器最近有没有心跳"就是它天然的新鲜度
 * 判据 ⇒ **复用 `online` 字段已经在用的同一个 `HEARTBEAT_OFFLINE_MS`（3× 心跳间隔）**。
 * 发明第二个阈值只会多一处将来会漂的常量，且会让"在线但磁盘显示过期"这种自相矛盾的
 * 组合在界面上出现。
 */
export function normalizeStoredDisk(
  row: { diskFreePct: number | null; diskTotalBytes: number | null; lastHeartbeatAt: number | null },
  now: number,
): DiskObservation {
  // 两列由同一次心跳一起写、一起置 NULL（下面的写路径保证），所以"有一个为空"就等于
  // "注册后还没收到过磁盘读数"。不默认 100%、不当最空。
  if (row.diskFreePct === null || row.diskTotalBytes === null) {
    return { status: 'unknown', reason: 'never-observed' }
  }
  // 存量哨兵行：本修复之前写下的 `total=0`（那时还没把假 0 抹成 NULL）。
  if (row.diskTotalBytes <= 0) return { status: 'unknown', reason: 'legacy-unmeasurable' }
  if (!isValidFreePct(row.diskFreePct)) return { status: 'unknown', reason: 'legacy-unmeasurable' }
  // ⚠️ 【**陈旧磁盘值不参与调度覆写，这件事今天是由 `online` 过滤保证的，不是由这一支保证的**】
  // `picker.ts` 的 `onlineRunners()` 会先按 `lastHeartbeatAt` 与下面**同一个**
  // `HEARTBEAT_OFFLINE_MS` 把陈旧 runner 整个排除出候选，**根本轮不到读 diskFreePct**；
  // 展示侧的 `api-runners.ts` 又是直接读原始列、不走本函数。
  // ⇒ 这一支是**纵深防御**：万一将来 online 判据放宽、或出现一条不经过 picker 的消费路径，
  // 它是最后一道。**它不是可以删掉的死代码**——"今天不承重"和"没用"是两回事。
  if (row.lastHeartbeatAt === null || now - row.lastHeartbeatAt > HEARTBEAT_OFFLINE_MS) {
    return { status: 'stale', lastFreePct: row.diskFreePct, lastObservedAt: row.lastHeartbeatAt }
  }
  return { status: 'observed', freePct: row.diskFreePct }
}

/**
 * `runners` 表两个磁盘列的投影（**写路径**，`routes/runners.ts` 心跳用）。
 *
 * 非 `observed` ⇒ **两列一起 NULL**。合成一个函数而不是让调用点各写一个三元，是因为"只把
 * freePct 抹成 NULL、却把 total 原样写下去"会留下一个自相矛盾的行（有一列、没另一列），
 * 而那种行会被 `normalizeStoredDisk` 归成 `never-observed`——**看起来是"没读过"，
 * 实际是"读到了但写坏了"**，两种成因在库里同形。让两列只能一起写，这个形态就写不出来。
 */
export function storedDiskColumns(
  observation: DiskObservation,
  reportedTotalBytes: number,
): { diskFreePct: number | null; diskTotal: number | null } {
  return observation.status === 'observed'
    ? { diskFreePct: observation.freePct, diskTotal: reportedTotalBytes }
    : { diskFreePct: null, diskTotal: null }
}

/**
 * 「当前可信读数」的唯一出口：`observed` 之外**一律 `null`**（**读路径**，`db/model-bridge.ts`
 * 投影 Model 用）。
 *
 * 【这条规则的落点，如实列举——别以为它只有一处】"非 observed ⇒ 缺席"在代码里由三个地方
 * 共同保证，改任何一个都要同时想着另外两个：
 *
 *   1. 本函数（读路径：Model 的 `diskFreePct`）；
 *   2. `storedDiskColumns`（写路径：DB 两列）；
 *   3. `routes/runners.ts` 回收门里的 `disk.status === 'observed' ? ... : NO_DISK_DECISION`
 *      ——那一处没法复用上面两个（它要的是"做不做决定"，不是"投影成什么值"）。
 *
 * 它们的存在意义是**让调用点没有第二种形态可写**：`?? 100` 那种乐观回退之所以能长出来，
 * 正是因为"把缺失投影成一个数字"散落在各调用点，谁都能顺手补一个默认值（§67：同一个动作有
 * N 个调用点时，先让它们没有第二种形态可写）。所以新增消费方时请复用这三个落点，
 * 不要自己再写第四个 `status === 'observed' ? ... : ...`。
 */
export function observedFreePct(observation: DiskObservation): number | null {
  return observation.status === 'observed' ? observation.freePct : null
}
