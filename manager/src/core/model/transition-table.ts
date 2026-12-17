// manager/src/core/model/transition-table.ts
//
// docs/testing/02-状态机模型测试.md §2「合法迁移矩阵」的数据化版本。
// reducer.ts 不直接消费这张表做分支（各状态的迁移逻辑各有各的前置条件校验，
// 用一张通用表反而丢失语义），这张表是**独立的文档化断言**：
// __tests__/transitions.test.ts / invalid-transitions.test.ts 用它做覆盖率核对——
// 证明"reducer 实际接受的边"与"文档写定的边"完全一致，一条不多一条不少。
//
// `self` 视为 `to === from` 的合法边（幂等/续租）；`new` 代表"新建 job"的虚拟起点，
// 不是任何已有 job 的 from 状态。

import type { JobStatus } from './types.ts'
import { JOB_STATUSES } from './types.ts'

export const NEW_JOB = '__new__' as const
export type TransitionFrom = JobStatus | typeof NEW_JOB

const raw: Record<TransitionFrom, JobStatus[]> = {
  [NEW_JOB]: ['waiting', 'leased'],
  waiting: ['leased', 'canceled'],
  leased: ['syncing', 'ready', 'expired', 'canceled'],
  syncing: ['syncing', 'ready', 'expired', 'canceled'],
  ready: ['queued'],
  queued: ['assigned', 'canceled'],
  assigned: ['assigned', 'running', 'failed', 'canceled'],
  running: ['running', 'succeeded', 'failed', 'canceled'],
  succeeded: ['succeeded'],
  failed: ['failed'],
  expired: ['expired'],
  canceled: ['canceled'],
}

/** from -> 合法 to 集合。 */
export const LEGAL_TRANSITIONS: ReadonlyMap<TransitionFrom, ReadonlySet<JobStatus>> = new Map(
  Object.entries(raw).map(([from, tos]) => [from as TransitionFrom, new Set(tos)]),
)

export function isLegalTransition(from: TransitionFrom, to: JobStatus): boolean {
  return LEGAL_TRANSITIONS.get(from)?.has(to) ?? false
}

/** 全部 (from, to) 组合，用于生成 11×11（含 NEW_JOB 行）穷举测试。 */
export function allTransitionPairs(): { from: TransitionFrom; to: JobStatus }[] {
  const froms: TransitionFrom[] = [NEW_JOB, ...JOB_STATUSES]
  const pairs: { from: TransitionFrom; to: JobStatus }[] = []
  for (const from of froms) {
    for (const to of JOB_STATUSES) {
      pairs.push({ from, to })
    }
  }
  return pairs
}
