// manager/src/core/longpoll.ts
//
// GET /v1/runners/jobs/next 的长轮询原语，照抄 docs/manager/03-调度与租约.md「long-poll」的
// 伪代码骨架，但把 `tryAssign` 作为依赖注入（不在这里 import db/reduce/schema——这个模块只管
// "怎么 hold 住一个 Promise、怎么被唤醒、怎么被 abort"，不管"领活具体怎么查库"，两件事分开
// 才能各自独立测试）。
//
// 【去重要点，抄一遍原始注释】同一 runner 只允许一个悬挂的 poll——旧的还挂着说明 runner
// 重连了（网络闪断、进程重启），旧连接已死或将死，直接终止它，新的取而代之。绝不能并发两个：
// 会把同一个唤醒信号消费两次。
//
// 【唤醒后必须重新走 tryAssign】唤醒与领取之间状态可能已变（job 被取消），领取必须以数据库
// 为准——调用方传入的 `wake()` 触发点重新调一遍 tryAssign，不是把某个"缓存的 job"直接塞回去。

export interface Waiter<T> {
  wake(): void
  cancel(): void
}

interface InternalWaiter<T> extends Waiter<T> {
  preempt(preemptAt: number): void
}

interface PreemptState {
  streak: number
  lastPreemptAt: number
  lastWarnAt: number
}

/**
 * 快速抢占判定阈值（ms）：必须严格大于 `MAX_PREEMPT_THROTTLE_MS`（2_000ms），
 * 否则在节流档位（250ms→500ms→1s→2s）下旧 waiter 存活时长达到或超过阈值时会错误重置 streak，
 * 导致 streak 在 1↔2 间振荡而无法爬满 2_000ms 稳态限流档；同时远小于 30_000ms 正常长轮询窗口。
 */
export const FAST_PREEMPT_THRESHOLD_MS = 2_500
/** 连续快速抢占重置窗口（ms）：距上次快速抢占超过该时长即视为新的一轮。 */
export const PREEMPT_STREAK_RESET_MS = 5_000
/** 并发抢占告警限频冷却（ms），防止告警本身刷屏日志。 */
export const PREEMPT_WARN_COOLDOWN_MS = 30_000
/** 连续快速抢占的最大退避节流时长（ms），稳态压制至 ~0.5 req/s。 */
export const MAX_PREEMPT_THROTTLE_MS = 2_000
const PREEMPT_THROTTLE_BASE_MS = 250
const PREEMPT_STATE_MAX_ENTRIES = 1024

const waiters = new Map<string, InternalWaiter<unknown>>()
const preemptStates = new Map<string, PreemptState>()

function prunePreemptStates(now: number): void {
  if (preemptStates.size <= PREEMPT_STATE_MAX_ENTRIES) return
  for (const [id, state] of preemptStates) {
    if (
      now - state.lastPreemptAt >= PREEMPT_STREAK_RESET_MS &&
      now - state.lastWarnAt >= PREEMPT_WARN_COOLDOWN_MS
    ) {
      preemptStates.delete(id)
    }
  }
  while (preemptStates.size > PREEMPT_STATE_MAX_ENTRIES) {
    const oldestKey = preemptStates.keys().next().value
    if (oldestKey === undefined) break
    preemptStates.delete(oldestKey)
  }
}

/** 计算本次快速抢占应对被踢旧请求施加的节流时长（ms）；首次抢占恒为 0ms。 */
function recordFastPreempt(runnerId: string, preemptAt: number): number {
  const prev = preemptStates.get(runnerId)
  const streak = prev && preemptAt - prev.lastPreemptAt < PREEMPT_STREAK_RESET_MS ? prev.streak + 1 : 1
  let lastWarnAt = prev?.lastWarnAt ?? 0

  if (streak === 1) {
    preemptStates.set(runnerId, { streak, lastPreemptAt: preemptAt, lastWarnAt })
    prunePreemptStates(preemptAt)
    return 0
  }

  const delayMs = Math.min(PREEMPT_THROTTLE_BASE_MS * (2 ** Math.min(streak - 2, 3)), MAX_PREEMPT_THROTTLE_MS)
  if (lastWarnAt === 0 || preemptAt - lastWarnAt >= PREEMPT_WARN_COOLDOWN_MS) {
    lastWarnAt = preemptAt
    console.warn(
      `[forge-manager] runner=${runnerId} 检测到连续快速并发长轮询抢占（streak=${streak}，退避=${delayMs}ms）` +
        '；请排查未升级的多槽位 runner（max_concurrent > 1）或共用同一 runner_token 的双进程实例',
    )
  }
  preemptStates.set(runnerId, { streak, lastPreemptAt: preemptAt, lastWarnAt })
  prunePreemptStates(preemptAt)
  return delayMs
}

/** wait 参数钳制：manager/03 明确"上限 30"。 */
export function clampWaitSeconds(wait: number): number {
  if (!Number.isFinite(wait) || wait <= 0) return 30
  return Math.min(wait, 30)
}

/**
 * 悬挂等待一个 runner 的下一个可领 job。`tryAssign` 每次调用都必须是一次完整的、
 * 以数据库为准的领取尝试（事务内 Assign 事件），不是读缓存。
 */
export function nextJob<T>(
  runnerId: string,
  waitSeconds: number,
  signal: AbortSignal,
  tryAssign: () => T | null,
): Promise<T | null> {
  // 去重必须先于"立即成功"这条快路径执行（reviewer 用真实 nextJob/wakeRunner/pendingWaiterCount
  // 复现过的并发缝隙）：R1 挂起注册 waiter A → R2 同 runnerId 重连、tryAssign 立即命中直接
  // return——如果抢占放在这条快路径之后，A 永远不会被清理，wakeRunner() 之后会命中一个
  // 已经没人监听的旧 waiter。保持单活跃 waiter 立即顶替铁律不变，并对连续快速抢占施加服务端退避节流。
  waiters.get(runnerId)?.preempt(Date.now())

  const immediate = tryAssign()
  if (immediate) {
    preemptStates.delete(runnerId)
    return Promise.resolve(immediate)
  }

  return new Promise<T | null>((resolve) => {
    const registeredAt = Date.now()
    let detached = false
    let waiter: InternalWaiter<T>

    const detachFromActive = (): boolean => {
      if (detached) return false
      detached = true
      clearTimeout(timer)
      signal.removeEventListener('abort', onAbort)
      if (waiters.get(runnerId) === (waiter as InternalWaiter<unknown>)) waiters.delete(runnerId)
      return true
    }

    const settleWithThrottle = (delayMs: number) => {
      if (delayMs <= 0 || signal.aborted) {
        resolve(null)
        return
      }
      let settled = false
      const finish = () => {
        if (settled) return
        settled = true
        clearTimeout(throttleTimer)
        signal.removeEventListener('abort', finish)
        resolve(null)
      }
      const throttleTimer = setTimeout(finish, delayMs)
      throttleTimer.unref?.()
      signal.addEventListener('abort', finish, { once: true })
    }

    const onAbort = () => waiter.cancel()
    const timer = setTimeout(() => {
      if (!detachFromActive()) return
      preemptStates.delete(runnerId)
      resolve(null)
    }, clampWaitSeconds(waitSeconds) * 1000)

    waiter = {
      wake() {
        if (!detachFromActive()) return
        const assigned = tryAssign()
        if (assigned) preemptStates.delete(runnerId)
        resolve(assigned)
      },
      cancel() {
        if (!detachFromActive()) return
        resolve(null)
      },
      preempt(preemptAt: number) {
        if (!detachFromActive()) return
        const heldMs = preemptAt - registeredAt
        if (heldMs >= FAST_PREEMPT_THRESHOLD_MS) {
          preemptStates.delete(runnerId)
          resolve(null)
          return
        }
        const delayMs = recordFastPreempt(runnerId, preemptAt)
        settleWithThrottle(delayMs)
      },
    }

    if (signal.aborted) {
      // 已经断连了才轮到这里注册——理论上不该发生（route 层会在 abort 时提前退出），
      // 防御性处理：直接当成一次 cancel，不留悬挂 waiter。
      waiter.cancel()
      return
    }
    signal.addEventListener('abort', onAbort)
    waiters.set(runnerId, waiter as InternalWaiter<unknown>)
  })
}

/** 唤醒点：POST ready 的事务提交后调用（manager/03）。没有悬挂的 waiter 时是无害的空操作。 */
export function wakeRunner(runnerId: string): void {
  waiters.get(runnerId)?.wake()
}

/** 测试/诊断用：当前悬挂等待的 runner 数。 */
export function pendingWaiterCount(): number {
  return waiters.size
}
