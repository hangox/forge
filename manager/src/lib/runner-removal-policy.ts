// 移除不是禁用：先满足可逆的 disabled 前置，再核对服务端任务与心跳。
// confirmFreshHeartbeat 只确认心跳这一项，不能绕过禁用或活跃任务守卫。
import { HEARTBEAT_OFFLINE_MS } from '../core/model/reducer.ts'

export interface RunnerRemovalFacts {
  state: 'active' | 'disabled'
  lastHeartbeatAt: number | null
  activeJobCount: number
}

export type RunnerRemovalBlocker = 'not_disabled' | 'active_jobs' | 'fresh_heartbeat'

export function runnerRemovalBlocker(
  facts: RunnerRemovalFacts,
  now: number,
  confirmFreshHeartbeat = false,
): RunnerRemovalBlocker | null {
  if (facts.state !== 'disabled') return 'not_disabled'
  if (facts.activeJobCount > 0) return 'active_jobs'
  // 不使用 online：disabled 机器的 online 恒 false，却仍可能持续发心跳。
  // 将未来时间戳同样视为新鲜，不能让时钟偏差绕过确认。
  if (!confirmFreshHeartbeat && facts.lastHeartbeatAt !== null && now - facts.lastHeartbeatAt <= HEARTBEAT_OFFLINE_MS) {
    return 'fresh_heartbeat'
  }
  return null
}
