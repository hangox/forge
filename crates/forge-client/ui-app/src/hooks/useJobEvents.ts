import { useEffect, useState } from 'react'
import { eventsUrl } from '@/lib/api'
import type { Envelope } from '@/lib/types'

/**
 * 概览事件流（SSE）。
 *
 * 🔴 `?exclude=log` 是刻意的：长构建的事件流 99% 是 log 行（实测某个溢出 job 78,628 条
 * / 5.2MB），排除后概览的时间线仍然完整（session_started/context → completed 一条不少）。
 * **诊断页不受影响**——它开的是不带 exclude 的全量连接（重复原样可见，SPEC 明文要求）。
 *
 * 续传不用自己写：浏览器 `EventSource` 断线重连自动带 `Last-Event-ID`（= localSeq），
 * 服务端跳过 `localSeq <= last` 的行——从行号（不是字节偏移）续，天然跨 promote 改名。
 */
export function useJobEvents(jobId: string | null): Envelope[] {
  const [envelopes, setEnvelopes] = useState<Envelope[]>([])

  useEffect(() => {
    setEnvelopes([])
    if (!jobId) return
    const source = new EventSource(eventsUrl(jobId))
    source.addEventListener('envelope', (e) => {
      const msg = e as MessageEvent<string>
      try {
        const env = JSON.parse(msg.data) as Envelope
        setEnvelopes((prev) => [...prev, env])
      } catch {
        /* 单条坏信封不该拖垮整条流（服务端保证是合法 JSON，这里只兜底） */
      }
    })
    source.onerror = () => {
      /* EventSource 自动重连——不在这里做退避，浏览器的默认策略够用 */
    }
    return () => source.close()
  }, [jobId])

  return envelopes
}
