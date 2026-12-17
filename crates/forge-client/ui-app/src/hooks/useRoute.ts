import { useCallback, useEffect, useState } from 'react'
import { parseRoute, readFlagParam, writeFlagParam, type Route } from '@/lib/route'

/**
 * 极简路由：只做「当前 pathname → Route」的投影 + 一个 push/replace 封装。
 *
 * 🔴 有意**不引入 react-router**：本页的路由不是常规路由，它带着三条历史怪癖
 * （query 覆盖 path、项目名未知时不动 URL、拿到 jobs 后 replaceState 自愈）——
 * 这三条旧页面都有实测记录，是「确定性行为，别当 bug 修」。把它们塞进 react-router
 * 的 route 匹配模型反而更绕，而显式实现只有这么多行。
 */
export function useRoute(): { route: Route; navigate: (path: string, opts?: { replace?: boolean }) => void } {
  const [route, setRoute] = useState<Route>(() => parseRoute(window.location.pathname))

  useEffect(() => {
    const onPop = () => setRoute(parseRoute(window.location.pathname))
    window.addEventListener('popstate', onPop)
    return () => window.removeEventListener('popstate', onPop)
  }, [])

  const navigate = useCallback((path: string, opts?: { replace?: boolean }) => {
    // 自愈用 replaceState（原地改写）：pushState 会在历史里塞一条用户没去过的记录，
    // 后退要按两次还像没反应。
    if (opts?.replace) window.history.replaceState(null, '', path)
    else window.history.pushState(null, '', path)
    // 🔴 `path` **可以带 query**（`withViewFlags` 就是靠它把 `?log=max` 带过去的），
    // 而 `parseRoute` 要的是**纯 pathname**——直接喂进去的话
    // `/demo/job_a2?log=max` 会被 split 成 ['demo', 'job_a2?log=max']，
    // 于是 `route.job` 变成 `job_a2?log=max`：侧栏认不出这个 id、选中被清空，
    // 而 URL 看起来完全正常（2026-09-11 实测踩到，App.test.tsx 里有回归钉）。
    setRoute(parseRoute(path.split('?')[0]))
  }, [])

  return { route, navigate }
}

/** 启动时的 `?job=` 兼容：query 覆盖 path（见 lib/route.ts 文件头 ④）。 */
export function initialSelectedJob(): string | null {
  const q = new URLSearchParams(window.location.search).get('job')
  if (q) return q
  return parseRoute(window.location.pathname).job
}

/**
 * 开关型 query 状态（`?log=max` / `?view=raw`）：`[值, 设置器]`。
 *
 * 三件事缺一不可：
 * - **初值从 URL 读**：这样分享出去的 `?log=max` 深链点开就是全屏；
 * - **写回 URL 用 `replaceState`**（`writeFlagParam`）：它是视图状态，不是"用户去过的新位置"，
 *   走 pushState 会让后退键变成"退出全屏"而不是"回上一页"；
 * - **监听 popstate**：浏览器后退/前进改了 URL 时界面要跟着变
 *   （只写不读的话，后退会让 URL 与界面分叉，而两边各自看都正常）。
 */
export function useUrlFlag(name: string, value: string): [boolean, (on: boolean) => void] {
  const [on, setOn] = useState(() => readFlagParam(name, value))

  useEffect(() => {
    const onPop = () => setOn(readFlagParam(name, value))
    window.addEventListener('popstate', onPop)
    return () => window.removeEventListener('popstate', onPop)
  }, [name, value])

  const set = useCallback(
    (next: boolean) => {
      writeFlagParam(name, value, next)
      setOn(next)
    },
    [name, value],
  )

  return [on, set]
}
