// manager/src/lib/__tests__/runner-phase.test.ts
//
// 2026-08-30：验证 normalizeRunnerPhase 能同时满足两件事——
// ①滚动升级期新 runner 上报的合法新值不被拒绝也不误判成已知值；
// ②typo/真错误值同样不被静默吞掉，而是被记下来（用 info 日志区分「预期内混部」与「异常」）。
// 反证法（对应本仓库排错纪律 §㊽）：把归一化逻辑临时改成「不认识就原样透传」，
// 确认「已知值原样返回」这条断言不受影响、但「未知值归一化为 null」这条会变红——
// 证明这条测试真的在测值域收敛，不是恒真。

import { describe, expect, test, vi } from 'vitest'
import { normalizeRunnerPhase } from '../runner-phase.ts'

describe('normalizeRunnerPhase：值域放宽 + 未知值显式记录', () => {
  test('已知值原样返回', () => {
    expect(normalizeRunnerPhase('image-build', 'test')).toBe('image-build')
    expect(normalizeRunnerPhase('running', 'test')).toBe('running')
    expect(normalizeRunnerPhase('collecting', 'test')).toBe('collecting')
  })

  test('undefined（runner 从不上报 phase）→ null，不记日志', () => {
    const spy = vi.spyOn(console, 'info').mockImplementation(() => {})
    expect(normalizeRunnerPhase(undefined, 'test')).toBeNull()
    expect(spy).not.toHaveBeenCalled()
    spy.mockRestore()
  })

  test('未知的合法新值（滚动升级混部期）→ 归一化为 null，且记一条带原始值的 info 日志', () => {
    const spy = vi.spyOn(console, 'info').mockImplementation(() => {})
    expect(normalizeRunnerPhase('finalizing', 'heartbeat activeJobs')).toBeNull()
    expect(spy).toHaveBeenCalledTimes(1)
    const logged = spy.mock.calls[0]![0] as string
    expect(logged).toContain('finalizing')
    expect(logged).toContain('heartbeat activeJobs')
    spy.mockRestore()
  })

  test('typo 值同样被记录，不会跟合法新值区分不开——日志本身就是唯一的区分手段', () => {
    const spy = vi.spyOn(console, 'info').mockImplementation(() => {})
    expect(normalizeRunnerPhase('runing', 'POST /status status=running')).toBeNull()
    expect(spy).toHaveBeenCalledTimes(1)
    expect(spy.mock.calls[0]![0] as string).toContain('runing')
    spy.mockRestore()
  })
})
