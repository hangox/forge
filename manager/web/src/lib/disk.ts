// manager/web/src/lib/disk.ts
//
// 管理页只负责解释 API 返回的原始磁盘观测：总容量缺失或为 0 时，百分比没有判别力，
// 必须显示为未知；总容量为正时，0% 才是真实的磁盘已满。

export type DiskLevel = 'ok' | 'warn' | 'critical'

export type DiskBarState =
  | { kind: 'unknown' }
  | { kind: 'known'; level: DiskLevel; freePct: number }

/**
 * 将管理页收到的原始磁盘观测转换为展示状态。
 *
 * 【2026-09-11 合并后更新】API 侧**已经**走四态归一化（`manager/src/routes/api-runners.ts`）：
 * 未知（含旧 `(0, 0)` 哨兵、从未观测）不会以 0% 的形式到达这里，陈旧则带最后已知值到达。
 * ⇒ 这里对 `totalBytes <= 0` / null 的判断**降级为纵深防御**，不是唯一的拦阻点；保留它是因为
 * "渲染层不把测不出说成磁盘已满"这条不变量值得两端各守一次。
 * ⚠️ 原文写"API 仍保留原始值"——那是 main 过渡期实现的形态，A1 裁决统一到四态后**已不成立**：
 * 新发生的哨兵按 §4.3 落 NULL，DB 与 API 都不再保留原始值。
 */
export function diskBarState(freePct: number | null, totalBytes: number | null): DiskBarState {
  if (freePct === null || totalBytes === null || totalBytes <= 0) return { kind: 'unknown' }
  if (freePct > 25) return { kind: 'known', level: 'ok', freePct }
  if (freePct >= 10) return { kind: 'known', level: 'warn', freePct }
  return { kind: 'known', level: 'critical', freePct }
}
