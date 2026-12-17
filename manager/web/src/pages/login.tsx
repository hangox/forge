// manager/web/src/pages/login.tsx —— 登录页（05 篇「登录页」）
//
// 居中一张卡：logo + 单个密码输入框（贴 token）+ 进入按钮 → POST /api/session。
// 错误显示"token 无效或已吊销"。无注册、无找回。
//
// 🔴 批次 0（`docs/design/31` §713/§246）：登录成功后跳去 `?returnTo=` 指定的位置，不再
// 写死 `/`。**`returnTo` 是 URL 查询参数——真正攻击者可控的开放重定向面**（跟
// `job-detail.tsx` 的 `state.from` 不同，那个只存在于 react-router 内存态、URL 里设不进去，
// 见 `lib/safe-internal-path.ts` 模块头）。所以这里必须调 `lib/auth-redirect.ts` 的
// `resolveReturnTo`（内部走 `resolveSameOriginPath`：已有 29 条单测 + 三条独立判据——
// 前缀要求 / 同源要求 / 返回值不许以 `//` 开头），**不能自己再手写一遍前缀判断**——那正是
// 这个模块最初要根治的问题。
// fallback 是 `/`：没有 `returnTo`（判据③）与 `returnTo` 未通过校验（判据④）都落在这里，
// 两种情况对用户呈现的结果相同，不需要区分。
//
// 🔴 **不要在这里内联 `resolveSameOriginPath(...)`**——之前这里直接写过一行
// `resolveSameOriginPath(searchParams.get('returnTo'), window.location.origin, '/')`，
// reviewer §㊱ 复核指出：这一步"读取 + 校验"完全没有测试覆盖（`vitest.config.ts` 只收
// `web/src/lib/**`，`pages/*.tsx` 结构上跑不了 `.test.ts`），参数顺序/fallback 值/query key
// 拼错这类接线错误没有任何东西会响。`resolveReturnTo` 是专门抽出来钉住这条接线的纯函数，
// 用它、不要绕过它。
//
// `returnTo` 同时用在两处：已登录时的早退（`<Navigate>`，比如已登录用户点了一条带
// `?returnTo=` 的分享链接）与登录成功后的 `navigate()`——两处共用同一个 `resolveReturnTo`
// 调用结果，不重复解析。

import { useState, type FormEvent } from 'react'
import { Link, Navigate, useNavigate, useSearchParams } from 'react-router-dom'
import { useQueryClient } from '@tanstack/react-query'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { Card, CardContent, CardHeader } from '@/components/ui/card'
import { ApiError, api } from '@/lib/api'
import { useSession } from '@/lib/use-session'
import { resolveReturnTo } from '@/lib/auth-redirect'
import { LanguageSwitcher, Localized, useLocale } from '@/lib/i18n'

export default function Login() {
  const { t, locale } = useLocale()
  const { session, isLoading } = useSession()
  const qc = useQueryClient()
  const navigate = useNavigate()
  const [searchParams] = useSearchParams()
  const returnTo = resolveReturnTo(searchParams, window.location.origin)
  const [token, setToken] = useState('')
  const [error, setError] = useState<ApiError | string | null>(null)
  const [pending, setPending] = useState(false)

  if (!isLoading && session) {
    return <Navigate to={returnTo} replace />
  }

  const handleSubmit = async (e: FormEvent) => {
    e.preventDefault()
    setPending(true)
    setError(null)
    try {
      const result = await api.session.login(token)
      qc.setQueryData(['session'], result)
      navigate(returnTo, { replace: true })
    } catch (err) {
      if (err instanceof ApiError && err.code === 'BAD_TOKEN') {
        setError(err)
      } else {
        setError(err instanceof Error ? err.message : String(err))
      }
    } finally {
      setPending(false)
    }
  }

  return (
    <div className="flex min-h-screen items-center justify-center bg-zinc-50 px-4">
      <Card className="w-full max-w-sm">
        <CardHeader className="items-center text-center">
          <div className="self-end"><LanguageSwitcher /></div>
          {/* 2026-09-10：跟 layout.tsx 侧边栏同一次补——这里也是当初手写的黑方块占位符，
              一直没接上 favicon.svg 那个正式品牌图标。 */}
          <img src="/favicon.svg" alt="Forge" className="mb-2 size-10 shrink-0" />
          <h1 className="text-lg font-semibold tracking-tight">forge manager</h1>
          <p className="text-sm text-zinc-500">{t('loginPrompt')}</p>
        </CardHeader>
        <CardContent>
          <form className="space-y-4" onSubmit={handleSubmit}>
            <Input
              type="password"
              placeholder="token"
              autoFocus
              value={token}
              onChange={(e) => setToken(e.target.value)}
              aria-label="token"
            />
            {error && <p className="text-sm text-red-600">{error instanceof ApiError ? error.localizedMessage(locale) : error}</p>}
            <Button type="submit" className="w-full" disabled={pending || token.length === 0}>
              {pending ? t('loading') : t('login')}
            </Button>
          </form>
          <div className="mt-4 border-t border-zinc-100 pt-3 text-center">
            <Link to="/subscribe" className="text-xs text-zinc-500 hover:text-zinc-900 hover:underline">
              <Localized zh="个人 POPO 告警自助订阅 →" en="Self-service POPO alert subscription →" />
            </Link>
          </div>
        </CardContent>
      </Card>
    </div>
  )
}
