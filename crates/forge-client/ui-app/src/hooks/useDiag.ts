import { useCallback, useEffect, useRef, useState } from 'react'
import { eventsUrl, fetchRawEvents } from '@/lib/api'
import type { Envelope } from '@/lib/types'

/**
 * 诊断页的数据源：**原样展示含重复的原始事件流**。
 *
 * ## 为什么不能像概览那样直接开 SSE
 * 实测一个溢出 job 有 78,628 条事件——78k 条 EventSource 消息本身就是浏览器主线程的灾难
 * （用户实测弹「页面无响应」）。所以：**raw 一次 HTTP 拉全量**，之后的增量用
 * `?after=<lastSeq>` 的 SSE 尾随。全量在内存里是字符串数组，**逐行惰性 JSON.parse**
 * 只发生在可视窗口（`parseRow`），DOM 也只建可视区。
 *
 * ## 世代守卫（`genRef`）
 * `state` 是全局的——旧写法里「不等于 loading 就返回」挡不住跨 job 竞态：B 的 loading
 * 会让 A 的晚到 fetch 误以为自己是 B、把 B 的数据覆盖掉。每次 (job, 激活) 都 bump 世代号，
 * 晚到的响应发现自己不是当前世代就**直接丢弃**。
 *
 * ## 重复标记是后台分块算的
 * key = `invocationId|事件类型|jobId|seq`——log 行 seq 各异、**永不计为重复**；
 * 重复的是 `sync_completed` 这类业务事件。4000 行/tick，不占主线程长块。
 * ⚠️ `seen` 表**跨全量行保留**（到换 job 才释放）：它是"跨全部原始行找重复"的唯一依据，
 * 清掉它 = 重复标记直接失效。78k 行实测约数 MB，可接受。
 */

const DUP_SCAN_CHUNK = 4000

export type DiagLoadState = 'idle' | 'loading' | 'ready'

export interface Diag {
  state: DiagLoadState
  error: string | null
  /** 原始行（不解析）。 */
  raw: string[]
  /** 惰性解析缓存：`undefined` = 未解析，`null` = 解析失败。 */
  parsed: (Envelope | null | undefined)[]
  /** 行类型（与 `raw` 逐项对齐，分块扫描时填；未扫到的位置是 `undefined`）。 */
  kinds: (string | undefined)[]
  /** 重复标记：1 = 重复行。 */
  dup: (number | undefined)[]
  dupCount: number
  /** 事件类型 → 条数（与重复统计同一次分块扫描得出；`scanning` 为真时还在涨）。 */
  kindCounts: Map<string, number>
  scanning: boolean
  /** 每次数据变化递增——渲染方用它做失效键。 */
  version: number
  /** 惰性解析某一行（会写进缓存）。 */
  parseRow: (i: number) => Envelope | null
  /** 强制一次重渲（"打开 tab 这个动作本身必须触发一次渲染"）。 */
  touch: () => void
}

export function useDiag(jobId: string | null, active: boolean): Diag {
  const [state, setState] = useState<DiagLoadState>('idle')
  const [error, setError] = useState<string | null>(null)
  const [version, setVersion] = useState(0)
  const stateRef = useRef<DiagLoadState>('idle')
  const rawRef = useRef<string[]>([])
  const parsedRef = useRef<(Envelope | null | undefined)[]>([])
  const dupRef = useRef<(number | undefined)[]>([])
  const seenRef = useRef<Map<string, number>>(new Map())
  const dupCountRef = useRef(0)
  /** 事件类型 → 条数（原始事件流覆盖层的类型 chip）。在**同一次分块扫描**里顺带累计。 */
  const kindCountsRef = useRef<Map<string, number>>(new Map())
  /** 逐行类型（与 rawRef 逐项对齐）。覆盖层的"按类型过滤"靠它，**不靠重新 regex 扫一遍**。 */
  const kindsRef = useRef<(string | undefined)[]>([])
  const scanPosRef = useRef(0)
  const scanTimerRef = useRef<number | null>(null)
  const genRef = useRef(0)
  const tailRef = useRef<EventSource | null>(null)
  const activeRef = useRef(active)
  activeRef.current = active

  const bump = useCallback(() => setVersion((v) => v + 1), [])

  const scheduleDupPass = useCallback(() => {
    if (scanTimerRef.current != null) return
    if (scanPosRef.current >= rawRef.current.length) return
    scanTimerRef.current = window.setTimeout(() => {
      scanTimerRef.current = null
      const end = Math.min(rawRef.current.length, scanPosRef.current + DUP_SCAN_CHUNK)
      for (; scanPosRef.current < end; scanPosRef.current++) {
        const l = rawRef.current[scanPosRef.current]
        // 正则廉价提取（与旧实现同款判据）——这里**不能**用 JSON.parse：
        // 那会把"惰性解析"这个内存设计一次性作废（78k 行的对象树）。
        const inv = /"invocationId":"([^"]*)"/.exec(l)?.[1] ?? ''
        const kind = /"event":"([a-z_]+)"/.exec(l)?.[1] ?? ''
        const job = /"jobId":"([^"]*)"/.exec(l)?.[1] ?? ''
        const seq = /"seq":(\d+)/.exec(l)?.[1] ?? ''
        const key = `${inv}|${kind}|${job}|${seq}`
        const n = (seenRef.current.get(key) ?? 0) + 1
        seenRef.current.set(key, n)
        if (n > 1) {
          dupRef.current[scanPosRef.current] = 1
          dupCountRef.current++
        }
        // 类型计数与重复统计**同一次扫描**里算完：覆盖层的类型 chip 需要它，
        // 而再扫一遍 78k 行是白烧的（regex 已经在这里跑过了）。
        if (kind) {
          kindCountsRef.current.set(kind, (kindCountsRef.current.get(kind) ?? 0) + 1)
          kindsRef.current[scanPosRef.current] = kind
        }
      }
      if (scanPosRef.current < rawRef.current.length) scheduleDupPass()
      // 「切页时补渲」的反面：**不可见时不渲**（旧实现同款）——否则 78k 行的扫描
      // 会以 20 次/秒的频率推着隐藏的 DOM 重排。
      if (activeRef.current) bump()
    }, 0)
  }, [bump])

  const startTail = useCallback((id: string) => {
    const lastLine = rawRef.current[rawRef.current.length - 1]
    const after = lastLine ? (lastLine.match(/"localSeq":(\d+)/) || [])[1] : null
    if (after == null) return
    // ⚠️ 不带 exclude：诊断页要的就是含 log、含重复的全量流。
    const source = new EventSource(eventsUrl(id, Number(after)))
    source.addEventListener('envelope', (e) => {
      const msg = e as MessageEvent<string>
      rawRef.current.push(msg.data)
      parsedRef.current.push(undefined)
      dupRef.current.push(undefined)
      kindsRef.current.push(undefined)
      scheduleDupPass()
      if (activeRef.current) bump()
    })
    source.onerror = () => {}
    tailRef.current = source
  }, [bump, scheduleDupPass])

  const start = useCallback(
    (id: string) => {
      if (stateRef.current !== 'idle') return
      const myGen = ++genRef.current
      stateRef.current = 'loading'
      setState('loading')
      setError(null)
      fetchRawEvents(id)
        .then((text) => {
          if (myGen !== genRef.current) return
          rawRef.current = text.split('\n').filter((l) => l.length > 0)
          parsedRef.current = new Array(rawRef.current.length)
          dupRef.current = new Array(rawRef.current.length)
          kindsRef.current = new Array(rawRef.current.length)
          stateRef.current = 'ready'
          setState('ready')
          scheduleDupPass()
          startTail(id)
          bump()
        })
        .catch((e: unknown) => {
          if (myGen !== genRef.current) return
          stateRef.current = 'idle'
          setState('idle')
          setError(String(e))
        })
    },
    [bump, scheduleDupPass, startTail],
  )

  // job 变化：作废世代、关尾随流、清空全部缓冲。
  useEffect(() => {
    genRef.current++
    tailRef.current?.close()
    tailRef.current = null
    if (scanTimerRef.current != null) {
      window.clearTimeout(scanTimerRef.current)
      scanTimerRef.current = null
    }
    rawRef.current = []
    parsedRef.current = []
    dupRef.current = []
    kindsRef.current = []
    seenRef.current = new Map()
    dupCountRef.current = 0
    kindCountsRef.current = new Map()
    scanPosRef.current = 0
    stateRef.current = 'idle'
    setState('idle')
    setError(null)
    bump()
  }, [jobId, bump])

  // 打开 tab 才连（懒加载）；已经 ready 的再打开必须**补渲一次**——
  // 旧缺陷：state 已 ready 时 diagInit 早退，而 dup 扫描 tick 在不可见时不渲 ⇒
  // 打开 tab 后零行，直到下一个事件才出现（qa 实测 45s 零行）。
  useEffect(() => {
    if (!active || !jobId) return
    if (stateRef.current === 'ready') bump()
    else start(jobId)
  }, [active, jobId, start, bump])

  const parseRow = useCallback((i: number): Envelope | null => {
    let env = parsedRef.current[i]
    if (env === undefined) {
      try {
        env = JSON.parse(rawRef.current[i]) as Envelope
      } catch {
        env = null
      }
      parsedRef.current[i] = env
    }
    return env ?? null
  }, [])

  const touch = useCallback(() => bump(), [bump])

  return {
    state,
    error,
    raw: rawRef.current,
    parsed: parsedRef.current,
    kinds: kindsRef.current,
    dup: dupRef.current,
    dupCount: dupCountRef.current,
    kindCounts: kindCountsRef.current,
    scanning: scanPosRef.current < rawRef.current.length,
    version,
    parseRow,
    touch,
  }
}
