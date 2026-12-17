// manager/src/lib/job-rejection.ts
//
// reduce() 的 rejected code 是状态机命名空间的 code（JOB_NOT_FOUND/WRONG_STATE/...，见
// core/model/types.ts），HTTP 层要把它们翻成协议错误码 + status。多数是直译，但有一个不能
// 直译的地方：RenewLease/Ready 在 WRONG_STATE 里"吞掉"了一种更具体的原因——job 在这次
// reduce() 内部先被 runLazyChecks 判成 leaseExpired，再因为已经不是 leased/syncing 被
// handleRenewLease/handleReady 拒绝，两次都报 WRONG_STATE。但 docs/manager/02-API设计.md
// 明确要求这种情况回 410 LEASE_EXPIRED，不是 409 WRONG_STATE——这是协议层面更具体的信息，
// 值得从"拒绝之后 job 的当前状态是不是 expired"这个信号里剥出来，而不是让 client 收到一个
// 笼统的 409 自己猜。

import { ApiError } from './errors.ts'
import type { JobId, TransitionResult } from '../core/model/types.ts'

export function throwJobRejection(result: TransitionResult, jobId: JobId): never {
  const code = result.code

  if (code === 'JOB_NOT_FOUND') throw new ApiError('JOB_NOT_FOUND')

  if (code === 'WRONG_STATE') {
    // result.model 在 rejected 分支上是 runLazyChecks 跑完之后的模型（不是原始 before）——
    // lazy expiration 的副作用即使在这次 transition 本身被拒绝时也已经生效并会被持久化
    // （db/model-bridge.ts persistTransition 的 diff 逻辑与 reduce() 是否 accept 无关）。
    const current = result.model.jobs.get(jobId)
    if (current?.status === 'expired') throw new ApiError('LEASE_EXPIRED')
    throw new ApiError('WRONG_STATE')
  }

  if (code === 'RESERVATION_REQUIRED') throw new ApiError('RESERVATION_REQUIRED')
  if (code === 'RESERVATION_MISMATCH') throw new ApiError('RESERVATION_MISMATCH')
  if (code === 'WRONG_RUNNER') throw new ApiError('WRONG_RUNNER')
  if (code === 'ALREADY_TERMINAL') throw new ApiError('ALREADY_TERMINAL')
  if (code === 'NOT_UNCERTAIN') throw new ApiError('NOT_UNCERTAIN')

  // 未预期的 reducer code（比如新加了事件类型但没同步这里）：不静默吞掉，报 500 更诚实。
  throw new Error(`throwJobRejection: 未处理的 reducer 拒绝码 "${code}"（jobId=${jobId}）`)
}
