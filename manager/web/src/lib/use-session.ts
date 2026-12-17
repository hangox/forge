// manager/web/src/lib/use-session.ts
//
// 全局登录态：GET /api/session（whoami）驱动。App 启动/刷新用它判断是否已登录、要不要跳
// /login，以及渲染身份/危险按钮要用的 role（05 篇「角色与危险操作」）。

import { useQuery } from '@tanstack/react-query'
import { api } from './api'

export function useSession() {
  const query = useQuery({
    queryKey: ['session'],
    queryFn: api.session.whoami,
    retry: false,
    staleTime: 30_000,
  })

  const session = query.data ?? null
  return {
    session,
    isLoading: query.isLoading,
    isAdmin: session?.role === 'admin',
    refetch: query.refetch,
  }
}
