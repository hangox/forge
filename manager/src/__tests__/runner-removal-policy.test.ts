import { describe, expect, test } from 'vitest'
import { HEARTBEAT_OFFLINE_MS } from '../core/model/reducer.ts'
import { runnerRemovalBlocker, type RunnerRemovalFacts } from '../lib/runner-removal-policy.ts'

const NOW = 2_000_000
const idle: RunnerRemovalFacts = { state: 'disabled', lastHeartbeatAt: NOW - HEARTBEAT_OFFLINE_MS - 1, activeJobCount: 0 }

describe('runner移除的三道独立守卫', () => {
  test('禁用且空闲且心跳已过期时允许，不能实现成永远拒绝', () => {
    expect(runnerRemovalBlocker(idle, NOW)).toBeNull()
  })
  test('active必须先禁用，即使确认新鲜心跳也不放行', () => {
    expect(runnerRemovalBlocker({ ...idle, state: 'active' }, NOW)).toBe('not_disabled')
    expect(runnerRemovalBlocker({ ...idle, state: 'active' }, NOW, true)).toBe('not_disabled')
    expect(runnerRemovalBlocker(idle, NOW, true)).toBeNull()
  })
  test.each([1, 2])('有%d个关联活跃任务必须拒绝，确认不能绕过', (activeJobCount) => {
    expect(runnerRemovalBlocker({ ...idle, activeJobCount }, NOW)).toBe('active_jobs')
    expect(runnerRemovalBlocker({ ...idle, activeJobCount }, NOW, true)).toBe('active_jobs')
    expect(runnerRemovalBlocker(idle, NOW)).toBeNull()
  })
  test('disabled但仍新鲜的心跳需要额外确认', () => {
    const facts = { ...idle, lastHeartbeatAt: NOW }
    expect(runnerRemovalBlocker(facts, NOW)).toBe('fresh_heartbeat')
    expect(runnerRemovalBlocker(facts, NOW, true)).toBeNull()
  })
  test('心跳边界与管理端在线时间窗一致', () => {
    expect(runnerRemovalBlocker({ ...idle, lastHeartbeatAt: NOW - HEARTBEAT_OFFLINE_MS }, NOW)).toBe('fresh_heartbeat')
    expect(runnerRemovalBlocker(idle, NOW)).toBeNull()
  })
  test('未来时间戳不能绕过确认，没有心跳记录允许移除', () => {
    expect(runnerRemovalBlocker({ ...idle, lastHeartbeatAt: NOW + 100 }, NOW)).toBe('fresh_heartbeat')
    expect(runnerRemovalBlocker({ ...idle, lastHeartbeatAt: null }, NOW)).toBeNull()
  })
})
