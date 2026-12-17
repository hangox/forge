import type { Envelope } from './types'
import { CONCLUDED_STATUSES } from './status'

/**
 * 同步进度的纯归约：最后一帧胜出，关闭后迟到帧不得重开。
 * 独立于格式化/React，让 manager 契约门禁只装 manager 依赖也能跑同一份 TS oracle。
 * seenAt 是本地收到采样的时刻；HTTP elapsed 由 client 自己用原采样 recvAtMs 计算。
 * uncertain 是显式观察结论，与 completed/error 一样关闭同步，不假报还在传输。
 */
export function activeSyncProgress(envelopes: Envelope[], nowMs: number = Date.now()): Record<string, unknown> | null {
  let current: Record<string, unknown> | null = null
  let closed = false
  for (const env of envelopes) {
    const ev = env.event || ({} as Envelope['event'])
    if (ev.event === 'sync_progress') {
      if (!closed) current = { ...ev, seenAt: nowMs }
    } else if (
      ev.event === 'sync_completed' ||
      ev.event === 'completed' ||
      ev.event === 'error' ||
      ev.event === 'uncertain' ||
      (ev.event === 'status' && CONCLUDED_STATUSES.has(ev.jobStatus as string))
    ) {
      current = null
      closed = true
    }
  }
  return current
}
