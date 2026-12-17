// manager/web/src/pages/webhooks.tsx —— 告警通知中心（通知通道 / 告警订阅 / 投递历史）
//
// 侧边栏独立入口，位于「设置」之上，使用 shadcn Tabs（radix-nova 圆角标签槽）
// 通过 URL query `?tab=` 同步三个面板：
// - channels（默认）：通知通道与 Webhook 目标
// - subscriptions：个人告警自助订阅（与 /subscribe 共享组件）+ 团队订阅概览
// - deliveries：投递历史记录

import { useSearchParams } from 'react-router-dom'
import { Bell } from 'lucide-react'
import { Localized, useLocale } from '@/lib/i18n'
import { SelfSubscribePanel } from '@/components/self-subscribe-panel'
import {
  PersonalSubscriptionsAdminPanel,
  WebhookDeliveriesPanel,
  WebhookTargetsPanel,
} from '@/components/webhook-panels'
import { Tabs, TabsContent, TabsList, TabsTrigger } from '@/components/ui/tabs'

type WebhooksTab = 'channels' | 'subscriptions' | 'deliveries'

function parseWebhooksTab(raw: string | null): WebhooksTab {
  if (raw === 'subscriptions' || raw === 'deliveries') return raw
  return 'channels'
}

export default function Webhooks() {
  const { t } = useLocale()
  const [searchParams, setSearchParams] = useSearchParams()
  const activeTab = parseWebhooksTab(searchParams.get('tab'))

  const selectTab = (nextTab: WebhooksTab) => {
    const next = new URLSearchParams(searchParams)
    if (nextTab === 'channels') {
      next.delete('tab')
    } else {
      next.set('tab', nextTab)
    }
    setSearchParams(next)
  }

  return (
    <Tabs
      value={activeTab}
      onValueChange={(value) => selectTab(parseWebhooksTab(value))}
      className="space-y-6"
    >
      <header className="flex flex-wrap items-end justify-between gap-4 border-b border-zinc-200 pb-4">
        <div>
          <p className="mb-1 text-sm text-zinc-500">
            <Localized
              zh="主动监控、个人订阅与消息推送"
              en="Proactive monitoring, subscriptions & notifications"
            />
          </p>
          <h1 className="flex items-center gap-2 text-2xl font-semibold tracking-tight">
            <Bell className="size-5 text-zinc-700" aria-hidden="true" />
            {t('webhooks')}
          </h1>
        </div>

        <TabsList>
          <TabsTrigger value="channels" className="px-3">
            <Localized zh="通知通道" en="Channels" />
          </TabsTrigger>
          <TabsTrigger value="subscriptions" className="px-3">
            <Localized zh="告警订阅" en="Subscriptions" />
          </TabsTrigger>
          <TabsTrigger value="deliveries" className="px-3">
            <Localized zh="投递历史" en="Deliveries" />
          </TabsTrigger>
        </TabsList>
      </header>

      <TabsContent value="channels" className="mt-0">
        {activeTab === 'channels' && <WebhookTargetsPanel />}
      </TabsContent>

      <TabsContent value="subscriptions" className="mt-0">
        {activeTab === 'subscriptions' && (
          <div className="space-y-8">
            <SelfSubscribePanel embedded />
            <div className="border-t border-zinc-200 pt-6">
              <PersonalSubscriptionsAdminPanel />
            </div>
          </div>
        )}
      </TabsContent>

      <TabsContent value="deliveries" className="mt-0">
        {activeTab === 'deliveries' && <WebhookDeliveriesPanel />}
      </TabsContent>
    </Tabs>
  )
}
