import { revokeRunnerEndpoints } from './network-endpoints.ts'
// 管理页移除runner：一个事务内核定前置、标记退役、撤销接入资料。
// 不删除任何job历史，不远程删除机器文件，也不把bootstrap权限当成runner token。
import { and, eq, isNotNull, isNull, notInArray, or } from 'drizzle-orm'
import type { Db } from '../db/client.ts'
import { jobs, nativeJobs, networkChallenges, runners, tokens, workspaces } from '../db/schema.ts'
import { TERMINAL_STATUSES } from '../core/model/types.ts'
import { ApiError } from './errors.ts'
import { runnerRemovalBlocker } from './runner-removal-policy.ts'

export function removeRunner(db: Db, runnerId: string, timestamp: number, confirmFreshHeartbeat: boolean): void {
  db.transaction((tx) => {
    const runner = tx.select().from(runners).where(eq(runners.id, runnerId)).get()
    if (!runner) throw new ApiError('NOT_FOUND', 'runner不存在')
    if (runner.retiredAt !== null) return // 重复请求幂等，不刷新退役审计时间

    const activeJobs = tx.select({ id: jobs.id }).from(jobs).where(and(
      eq(jobs.runnerId, runnerId),
      notInArray(jobs.status, [...TERMINAL_STATUSES]),
    )).all()
    // native的终态词表与v1不同；失败且fence尚未确认也不能视为可移除。
    const activeNative = tx.select({ id: nativeJobs.id }).from(nativeJobs).where(and(
      or(eq(nativeJobs.runnerId, runnerId), eq(nativeJobs.requestedRunnerId, runnerId)),
      or(
        notInArray(nativeJobs.status, ['succeeded', 'failed', 'canceled']),
        and(eq(nativeJobs.errorCode, 'RUNNER_ENV_CHANGED'), isNotNull(nativeJobs.executionId), isNull(nativeJobs.fenceAckAt)),
      ),
    )).all()
    const blocker = runnerRemovalBlocker({
      state: runner.state,
      lastHeartbeatAt: runner.lastHeartbeatAt,
      activeJobCount: activeJobs.length + activeNative.length,
    }, timestamp, confirmFreshHeartbeat)
    if (blocker === 'not_disabled') throw new ApiError('WRONG_STATE', '移除前必须先禁用runner；确认心跳不能绕过此前置')
    if (blocker === 'active_jobs') {
      throw new ApiError('WRONG_STATE', `runner仍关联活跃任务或未确认清理（v1=${activeJobs.length}，native=${activeNative.length}），不能移除`)
    }
    if (blocker === 'fresh_heartbeat') {
      throw new ApiError('WRONG_STATE', 'runner心跳仍新鲜，请先停止服务；若确实要移除在线机器，必须额外确认心跳风险')
    }

    // 保留runner行与原外键，历史读取继续使用唯一身份来源。
    tx.delete(networkChallenges).where(and(eq(networkChallenges.entityKind, 'runner'), eq(networkChallenges.entityId, runnerId))).run()
    revokeRunnerEndpoints(tx, runnerId, timestamp)
    tx.update(tokens).set({ revokedAt: timestamp }).where(and(eq(tokens.kind, 'runner'), eq(tokens.runnerId, runnerId), isNull(tokens.revokedAt))).run()
    // 仅清不可再调度的workspace登记，不访问或清除远端磁盘内容。
    tx.delete(workspaces).where(eq(workspaces.runnerId, runnerId)).run()
    tx.update(runners).set({ retiredAt: timestamp, state: 'disabled', stateChangeReason: runner.stateChangeReason ?? '管理员移除runner' }).where(eq(runners.id, runnerId)).run()
  })
}
