import { useCallback, useEffect, useRef, useState } from 'react'
import { logUrl } from '@/lib/api'
import { LogBuffer } from '@/lib/log-buffer'

/**
 * 日志流（SSE，id = **字节偏移**）。
 *
 * 解析/攒批/裁剪的实现在 `lib/log-buffer.ts`（纯逻辑、可单测）；这里只负责
 * 「连流 → 入队 → 按帧 flush → 用 version 通知消费方」。
 *
 * ## 数据放在 ref 里，用一个 `version` 数字做失效键
 * 5000 行不该每次 flush 都过一遍 React 的 diff。`buffer` 是 **原地增长的数组**，
 * 每帧只 `setVersion(v => v + 1)`；消费方（LogPane / Overview）用 `version` 判断
 * "有新行了"，自己决定做增量 append 还是整体重绘（并靠 `trimSeq` 判断下标是否还作数）。
 *
 * 续传同理不用自己写：EventSource 断线重连自动带 `Last-Event-ID`（= 本行字节偏移），
 * 服务端从那个偏移继续发。
 */

/** 一帧的攒批窗口（旧实现同值）。 */
const FLUSH_MS = 50

export interface JobLog {
  buffer: LogBuffer
  /** 每帧递增；消费方用它判断"有新内容"。 */
  version: number
  /** 当前字节偏移（= 最后收到的 SSE id）。 */
  offset: number
  /** 把一行喂进同一条渲染管线——生产路径是 SSE，`?selftest=render` 自测也走它。 */
  enqueue: (line: string) => void
}

export function useJobLog(jobId: string | null, startOffset: number | null): JobLog {
  const bufRef = useRef<LogBuffer>(new LogBuffer())
  const timerRef = useRef<number | null>(null)
  const offsetRef = useRef(0)
  const [version, setVersion] = useState(0)

  const flush = useCallback(() => {
    timerRef.current = null
    if (bufRef.current.flush()) setVersion((v) => v + 1)
  }, [])

  const enqueue = useCallback(
    (line: string) => {
      // LogBuffer.enqueue 返回 true = 这是本批第一行 ⇒ 安排一次 flush（同一批只排一次）。
      if (bufRef.current.enqueue(line) && timerRef.current == null) {
        timerRef.current = window.setTimeout(flush, FLUSH_MS)
      }
    },
    [flush],
  )

  // job 变化：清空全部缓冲 + SGR 状态。
  //
  // 🔴 **跳过首次挂载**（`firstRef` 那个 early return），这条不是优化，是修一个真实缺陷：
  // React 的 effect 执行顺序是**子先父后**，而 `LogPane` 里 `?selftest=render` 的自测
  // effect 就在子组件里。挂载那一帧的真实顺序是：
  //   ① 子（LogPane）自测 effect → 往 buffer 灌 1000 行、排好 flush 定时器
  //   ② 父（本 effect）→ `reset()` 把那 1000 行连同定时器一起清掉
  // ⇒ 自测永远看不到自己灌的行（实测 `flushCount: 0`、`ansiToHtmlCalls: 1`）。
  // 新建的 buffer 本来就是空的，"挂载即 reset"在语义上等于什么都没做，跳过它没有任何代价；
  // 而留着它就是一个**只在子组件 effect 里才发作**的隐式顺序依赖。
  const firstRef = useRef(true)
  useEffect(() => {
    if (firstRef.current) {
      firstRef.current = false
      return
    }
    bufRef.current.reset()
    if (timerRef.current != null) {
      window.clearTimeout(timerRef.current)
      timerRef.current = null
    }
    setVersion((v) => v + 1)
  }, [jobId])

  // 详情拿到之前不连（需要 buildLogBytes 才能算出"尾部 64KB"的起点）。
  // ⚠️ startOffset 故意不进依赖：它进依赖会让详情重取时把流重开一次、
  // 已收到的行按新 offset 再收一遍（重复行）。
  const enabled = startOffset != null
  useEffect(() => {
    if (!jobId || !enabled) return
    const offset = startOffset as number
    // 首次从尾部 64KB 起（全量回看交给磁盘文件；概览只给尾部）。
    offsetRef.current = offset
    const source = new EventSource(logUrl(jobId, offset))
    source.addEventListener('line', (e) => {
      const msg = e as MessageEvent<string>
      if (msg.lastEventId) offsetRef.current = Number(msg.lastEventId)
      enqueue(msg.data)
    })
    source.onerror = () => {
      /* EventSource 自动重连，带 Last-Event-ID（= 本行字节偏移）续传 */
    }
    return () => {
      source.close()
      if (timerRef.current != null) {
        window.clearTimeout(timerRef.current)
        timerRef.current = null
      }
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [jobId, enabled, enqueue])

  return { buffer: bufRef.current, version, offset: offsetRef.current, enqueue }
}

/** 首连的起始偏移：尾部 64KB。实现在 `lib/log-view.ts`（与"只加载了尾部"的提示同一个定义处）。 */
export { initialLogOffset } from '@/lib/log-view'
