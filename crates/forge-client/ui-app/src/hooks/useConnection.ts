import { useCallback, useEffect, useRef, useState } from 'react'
import { fetchHealth } from '@/lib/api'

/**
 * 「本机 daemon 还在不在」——**唯一的一份判据**（设计稿 §5.2 的「与本机 forge 断开」）。
 *
 * ## 为什么需要一个专门的探针
 * 这个页面本身就是 daemon 发的（`GET /` 由 UI server 提供），所以"页面还开着、daemon 已经没了"
 * 是**真实存在**的状态：页面不会自己消失，而它的每一条数据通道（3s 轮询 `/api/jobs`、
 * 每条 job 的 SSE、写端点）都会静默失败。没有这一层的话，用户在断连后看到的是
 * **一屏一直不更新的旧数据**——它会看起来"构建还在跑"，因为列表里那条确实还写着 `running`。
 *
 * ## 判据用的是 `/api/health`（不吃 cookie 的探活口）
 * 不用 `/api/jobs` 的失败当判据：那个请求还有别的失败原因（服务端 5xx、解析错），
 * 而这一层要回答的仅仅是"**daemon 这个进程还答不答话**"。两个问题混在一起，
 * 断连横幅会在一个与连接无关的故障上亮起来。
 *
 * ## 退避：1s → 2s → 4s → 8s → 15s（封顶）
 * 设计稿明写「指数退避 1s→…≤15s 重连」。为什么要退避而不是一直 1s：daemon 被用户
 * `Ctrl-C` 关掉之后可能几分钟才回来，而**每 1 秒一次的探活 × 同时开着的几个页面**
 * 是一个自己给自己制造的负载（本机 HTTP server 是单进程 axum）。
 * 连上时按 {@link CONNECTED_POLL_MS} 平频探测——那才是"要尽早发现它掉了"的那一侧。
 *
 * ⚠️ **本 hook 只回答"连得上吗"**。数据不清空、写按钮禁用、横幅——都在外壳那一层，
 * 因为它们是**策略**（哪些动作算写操作）而不是**事实**。
 */

/** 连得上时的探测间隔。 */
export const CONNECTED_POLL_MS = 5000
/** 断开后的首次重试间隔（设计稿的 1s）。 */
export const BACKOFF_START_MS = 1000
/** 退避上限（设计稿的 ≤15s）。 */
export const BACKOFF_MAX_MS = 15000

/**
 * 连续失败 `failures` 次之后，下一次探测该等多久（毫秒）。
 *
 * 纯函数、单独测：把这条曲线钉住才有意义——"退避到 15s 封顶"是个**可断言的数**，
 * 写在 `setTimeout` 里就只能靠读代码。
 */
export function backoffDelayMs(failures: number): number {
  if (failures <= 0) return CONNECTED_POLL_MS
  // 2 的幂直接算：1s、2s、4s、8s、15s（8s 再翻倍就超上限，被 min 夹住，之后一直是 15s）。
  return Math.min(BACKOFF_START_MS * 2 ** (failures - 1), BACKOFF_MAX_MS)
}

export interface Connection {
  /** `null` = **第一次探测还没回来**（"还不知道"，不是"断了"）。 */
  connected: boolean | null
  /** 连续失败次数（0 = 正常）。横幅可以据此区分"刚断"与"断了很久"。 */
  failures: number
  /** 探测请求**正在飞**（设计稿的「正在重试…」）。 */
  probing: boolean
  /** 下一次探测的间隔（ms）——与 `failures` 同源，横幅据此说"X 秒后重试"。 */
  nextProbeMs: number
  /** 立刻重试一次（不走退避）。 */
  probeNow: () => void
}

export function useConnection(): Connection {
  const [state, setState] = useState<{ connected: boolean | null; failures: number; probing: boolean }>({
    connected: null,
    failures: 0,
    probing: false,
  })
  const timerRef = useRef<number | null>(null)
  /** 由 effect 装上的"立刻探测"入口（`probeNow` 要一个稳定引用，不能把 probe 塞进 state）。 */
  const probeNowRef = useRef<() => void>(() => {})

  useEffect(() => {
    let alive = true
    let failures = 0

    const schedule = (ms: number): void => {
      timerRef.current = window.setTimeout(probe, ms)
    }
    const probe = (): void => {
      setState((s) => (s.probing ? s : { ...s, probing: true }))
      fetchHealth()
        .then(() => {
          if (!alive) return
          failures = 0
          setState({ connected: true, failures: 0, probing: false })
          schedule(CONNECTED_POLL_MS)
        })
        .catch(() => {
          if (!alive) return
          failures += 1
          setState({ connected: false, failures, probing: false })
          schedule(backoffDelayMs(failures))
        })
    }

    probeNowRef.current = () => {
      if (!alive) return
      if (timerRef.current != null) window.clearTimeout(timerRef.current)
      probe()
    }
    probe()

    return () => {
      // 🔴 卸载后必须停止：`setTimeout` 链不会自己结束（每次回调都会再排一个），
      // 不停的话测试里表现为"卸载后 fetch 还在涨"，真机上表现为关掉标签页后还有探活。
      alive = false
      if (timerRef.current != null) window.clearTimeout(timerRef.current)
    }
  }, [])

  const probeNow = useCallback(() => probeNowRef.current(), [])
  return { ...state, nextProbeMs: backoffDelayMs(state.failures), probeNow }
}
