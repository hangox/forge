// manager/src/core/__tests__/longpoll.test.ts
//
// reviewer 复审 T9 时指出：longpoll.ts 压根没有专门测试——`http-main-path.test.ts` 里
// "tryAssign 立即成功"那条快乐路径是唯一的间接覆盖，wake/cancel/abort/timeout 这些真正的
// 并发机制从来没被验证过。这和上一轮 picker.ts 是同一个模式（不是测了没测到，是压根没测），
// 参照 core/model/__tests__/picker.test.ts 的规格给这个模块补一份，包含一条修复前会失败的
// 回归用例（同 runnerId 重连时旧 waiter 未被取消，见下方"同 runnerId 重连"一节）。
//
// 【模块级单例状态的处理】`waiters` 是 longpoll.ts 内部的模块级 Map，跨 test() 调用共享
// （同一个 vitest 测试文件只 import 一次模块）。每个用例用独立的 runnerId 字符串隔离，
// 不依赖测试间的执行顺序或清理时机。

import { afterEach, beforeEach, describe, expect, test, vi } from 'vitest'
import {
  clampWaitSeconds,
  FAST_PREEMPT_THRESHOLD_MS,
  MAX_PREEMPT_THROTTLE_MS,
  nextJob,
  pendingWaiterCount,
  wakeRunner,
} from '../longpoll.ts'

/** 真实定时器下的"限时等待"：给一个 promise 最多 timeoutMs 时间落地，超时判定为"仍然悬挂"。
 *  用于验证"这个 promise 应该已经解决了"，不依赖 fake timers（跟 wake/cancel 的同步触发混用
 *  fake timers 容易搞乱其它用例的时钟状态，这条路径本来也快，真实等待成本可以忽略）。 */
function raceWithRealTimeout<T>(promise: Promise<T>, timeoutMs = 100): Promise<{ settled: true; value: T } | { settled: false }> {
  return Promise.race([
    promise.then((value) => ({ settled: true as const, value })),
    new Promise<{ settled: false }>((resolve) => setTimeout(() => resolve({ settled: false }), timeoutMs)),
  ])
}

describe('clampWaitSeconds：manager/03 明确"上限 30"', () => {
  test('超过 30 钳制到 30', () => {
    expect(clampWaitSeconds(60)).toBe(30)
  })
  test('合法范围内原样返回', () => {
    expect(clampWaitSeconds(10)).toBe(10)
  })
  test('非法值（<=0、NaN、Infinity）回退到 30', () => {
    expect(clampWaitSeconds(0)).toBe(30)
    expect(clampWaitSeconds(-5)).toBe(30)
    expect(clampWaitSeconds(NaN)).toBe(30)
    expect(clampWaitSeconds(Infinity)).toBe(30)
  })
})

describe('nextJob：快路径', () => {
  test('tryAssign 首次就命中：不挂起、不注册 waiter，直接返回结果', async () => {
    const runnerId = 'run_fast_path'
    const before = pendingWaiterCount()
    const result = await nextJob(runnerId, 30, new AbortController().signal, () => 'job_immediate')
    expect(result).toBe('job_immediate')
    expect(pendingWaiterCount()).toBe(before) // 没有新增悬挂的 waiter
  })
})

describe('nextJob：唤醒', () => {
  test('wakeRunner 命中正在等待的 waiter，重新走一遍 tryAssign（不是把旧值塞回去）', async () => {
    const runnerId = 'run_wake_hits_waiter'
    let assignCallCount = 0
    // 第一次调用（挂起前的快路径检查）返回 null；wake 触发的第二次调用返回真实值——
    // 断言拿到的是第二次调用的结果，证明"唤醒后重新走 tryAssign"这条契约（不是缓存旧值）。
    const tryAssign = () => {
      assignCallCount += 1
      return assignCallCount === 1 ? null : `job_from_call_${assignCallCount}`
    }

    const promise = nextJob(runnerId, 30, new AbortController().signal, tryAssign)
    await new Promise((r) => setTimeout(r, 20)) // 留出时间让上面这次调用真正挂起
    expect(pendingWaiterCount()).toBeGreaterThan(0)

    wakeRunner(runnerId)
    const result = await raceWithRealTimeout(promise)
    expect(result).toEqual({ settled: true, value: 'job_from_call_2' })
    expect(assignCallCount).toBe(2)
  })

  test('wakeRunner 对没有悬挂 waiter 的 runnerId 是无害空操作', () => {
    expect(() => wakeRunner('run_never_polled')).not.toThrow()
  })
})

describe('nextJob：abort 断连清理', () => {
  test('AbortSignal 触发后 promise 立即 resolve(null)，且 waiter 被清理', async () => {
    const runnerId = 'run_abort_cleanup'
    const controller = new AbortController()
    const promise = nextJob(runnerId, 30, controller.signal, () => null)
    await new Promise((r) => setTimeout(r, 20))
    const countWhilePending = pendingWaiterCount()
    expect(countWhilePending).toBeGreaterThan(0)

    controller.abort()
    const result = await raceWithRealTimeout(promise)
    expect(result).toEqual({ settled: true, value: null })
    expect(pendingWaiterCount()).toBe(countWhilePending - 1) // 清理后悬挂计数回落
  })
})

describe('nextJob：timeout 兜底', () => {
  beforeEach(() => {
    vi.useFakeTimers()
  })
  afterEach(() => {
    vi.useRealTimers()
  })

  test('wait 秒数到期后 resolve(null)，不是永远挂起', async () => {
    const runnerId = 'run_timeout_fallback'
    const promise = nextJob(runnerId, 1, new AbortController().signal, () => null)

    let settled = false
    promise.then(() => {
      settled = true
    })

    await vi.advanceTimersByTimeAsync(500)
    expect(settled).toBe(false) // 还没到 clampWaitSeconds(1)*1000=1000ms，不该提前解决

    await vi.advanceTimersByTimeAsync(600)
    expect(settled).toBe(true) // 过了 1000ms，超时兜底生效
    await expect(promise).resolves.toBeNull()
  })
})

describe('nextJob：同 runnerId 重连（reviewer 用真实 nextJob/wakeRunner/pendingWaiterCount 复现的并发缝隙）', () => {
  test('R1 挂起后 R2 用同一 runnerId 立即命中：R1 必须被同步取消，不能变成孤儿 waiter', async () => {
    // 这条是本次要修的 bug 的回归用例：cancel 曾经写在 tryAssign 的"立即成功"快路径之后，
    // 导致 R2 走快路径直接 return 时，R1 的 waiter 完全没人碰——R1 会一直挂到自己的 timeout，
    // 期间 wakeRunner() 命中的其实是这个没人再监听结果的旧 waiter。
    //
    // 断言方式：R2 提交后，R1 必须在很短时间内（100ms 内，远小于它自己 30s 的 wait）就 resolve
    // 成 null——这就是它被 R2 的去重逻辑 cancel 掉的直接证据；修复前这里会在 raceWithRealTimeout
    // 里落到 settled:false（因为 R1 真的会一直挂到 30s 后才 timeout）。
    const runnerId = 'run_reconnect_cancels_old'

    const r1Promise = nextJob(runnerId, 30, new AbortController().signal, () => null)
    await new Promise((r) => setTimeout(r, 20)) // 确保 R1 已经真正挂起、注册了 waiter
    expect(pendingWaiterCount()).toBeGreaterThan(0)
    const countWithR1Pending = pendingWaiterCount()

    const r2Result = await nextJob(runnerId, 30, new AbortController().signal, () => 'job_from_r2')
    expect(r2Result).toBe('job_from_r2') // R2 走的是快路径，立即拿到结果

    // R1 应该已经被 R2 的去重逻辑 cancel，很快 resolve(null)，不需要等到它自己的 30s 超时。
    const r1Outcome = await raceWithRealTimeout(r1Promise)
    expect(r1Outcome).toEqual({ settled: true, value: null })

    // R2 走快路径全程没有注册新 waiter，R1 的旧 waiter 应该已经被清理——净变化是 -1。
    expect(pendingWaiterCount()).toBe(countWithR1Pending - 1)
  })
})

describe('nextJob：连续快速抢占服务端退避节流（防未升级多槽 / 双进程乒乓风暴）', () => {
  test('阈值约束：FAST_PREEMPT_THRESHOLD_MS 必须严格大于 MAX_PREEMPT_THROTTLE_MS（防止 streak 1↔2 振荡）', () => {
    expect(FAST_PREEMPT_THRESHOLD_MS).toBeGreaterThan(MAX_PREEMPT_THROTTLE_MS)
  })

  test('双循环无等待并发轮询 450ms：总 tryAssign 次数被压至 <= 8 且告警 30s 限频仅打印 1 次', async () => {
    const runnerId = 'run_dual_loop_pingpong'
    const baseWaiters = pendingWaiterCount()
    const warnSpy = vi.spyOn(console, 'warn').mockImplementation(() => {})
    let stopped = false
    let tryAssignCount = 0
    const activeControllers = new Set<AbortController>()

    const runLoop = async () => {
      while (!stopped) {
        const ac = new AbortController()
        activeControllers.add(ac)
        try {
          await nextJob(runnerId, 30, ac.signal, () => {
            tryAssignCount += 1
            return null
          })
        } finally {
          activeControllers.delete(ac)
        }
      }
    }

    try {
      const p1 = runLoop()
      const p2 = runLoop()
      await new Promise((r) => setTimeout(r, 450))
      // 任意时刻单活跃 waiter 铁律：同一 runnerId 至多 1 个活跃 waiter
      expect(pendingWaiterCount()).toBeLessThanOrEqual(baseWaiters + 1)
      stopped = true
      for (const ac of activeControllers) ac.abort()
      await Promise.all([p1, p2])

      // 若无节流，双无等待循环在 450ms 内会狂打数百至数千次；有节流（0ms -> 250ms -> 500ms）后总次数严格 <= 8
      expect(tryAssignCount).toBeGreaterThanOrEqual(3)
      expect(tryAssignCount).toBeLessThanOrEqual(8)
      expect(warnSpy).toHaveBeenCalledTimes(1)
      expect(String(warnSpy.mock.calls[0]?.[0] ?? '')).toContain(runnerId)
      expect(pendingWaiterCount()).toBe(baseWaiters)
    } finally {
      warnSpy.mockRestore()
    }
  })

  test('退避梯度在 fake timers 下平滑爬升 0ms → 250ms → 500ms → 1000ms → 2000ms，命中 tryAssign 后清零', async () => {
    vi.useFakeTimers()
    const warnSpy = vi.spyOn(console, 'warn').mockImplementation(() => {})
    const runnerId = 'run_throttle_ladder'
    const acs: AbortController[] = []
    const makeAc = () => {
      const ac = new AbortController()
      acs.push(ac)
      return ac
    }

    try {
      // 第 1 个挂起，10ms 后被第 2 个抢占（streak=1 → 0ms 同步结算）
      const p1 = nextJob(runnerId, 30, makeAc().signal, () => null)
      let p1Settled = false
      p1.then(() => { p1Settled = true })
      await vi.advanceTimersByTimeAsync(10)

      const p2 = nextJob(runnerId, 30, makeAc().signal, () => null)
      await Promise.resolve()
      expect(p1Settled).toBe(true) // streak=1 必须 0ms 同步结算

      // 10ms 后第 3 个抢占 p2（streak=2 → 250ms）
      let p2Settled = false
      p2.then(() => { p2Settled = true })
      await vi.advanceTimersByTimeAsync(10)
      const p3 = nextJob(runnerId, 30, makeAc().signal, () => null)
      await vi.advanceTimersByTimeAsync(240)
      expect(p2Settled).toBe(false)
      await vi.advanceTimersByTimeAsync(10)
      expect(p2Settled).toBe(true)

      // 刚过 250ms 立刻发第 4 个抢占 p3（heldMs=250 < 2500 → streak=3 → 500ms，不能重置回 1）
      let p3Settled = false
      p3.then(() => { p3Settled = true })
      const p4 = nextJob(runnerId, 30, makeAc().signal, () => null)
      await vi.advanceTimersByTimeAsync(490)
      expect(p3Settled).toBe(false)
      await vi.advanceTimersByTimeAsync(10)
      expect(p3Settled).toBe(true)

      // 刚过 500ms 发第 5 个抢占 p4（heldMs=500 < 2500 → streak=4 → 1000ms）
      let p4Settled = false
      p4.then(() => { p4Settled = true })
      const p5 = nextJob(runnerId, 30, makeAc().signal, () => null)
      await vi.advanceTimersByTimeAsync(990)
      expect(p4Settled).toBe(false)
      await vi.advanceTimersByTimeAsync(10)
      expect(p4Settled).toBe(true)

      // 刚过 1000ms 发第 6 个抢占 p5（heldMs=1000 < 2500 → streak=5 → 2000ms 封顶）
      let p5Settled = false
      p5.then(() => { p5Settled = true })
      const p6 = nextJob(runnerId, 30, makeAc().signal, () => null)
      await vi.advanceTimersByTimeAsync(1990)
      expect(p5Settled).toBe(false)
      await vi.advanceTimersByTimeAsync(10)
      expect(p5Settled).toBe(true)

      // 命中 tryAssign 后清理 streak：下一次抢占应回到 streak=1（0ms 同步结算）
      const hit = await nextJob(runnerId, 30, makeAc().signal, () => 'job_hit')
      expect(hit).toBe('job_hit')
      await vi.advanceTimersByTimeAsync(2000)
      await p6

      const fresh1 = nextJob(runnerId, 30, makeAc().signal, () => null)
      let fresh1Settled = false
      fresh1.then(() => { fresh1Settled = true })
      await vi.advanceTimersByTimeAsync(10)
      const fresh2Ac = makeAc()
      const fresh2 = nextJob(runnerId, 30, fresh2Ac.signal, () => null)
      await Promise.resolve()
      expect(fresh1Settled).toBe(true) // 清理后首次抢占重新为 0ms
      fresh2Ac.abort()
      await fresh2
    } finally {
      for (const ac of acs) ac.abort()
      warnSpy.mockRestore()
      vi.useRealTimers()
    }
  })

  test('节流等待期收到旧请求 AbortSignal：立即 resolve(null) 清理定时器，不死等退避期满', async () => {
    const runnerId = 'run_throttle_abort'
    const warnSpy = vi.spyOn(console, 'warn').mockImplementation(() => {})
    const ac1 = new AbortController()
    const ac2 = new AbortController()
    const ac3 = new AbortController()
    try {
      // 第 1 次抢占（streak=1 → 0ms）
      const p1 = nextJob(runnerId, 30, ac1.signal, () => null)
      const p2 = nextJob(runnerId, 30, ac2.signal, () => null)
      expect(await raceWithRealTimeout(p1, 50)).toEqual({ settled: true, value: null })

      // 第 2 次抢占（streak=2 → p2 进入 250ms 节流等待）
      const p3 = nextJob(runnerId, 30, ac3.signal, () => null)
      const beforeAbort = await raceWithRealTimeout(p2, 40)
      expect(beforeAbort).toEqual({ settled: false })

      // 触发旧请求 ac2 abort ⇒ p2 必须立刻 resolve(null)，不等满 250ms
      const t0 = Date.now()
      ac2.abort()
      const afterAbort = await raceWithRealTimeout(p2, 80)
      expect(afterAbort).toEqual({ settled: true, value: null })
      expect(Date.now() - t0).toBeLessThan(80)

      ac3.abort()
      await p3
    } finally {
      ac1.abort()
      ac2.abort()
      ac3.abort()
      warnSpy.mockRestore()
    }
  })
})
