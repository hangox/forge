// manager/src/lib/job-actions.ts
//
// Cancel / ForceRelease 的"推进状态机"部分——`DELETE /v1/builds/:id` 与 `DELETE /api/jobs/:id`
// 共享同一实现（docs/manager/02-API设计.md:525「语义与 DELETE /v1/builds/:id 完全一致（同一
// 实现，仅鉴权入口不同）」），force-release 同理。两个调用方唯一的差异是鉴权与归属校验——
// `/v1` 只认自己 project 名下的 job（routes/builds.ts 在调用这里之前做归属校验），`/api` 是
// admin 操作任意 job（routes/api-jobs.ts 不做归属过滤）；这层差异留在各自路由里，这个模块
// 只管"已经确认可以操作的 jobId，怎么推状态机、怎么把结果翻成响应体"。

import { loadModelSlice, persistTransition } from '../db/model-bridge.ts'
import type { AppDeps } from '../deps.ts'
import { throwJobRejection } from './job-rejection.ts'
import type { CancelActor } from '../core/model/types.ts'
import { now } from './time.ts'

export function performCancel(deps: AppDeps, jobId: string, actor: CancelActor): { status: 'canceled' | 'cancel_requested' } {
  const t = now()
  // 【Selector 选择：byJobId】跟 routes/builds.ts 原有注释同一个理由——目标 job 所属
  // (projectId,project) 的 waiting 同伴，供 handleCancel 触发 onJobTerminal 时的提升逻辑使用。
  // 🔴 第 4 参不能省（合并时两侧各改了这一行：main 更新了注释里的键名，我们加了 store 参数）：
  // 漏传 ⇒ 该 slice 的 telemetry 四字段全 null ⇒ 这条路径上的负载覆写被静默关掉。
  const before = loadModelSlice(deps.db, { kind: 'byJobId', jobId }, t, deps.telemetrySampleStore)
  const result = deps.reduce(before, { type: 'Cancel', jobId, actor })
  persistTransition(deps.db, before, result)
  // handleCancel 对"已经是 canceled"的重复取消走 idempotent 分支（accepted:true）——只有
  // "终态但不是 canceled"才会被 rejected 成 ALREADY_TERMINAL，走 throwJobRejection。
  if (!result.accepted) throwJobRejection(result, jobId)

  const updated = result.model.jobs.get(jobId)
  if (!updated) throw new Error(`performCancel: job ${jobId} 落库后 model 里找不到（persistTransition/reduce 契约被破坏）`)
  return { status: updated.status === 'canceled' ? 'canceled' : 'cancel_requested' }
}

export function performForceRelease(deps: AppDeps, jobId: string, actor: CancelActor): { status: 'canceled'; fenced: true } {
  const t = now()
  const before = loadModelSlice(deps.db, { kind: 'byJobId', jobId }, t, deps.telemetrySampleStore)
  const result = deps.reduce(before, { type: 'ForceRelease', jobId, actor })
  persistTransition(deps.db, before, result)
  // handleForceRelease 没有 idempotent 分支：uncertainSince 为空一律 rejected NOT_UNCERTAIN，
  // 已在终态则 ALREADY_TERMINAL。
  if (!result.accepted) throwJobRejection(result, jobId)

  return { status: 'canceled', fenced: true }
}
