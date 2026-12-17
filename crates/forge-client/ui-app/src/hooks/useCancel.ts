import { useCallback, useEffect, useRef, useState } from 'react'
import { postCancel, toActionFailure, type ActionFailure } from '@/lib/api'
import { fmtForgeCommand } from '@/lib/format'
import { CONCLUDED_STATUSES, statusOf } from '@/lib/status'
import type { Job } from '@/lib/types'
import type { Confirm } from '@/components/Feedback'

/**
 * 「取消这次构建」的生命周期。
 *
 * ## 🔴 唯一要紧的语义：**中间态不伪造**
 * 这个 hook 只管**按钮**的状态。「这条构建已经取消了」这件事**只有一个来源**——
 * 服务端在终态事件里说 `canceled`（界面由 `statusVisual` 读出来）。
 * 所以这里**不写**任何"把 job 的状态改成 canceled"的代码：一旦写了，点下确认的那一瞬间
 * 界面就会显示「已取消」，而 manager 可能根本没收到、或者拒绝了。
 * 用户看到的是一个**它自己编的**终态，而失败再也不会被看见。
 *
 * ## 三个状态
 * - `isPending(id)`：已请求，还在等 manager 确认（按钮「取消中…」禁用）；
 * - `isUnconfirmed(id)`：超过 {@link CANCEL_UNCONFIRMED_MS} 仍没有终态 ⇒ 按钮**恢复可点**、
 *   title 提示可重试，**并再发一条 toast**（"发出去的请求石沉大海"与"还在处理"在界面上必须能区分）。
 *   ⚠️ 只改按钮/title 是不够的：用户盯着的是他刚点过的那颗按钮之外的地方，
 *   而"按钮悄悄变回可点"与"什么都没发生"看起来一样；
 * - 都不是：可以点。
 *
 * ⚠️ 记账用 job id：job 一旦到终态就把它从表里删掉（**不保留**）——
 * 留着的话下次同名 id 复用（runId 不会复用，但 runId → jobId 的替换会）会立刻显示成
 * "取消中"。
 */

/** 超过这个时间还没有终态 ⇒ 认为"manager 未确认"，允许重试。 */
export const CANCEL_UNCONFIRMED_MS = 30_000

export interface CancelController {
  /** 已请求、还在等终态。 */
  isPending: (id: string) => boolean
  /** 超过 30 秒仍无终态（按钮恢复可点 + 提示可重试）。 */
  isUnconfirmed: (id: string) => boolean
  /** 走确认框 → POST。返回是否真的发出了请求。 */
  request: (id: string) => Promise<boolean>
}

export function useCancel({
  jobs,
  nowMs,
  ask,
  toast,
  onOutcome,
}: {
  /** `/api/jobs` 的投影（用来发现"已经到终态了"）。 */
  jobs: Job[]
  /** 当前时刻（外壳的 `useNow(1000)`）——**不在这里另起一个计时器**。 */
  nowMs: number
  ask: Confirm['ask']
  toast: (t: string, k?: 'info' | 'error') => void
  /**
   * 每次请求的结局：成功传 `null`，失败传 `ActionFailure`。
   *
   * ⚠️ 为什么不是"失败回调"而是"结局回调"：toast 1.8 秒就消失，而**常驻的失败框必须
   * 在下一次成功时被清掉**（否则那条旧错误会一直挂在一个已经好了的界面上）。
   * 两个方向都要通知，所以是"结局"而不是"失败"。
   */
  onOutcome?: (f: ActionFailure | null) => void
}): CancelController {
  /** jobId → 请求发出的时刻。 */
  const [requested, setRequested] = useState<Record<string, number>>({})
  const inflight = useRef<Set<string>>(new Set())
  // 🔴 记账必须用**调用方的钟**（`nowMs`），不能用 `Date.now()`：
  // 两者混着用的话，"过了多久"永远算不对（调用方传的是它自己的 now，
  // 而这里记的是墙上时间），而症状是"取消中"永不超时——看起来像功能没做。
  // 用 ref 而不是把 nowMs 放进 useCallback 依赖：否则 `request` 每秒换一个引用。
  const nowRef = useRef(nowMs)
  nowRef.current = nowMs

  // 到终态 ⇒ 从表里删掉（**必须**：否则按钮会一直"取消中"，而终态已经由服务端给出）。
  useEffect(() => {
    setRequested((prev) => {
      const ids = Object.keys(prev)
      if (!ids.length) return prev
      const terminal = new Set(jobs.filter((j) => CONCLUDED_STATUSES.has(statusOf(j))).map((j) => j.id))
      const kept: Record<string, number> = {}
      let dropped = false
      for (const id of ids) {
        if (terminal.has(id)) dropped = true
        else kept[id] = prev[id]
      }
      return dropped ? kept : prev
    })
  }, [jobs])

  /**
   * 跨越 {@link CANCEL_UNCONFIRMED_MS} 阈值的那一刻 ⇒ **发一次** toast（视觉-qa 的 m14）。
   *
   * 🔴 三件事必须一起做，少一件这条提示就是"看起来有、其实没有"：
   * - **只在跨越那一刻发**（`firedRef` 记账）：`nowMs` 每秒变一次，不记账的话这条 toast
   *   会**每秒重发一次**——而"每秒闪一条"和"只发了一条"在只看最终屏幕时长得一样；
   * - **排除已经有终态的**：上面那个 effect 是异步收尾的（`setRequested` 要等下一次 commit），
   *   中间那一帧里 `requested` 还留着它 ⇒ 会在"其实已经取消了"的时候弹"未确认"；
   * - **id 离开 `requested` 时把记账清掉**：jobId 会被复用（runId → jobId 的替换），
   *   留着的话下一次取消**再也提示不出来**。
   */
  const firedRef = useRef<Set<string>>(new Set())
  useEffect(() => {
    for (const id of [...firedRef.current]) if (!(id in requested)) firedRef.current.delete(id)
    const ids = Object.keys(requested)
    if (!ids.length) return
    const terminal = new Set(jobs.filter((j) => CONCLUDED_STATUSES.has(statusOf(j))).map((j) => j.id))
    for (const id of ids) {
      if (nowMs - requested[id] <= CANCEL_UNCONFIRMED_MS) continue
      if (terminal.has(id)) continue
      if (firedRef.current.has(id)) continue
      firedRef.current.add(id)
      toast('manager 未确认，可重试')
    }
  }, [requested, nowMs, jobs, toast])

  const request = useCallback(
    async (id: string) => {
      if (inflight.current.has(id)) return false
      inflight.current.add(id)
      try {
        const job = jobs.find((j) => j.id === id)
        const cmd = fmtForgeCommand(job?.command)
        const ok = await ask({
          title: '取消这次构建？',
          // 文案与设计稿一致：说清"不可撤销"与"产物会被丢弃"，而不是只说"确定吗"。
          message: `${cmd || id}\n\n正在运行的构建会被要求停止；已经产生的产物会被丢弃。取消请求发给 manager，不可撤销。`,
          confirmLabel: '取消构建',
          // 左边那颗按钮**不叫「取消」**：这一屏上"取消"有两个意思（取消构建 / 取消这个对话框），
          // 设计稿给的是「继续等」。确认键则走 destructive 语气（不可逆动作，不是黑底 primary）。
          cancelLabel: '继续等',
          tone: 'destructive',
        })
        if (!ok) return false
        const r = await postCancel(id)
        if (!r.ok) {
          // `exitCode` 有值 ⇒ 命令跑到了、是它自己拒的（例如这条已经终态）——
          // 与"没送到 daemon"分开说（见 `api.writeFailureText`）。
          // 同时交给外壳放一块**常驻**的框：toast 1.8 秒就没了，而 `stderr`（原始机器码）
          // 只在它自己的字段里、必须有个能停留且**可发现**的入口。
          onOutcome?.(toActionFailure(r, '取消'))
          toast(toActionFailure(r, '取消').error, 'error')
          return false
        }
        onOutcome?.(null)
        setRequested((prev) => ({ ...prev, [id]: nowRef.current }))
        return true
      } catch (e) {
        toast('取消失败（daemon 不可达？）：' + String((e as Error)?.message ?? e), 'error')
        return false
      } finally {
        inflight.current.delete(id)
      }
    },
    [jobs, ask, toast, onOutcome],
  )

  const isPending = useCallback(
    (id: string) => {
      const at = requested[id]
      if (at == null) return false
      return nowMs - at <= CANCEL_UNCONFIRMED_MS
    },
    [requested, nowMs],
  )

  const isUnconfirmed = useCallback(
    (id: string) => {
      const at = requested[id]
      if (at == null) return false
      return nowMs - at > CANCEL_UNCONFIRMED_MS
    },
    [requested, nowMs],
  )

  return { isPending, isUnconfirmed, request }
}
