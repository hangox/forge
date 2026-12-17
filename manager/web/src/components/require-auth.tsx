// manager/web/src/components/require-auth.tsx
//
// 路由保护：未登录重定向 /login（04 篇「App 启动时用 GET /api/session 判断登录态，配合
// react-router 的一个简单 loader/effect 做路由保护」）。用 effect 而不是 loader——数据加载
// 统一交给 TanStack Query（04 篇「路由只管切页面」），这里只是个门禁。
//
// 🔴 批次 0（`docs/design/31` §713）：跳转目标带上 `returnTo`，复用 `lib/auth-redirect.ts`
// 的 `buildLoginUrl`——不要在这里再手写一遍"拼 returnTo query"，那正是 `lib/api.ts` 的
// 整页 401 跳转已经在做的事，两处各写一份必然漂移（§67）。这条路径与 `redirectToLogin()`
// 唯一的区别是导航方式：这里用 react-router 的 `<Navigate>`（客户端路由，未登录访问的是
// SPA 内部导航，不是服务端返回的 401），后者是整页 `location.href =`（会话在已加载页面上
// 失效，需要清掉全部内存态）——但"拼 returnTo 字符串"这一步两者共用同一个函数。

import type { ReactNode } from 'react'
import { Navigate, useLocation } from 'react-router-dom'
import { useSession } from '@/lib/use-session'
import { buildLoginUrl } from '@/lib/auth-redirect'
import { Localized } from '@/lib/i18n'

export function RequireAuth({ children }: { children: ReactNode }) {
  const { session, isLoading } = useSession()
  const location = useLocation()

  if (isLoading) {
    return <div className="flex min-h-screen items-center justify-center text-sm text-zinc-400"><Localized zh="加载中…" en="Loading…" /></div>
  }
  if (!session) {
    return <Navigate to={buildLoginUrl(location.pathname + location.search)} replace />
  }
  return <>{children}</>
}
