// manager/web/src/pages/subscribe.tsx —— 个人告警自助订阅公开入口（docs/design/46 §7.4）
//
// 仅面向未登录控制台的同事使用（例如从 POPO 机器人快捷菜单跳入）：
// - 若当前浏览器已登录控制台，自动重定向至 `/webhooks?tab=subscriptions`（并透传 ?token=），
//   避免同一个能力在登录态下出现两套互不连通的界面；
// - 若未登录，则展示简洁的免登录外壳与 `SelfSubscribePanel`。

import { Link, Navigate, useSearchParams } from 'react-router-dom'
import { ArrowLeft } from 'lucide-react'
import { LanguageSwitcher, Localized, useLocale } from '@/lib/i18n'
import { useSession } from '@/lib/use-session'
import { SelfSubscribePanel } from '@/components/self-subscribe-panel'

export default function Subscribe() {
  const { t } = useLocale()
  const { session, isLoading } = useSession()
  const [searchParams] = useSearchParams()

  if (isLoading) {
    return (
      <div className="flex min-h-screen items-center justify-center bg-zinc-50 text-xs text-zinc-400">
        {t('loading')}
      </div>
    )
  }

  if (session) {
    const rawToken = (searchParams.get('token') ?? '').trim()
    const target = rawToken
      ? `/webhooks?tab=subscriptions&token=${encodeURIComponent(rawToken)}`
      : '/webhooks?tab=subscriptions'
    return <Navigate to={target} replace />
  }

  return (
    <div className="min-h-screen bg-zinc-50 px-4 py-8 text-zinc-900">
      <div className="mx-auto max-w-2xl space-y-6">
        <header className="flex flex-wrap items-center justify-between gap-3">
          <div className="flex items-center gap-2.5">
            <img src="/favicon.svg" alt="Forge" className="size-8 shrink-0" />
            <div>
              <h1 className="text-lg font-semibold tracking-tight text-zinc-950">
                <Localized zh="Forge Runner 告警自助订阅" en="Forge Runner Alert Self-Subscription" />
              </h1>
              <p className="text-xs text-zinc-500">
                <Localized
                  zh="无需加入群聊，通过 POPO 应用机器人私聊直接订阅你关注的构建机告警。"
                  en="Subscribe via POPO App Robot direct messages without joining any group chat."
                />
              </p>
            </div>
          </div>

          <div className="flex items-center gap-3">
            <LanguageSwitcher />
            <Link
              to="/"
              className="inline-flex items-center gap-1 rounded-md border border-zinc-200 bg-white px-2.5 py-1 text-xs text-zinc-600 hover:bg-zinc-100 hover:text-zinc-900"
            >
              <ArrowLeft className="size-3.5" aria-hidden="true" />
              <Localized zh="控制台" en="Console" />
            </Link>
          </div>
        </header>

        <SelfSubscribePanel />
      </div>
    </div>
  )
}
