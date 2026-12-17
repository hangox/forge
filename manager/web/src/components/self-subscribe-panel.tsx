// manager/web/src/components/self-subscribe-panel.tsx —— 个人告警自助订阅核心面板
//
// 同时服务两个入口：
// 1. `/webhooks?tab=subscriptions`（已登录成员在告警通知中心内配置个人订阅）
// 2. `/subscribe`（无控制台账号的同事通过 POPO Magic Link 免登录自助订阅）

import { useEffect, useState, type FormEvent } from 'react'
import { useSearchParams } from 'react-router-dom'
import {
  Bell,
  CheckCircle2,
  Mail,
  Send,
  ShieldCheck,
  Trash2,
  TriangleAlert,
  XCircle,
} from 'lucide-react'
import { useMutation, useQuery } from '@tanstack/react-query'
import { ALL_SUBSCRIBABLE_EVENTS } from '@/lib/alert-events'
import { ApiError, api } from '@/lib/api'
import { Localized, useLocale, type Locale } from '@/lib/i18n'
import { cn } from '@/lib/utils'
import { AlertRuleFields } from '@/components/alert-rule-fields'
import { ConfirmDialog } from '@/components/confirm-dialog'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from '@/components/ui/card'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import { Switch } from '@/components/ui/switch'
import type { SubscribableAlertEventType } from '@schema'

function formatPublicError(err: unknown, locale: Locale): string {
  if (err instanceof ApiError) {
    if (locale === 'zh-CN') return err.rawMessage || err.localizedMessage(locale)
    if (err.status === 401 || err.code === 'BAD_TOKEN') {
      return 'Your verification link is invalid or expired. Please request a new POPO card link.'
    }
    if (err.status === 429) {
      return 'Too many requests. Please wait a moment before trying again.'
    }
    if (err.status === 400 || err.code === 'INVALID_BODY') {
      return 'Invalid request or email address, or POPO app robot delivery is unavailable.'
    }
    return `Request failed (${err.code}).`
  }
  if (locale === 'zh-CN') return err instanceof Error ? err.message : String(err)
  return 'Request failed. Please check your connection and try again.'
}

export function SelfSubscribePanel({ embedded = false }: { embedded?: boolean }) {
  const { locale, t } = useLocale()
  const [searchParams] = useSearchParams()
  // 首次挂载时读取一次性 token 并立刻从 URL 地址栏剥离（保留 ?tab= 等其余参数），避免留在浏览器历史记录或截图中。
  const [token] = useState<string>(() => (searchParams.get('token') ?? '').trim())

  useEffect(() => {
    const raw = searchParams.get('token')
    if (raw) {
      const nextParams = new URLSearchParams(window.location.search)
      nextParams.delete('token')
      const qs = nextParams.toString()
      const nextUrl = `${window.location.pathname}${qs ? `?${qs}` : ''}${window.location.hash}`
      window.history.replaceState(window.history.state, '', nextUrl)
    }
  }, [searchParams])

  // Step 1 状态（申请 POPO 验证卡片）
  const [emailInput, setEmailInput] = useState('')
  const [linkSentEmail, setLinkSentEmail] = useState<string | null>(null)
  const [linkExpiresMin, setLinkExpiresMin] = useState(30)
  const [cooldownLeftSec, setCooldownLeftSec] = useState(0)
  const [step1Error, setStep1Error] = useState<string | null>(null)

  useEffect(() => {
    if (cooldownLeftSec <= 0) return
    const timer = window.setInterval(() => {
      setCooldownLeftSec((prev) => (prev <= 1 ? 0 : prev - 1))
    }, 1000)
    return () => window.clearInterval(timer)
  }, [cooldownLeftSec])

  // Step 2 草稿状态（仅保存用户显式改过后的值，未改时直接派生自服务端数据）
  const [draft, setDraft] = useState<{
    sourceKey: string
    enabled: boolean
    events: SubscribableAlertEventType[]
    tags: string[]
    cooldownSeconds: number
  } | null>(null)
  const [step2Notice, setStep2Notice] = useState<string | null>(null)
  const [step2Error, setStep2Error] = useState<string | null>(null)
  const [testOutcome, setTestOutcome] = useState<{ ok: boolean; detail: string } | null>(null)

  const metaQuery = useQuery({
    queryKey: ['public-subscriptions', 'meta'],
    queryFn: api.publicSubscriptions.meta,
    retry: 1,
  })

  const meQuery = useQuery({
    queryKey: ['public-subscriptions', 'me', token],
    queryFn: () => api.publicSubscriptions.getMe(token),
    enabled: token.length > 0,
    retry: false,
  })

  const serverSourceKey = meQuery.data
    ? `${meQuery.data.email}:${meQuery.data.subscription?.updatedAt ?? 'new'}`
    : 'none'
  const activeDraft = draft && draft.sourceKey === serverSourceKey ? draft : null
  const enabled = activeDraft ? activeDraft.enabled : (meQuery.data?.subscription?.enabled ?? true)
  const selectedEvents: SubscribableAlertEventType[] = activeDraft
    ? activeDraft.events
    : (meQuery.data?.subscription?.events ? [...meQuery.data.subscription.events] : [...ALL_SUBSCRIBABLE_EVENTS])
  const selectedTags = activeDraft
    ? activeDraft.tags
    : (meQuery.data?.subscription?.runnerTagsFilter ? [...meQuery.data.subscription.runnerTagsFilter] : [])
  const cooldownSeconds = activeDraft ? activeDraft.cooldownSeconds : (meQuery.data?.subscription?.cooldownSeconds ?? 300)

  const updateDraft = (patch: Partial<{
    enabled: boolean
    events: SubscribableAlertEventType[]
    tags: string[]
    cooldownSeconds: number
  }>) => {
    setDraft({
      sourceKey: serverSourceKey,
      enabled: patch.enabled ?? enabled,
      events: patch.events ?? selectedEvents,
      tags: patch.tags ?? selectedTags,
      cooldownSeconds: patch.cooldownSeconds ?? cooldownSeconds,
    })
  }

  const tokenExpired =
    token.length > 0 && meQuery.isError && meQuery.error instanceof ApiError && meQuery.error.status === 401

  const requestLinkMutation = useMutation({
    mutationFn: async (targetEmail: string) => api.publicSubscriptions.requestLink(targetEmail.trim()),
    onMutate: () => {
      setStep1Error(null)
    },
    onSuccess: (res, targetEmail) => {
      setLinkSentEmail(targetEmail.trim().toLowerCase())
      setLinkExpiresMin(Math.max(1, Math.round(res.expiresInSeconds / 60)))
      setCooldownLeftSec(60)
    },
    onError: (err) => {
      setStep1Error(formatPublicError(err, locale))
    },
  })

  const saveMutation = useMutation({
    mutationFn: () =>
      api.publicSubscriptions.saveMe(token, {
        enabled,
        events: selectedEvents,
        runnerTagsFilter: selectedTags,
        cooldownSeconds,
      }),
    onMutate: () => {
      setStep2Error(null)
      setStep2Notice(null)
    },
    onSuccess: async () => {
      setDraft(null)
      setStep2Notice(
        locale === 'en-US'
          ? 'Subscription saved and activated immediately.'
          : '个人订阅设置已保存，立即生效。',
      )
      await meQuery.refetch()
    },
    onError: (err) => {
      setStep2Error(formatPublicError(err, locale))
    },
  })

  const testMutation = useMutation({
    mutationFn: () => api.publicSubscriptions.sendTest(token),
    onMutate: () => {
      setStep2Error(null)
      setTestOutcome(null)
    },
    onSuccess: (res) => {
      if (res.ok) {
        setTestOutcome({
          ok: true,
          detail:
            locale === 'en-US'
              ? `Test POPO card sent (${res.durationMs}ms). Please check your POPO chat.`
              : `测试卡片已发送至你的 POPO 单聊窗口（${res.durationMs}ms）。`,
        })
      } else {
        setTestOutcome({
          ok: false,
          detail:
            locale === 'en-US'
              ? 'Failed to deliver POPO test message. Verify robot visibility for your account.'
              : res.errorMessage ?? '测试发送失败，请确认账号在机器人可见范围内。',
        })
      }
    },
    onError: (err) => {
      setTestOutcome({
        ok: false,
        detail: formatPublicError(err, locale),
      })
    },
  })

  const removeMutation = useMutation({
    mutationFn: () => api.publicSubscriptions.removeMe(token),
    onMutate: () => {
      setStep2Error(null)
      setStep2Notice(null)
    },
    onSuccess: async () => {
      setDraft(null)
      setTestOutcome(null)
      setStep2Notice(
        locale === 'en-US'
          ? 'Your subscription has been removed. You will no longer receive POPO alerts.'
          : '已退订并删除个人告警配置，后续不再向你推送告警。',
      )
      await meQuery.refetch()
    },
    onError: (err) => {
      setStep2Error(formatPublicError(err, locale))
    },
  })

  const handleRequestSubmit = (e: FormEvent) => {
    e.preventDefault()
    if (!emailInput.trim() || cooldownLeftSec > 0) return
    requestLinkMutation.mutate(emailInput)
  }

  const showVerifiedStep = token.length > 0 && meQuery.data !== undefined && !tokenExpired
  const availableTags = metaQuery.data?.availableTags ?? []

  return (
    <div className={cn('space-y-6', embedded ? 'max-w-3xl' : 'mx-auto max-w-2xl')}>
      {metaQuery.data && !metaQuery.data.available && (
        <div className="flex items-start gap-2.5 rounded-lg border border-amber-200 bg-amber-50 px-4 py-3 text-sm text-amber-900">
          <TriangleAlert className="mt-0.5 size-4 shrink-0 text-amber-600" aria-hidden="true" />
          <div className="space-y-1">
            <p className="font-medium">
              <Localized zh="自助订阅通道尚未就绪" en="Self-subscription channel is not ready yet" />
            </p>
            <p className="text-xs text-amber-800">
              {!metaQuery.data.robotName ? (
                <Localized
                  zh="管理员尚未启用 POPO 应用机器人（popo_app），请先在「告警通知 → 通知通道」配置机器人凭据。"
                  en="Administrators have not enabled a POPO App Robot yet. Configure credentials under Webhooks -> Channels."
                />
              ) : (
                <Localized
                  zh="管理员尚未在「设置」配置「管理页外部地址（managerPublicUrl）」，暂无法生成订阅链接。"
                  en="Administrators have not configured managerPublicUrl in Settings yet."
                />
              )}
            </p>
          </div>
        </div>
      )}

        {!showVerifiedStep && (
          <Card>
            <CardHeader>
              <CardTitle className="flex items-center gap-2 text-base">
                <Mail className="size-4 text-zinc-700" aria-hidden="true" />
                <Localized zh="第一步：通过 POPO 身份验证" en="Step 1: Verify via POPO Direct Message" />
              </CardTitle>
              <CardDescription>
                <Localized
                  zh="输入你的 POPO 邮箱（支持任意绑定 POPO 的邮箱），机器人会向你的 POPO 单聊发送一张确认卡片（30 分钟有效）。如需给 POPO 群聊配置告警，可在「告警通知」直接添加群 ID 订阅。"
                  en="Enter your POPO email (any POPO-bound email works). The bot will DM you a 30-minute confirmation card. Group chats can be subscribed directly under Webhooks."
                />
              </CardDescription>
            </CardHeader>
            <CardContent className="space-y-4">
              {tokenExpired && (
                <div className="flex items-start gap-2 rounded-md border border-red-200 bg-red-50 px-3.5 py-2.5 text-sm text-red-700">
                  <XCircle className="mt-0.5 size-4 shrink-0" aria-hidden="true" />
                  <span>
                    <Localized
                      zh="当前订阅链接已失效或过期（超过 30 分钟），请在下方重新发送验证卡片。"
                      en="This verification link is invalid or expired. Please request a new link below."
                    />
                  </span>
                </div>
              )}

              {token.length > 0 && meQuery.isLoading && (
                <p className="text-sm text-zinc-500">
                  <Localized zh="正在校验订阅验证链接…" en="Verifying subscription link…" />
                </p>
              )}

              {metaQuery.data?.robotName && (
                <div className="flex items-center gap-2 rounded-md border border-zinc-200 bg-zinc-50 px-3 py-2 text-xs text-zinc-600">
                  <ShieldCheck className="size-4 text-emerald-600" aria-hidden="true" />
                  <span>
                    <Localized
                      zh={`发信机器人：${metaQuery.data.robotName}（支持 POPO 单聊直达）`}
                      en={`Sender bot: ${metaQuery.data.robotName} (POPO direct message)`}
                    />
                  </span>
                </div>
              )}

              <form className="space-y-3" onSubmit={handleRequestSubmit}>
                <div className="space-y-1.5">
                  <Label htmlFor="sub-email">
                    <Localized zh="POPO 邮箱" en="POPO Email" />
                  </Label>
                  <Input
                    id="sub-email"
                    type="email"
                    required
                    value={emailInput}
                    onChange={(e) => setEmailInput(e.target.value)}
                    placeholder={locale === 'en-US' ? 'e.g. name@company.com' : '例如：name@company.com'}
                  />
                </div>

                {step1Error && (
                  <div className="flex items-start gap-2 rounded-md border border-red-200 bg-red-50 px-3 py-2 text-xs text-red-700">
                    <TriangleAlert className="mt-0.5 size-3.5 shrink-0" aria-hidden="true" />
                    <span>{step1Error}</span>
                  </div>
                )}

                {linkSentEmail && (
                  <div className="flex items-start gap-2 rounded-md border border-emerald-200 bg-emerald-50 px-3.5 py-2.5 text-xs text-emerald-900">
                    <CheckCircle2 className="mt-0.5 size-4 shrink-0 text-emerald-600" aria-hidden="true" />
                    <div className="space-y-0.5">
                      <p className="font-medium">
                        <Localized
                          zh={`验证卡片已发送至 ${linkSentEmail}`}
                          en={`Verification card sent to ${linkSentEmail}`}
                        />
                      </p>
                      <p className="text-emerald-800">
                        <Localized
                          zh={`请打开 POPO 查找「${metaQuery.data?.robotName ?? 'Forge构建告警'}」单聊窗，点击「打开订阅管理 ↗」继续（${linkExpiresMin} 分钟内有效）。`}
                          en={`Open POPO and check your chat with "${metaQuery.data?.robotName ?? 'Forge Alert Bot'}" (valid for ${linkExpiresMin} minutes).`}
                        />
                      </p>
                    </div>
                  </div>
                )}

                <Button
                  type="submit"
                  className="w-full sm:w-auto"
                  disabled={
                    requestLinkMutation.isPending ||
                    !emailInput.trim() ||
                    cooldownLeftSec > 0 ||
                    metaQuery.data?.available === false
                  }
                >
                  <Send className="size-4" aria-hidden="true" />
                  {requestLinkMutation.isPending ? (
                    t('loading')
                  ) : cooldownLeftSec > 0 ? (
                    <Localized
                      zh={`已发送（${cooldownLeftSec}s 后可重发）`}
                      en={`Sent (retry in ${cooldownLeftSec}s)`}
                    />
                  ) : (
                    <Localized zh="发送 POPO 验证卡片" en="Send POPO Verification Card" />
                  )}
                </Button>
              </form>
            </CardContent>
          </Card>
        )}

        {showVerifiedStep && meQuery.data && (
          <Card>
            <CardHeader className="border-b border-zinc-100 pb-4">
              <div className="flex flex-wrap items-center justify-between gap-3">
                <div className="space-y-1">
                  <CardTitle className="flex items-center gap-2 text-base">
                    <Bell className="size-4 text-zinc-700" aria-hidden="true" />
                    <span>{meQuery.data.email}</span>
                    <Badge
                      variant={meQuery.data.subscribed ? 'secondary' : 'outline'}
                      className={cn(
                        meQuery.data.subscribed && 'border-emerald-200 bg-emerald-50 text-emerald-700',
                      )}
                    >
                      {meQuery.data.subscribed ? (
                        <Localized zh="已订阅" en="Subscribed" />
                      ) : (
                        <Localized zh="尚未保存" en="Not saved yet" />
                      )}
                    </Badge>
                  </CardTitle>
                  <CardDescription>
                    <Localized
                      zh="选择你关心的构建机告警事件与 Tag 范围。状态型告警边沿触发、不刷屏。"
                      en="Choose alert events and runner tags you care about. State alerts trigger on edges without spamming."
                    />
                  </CardDescription>
                </div>

                <div className="flex items-center gap-2">
                  <Label htmlFor="sub-enabled" className="text-xs text-zinc-600">
                    <Localized zh="启用接收" en="Enabled" />
                  </Label>
                  <Switch
                    id="sub-enabled"
                    checked={enabled}
                    onCheckedChange={(val) => updateDraft({ enabled: val })}
                    aria-label={locale === 'en-US' ? 'Enable alert subscription' : '启用个人告警订阅'}
                  />
                </div>
              </div>
            </CardHeader>

            <CardContent className="space-y-5 pt-5">
              {step2Notice && (
                <div className="flex items-start gap-2 rounded-md border border-emerald-200 bg-emerald-50 px-3.5 py-2.5 text-xs text-emerald-900">
                  <CheckCircle2 className="mt-0.5 size-4 shrink-0 text-emerald-600" aria-hidden="true" />
                  <span>{step2Notice}</span>
                </div>
              )}

              {step2Error && (
                <div className="flex items-start gap-2 rounded-md border border-red-200 bg-red-50 px-3.5 py-2.5 text-xs text-red-700">
                  <TriangleAlert className="mt-0.5 size-4 shrink-0" aria-hidden="true" />
                  <span>{step2Error}</span>
                </div>
              )}

              <AlertRuleFields
                events={selectedEvents}
                onEventsChange={(next) => updateDraft({ events: next })}
                tags={selectedTags}
                onTagsChange={(next) => updateDraft({ tags: next })}
                availableTags={availableTags}
                cooldownSeconds={cooldownSeconds}
                onCooldownSecondsChange={(next) => updateDraft({ cooldownSeconds: next })}
                eventColumns={2}
              />

              {testOutcome && (
                <div
                  className={cn(
                    'flex items-start gap-2 rounded-md border px-3.5 py-2.5 text-xs',
                    testOutcome.ok
                      ? 'border-emerald-200 bg-emerald-50 text-emerald-900'
                      : 'border-red-200 bg-red-50 text-red-700',
                  )}
                >
                  {testOutcome.ok ? (
                    <CheckCircle2 className="mt-0.5 size-4 shrink-0 text-emerald-600" aria-hidden="true" />
                  ) : (
                    <XCircle className="mt-0.5 size-4 shrink-0" aria-hidden="true" />
                  )}
                  <span>{testOutcome.detail}</span>
                </div>
              )}

              <div className="flex flex-wrap items-center justify-between gap-3 border-t border-zinc-100 pt-4">
                <div className="flex flex-wrap items-center gap-2">
                  <Button
                    type="button"
                    disabled={saveMutation.isPending || selectedEvents.length === 0}
                    onClick={() => saveMutation.mutate()}
                  >
                    {saveMutation.isPending ? t('loading') : <Localized zh="保存订阅" en="Save Subscription" />}
                  </Button>
                  <Button
                    type="button"
                    variant="outline"
                    disabled={testMutation.isPending}
                    onClick={() => testMutation.mutate()}
                  >
                    <Send className="size-3.5" aria-hidden="true" />
                    {testMutation.isPending ? (
                      <Localized zh="发送中…" en="Sending…" />
                    ) : (
                      <Localized zh="发送测试卡片给我" en="Send Test Card" />
                    )}
                  </Button>
                </div>

                {meQuery.data.subscribed && (
                  <ConfirmDialog
                    trigger={
                      <Button type="button" variant="outline" className="text-red-600 hover:text-red-700">
                        <Trash2 className="size-3.5" aria-hidden="true" />
                        <Localized zh="退订并删除" en="Unsubscribe" />
                      </Button>
                    }
                    title={locale === 'en-US' ? 'Unsubscribe from Forge alerts?' : '确认退订 Forge 告警？'}
                    description={
                      <Localized
                        zh={`确认移除 ${meQuery.data.email} 的个人告警订阅吗？删除后可随时重新验证恢复。`}
                        en={`Remove personal alert subscription for ${meQuery.data.email}? You can re-subscribe anytime.`}
                      />
                    }
                    confirmLabel={locale === 'en-US' ? 'Unsubscribe' : '确认退订'}
                    onConfirm={async () => {
                      await removeMutation.mutateAsync()
                    }}
                  />
                )}
              </div>
            </CardContent>
          </Card>
        )}
    </div>
  )
}
