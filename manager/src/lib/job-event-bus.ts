// manager/src/lib/job-event-bus.ts
//
// 进程内 Job 状态/阶段变更事件总线：替代 GET /api/jobs/:id/events 的 1Hz 空转轮询 DB，
// 在 persistTransition 提交后或 phase 原地更新后即时唤醒订阅者，将推送延迟从 ~1s 压至毫秒级。

export type JobChangeListener = (jobId: string) => void

export class JobEventBus {
  private readonly listeners = new Map<string, Set<JobChangeListener>>()

  subscribe(jobId: string, listener: JobChangeListener): () => void {
    let set = this.listeners.get(jobId)
    if (!set) {
      set = new Set()
      this.listeners.set(jobId, set)
    }
    set.add(listener)
    return () => {
      const current = this.listeners.get(jobId)
      if (!current) return
      current.delete(listener)
      if (current.size === 0) {
        this.listeners.delete(jobId)
      }
    }
  }

  emit(jobId: string): void {
    const set = this.listeners.get(jobId)
    if (!set || set.size === 0) return
    for (const listener of [...set]) {
      try {
        listener(jobId)
      } catch {
        // 单个订阅者异常不得影响其余监听者或主写路径
      }
    }
  }

  emitMany(jobIds: readonly string[]): void {
    if (jobIds.length === 0) return
    const unique = new Set(jobIds)
    for (const jobId of unique) {
      this.emit(jobId)
    }
  }

  subscriberCount(jobId?: string): number {
    if (jobId !== undefined) return this.listeners.get(jobId)?.size ?? 0
    let total = 0
    for (const set of this.listeners.values()) total += set.size
    return total
  }
}
