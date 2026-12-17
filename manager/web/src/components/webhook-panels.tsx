// manager/web/src/components/webhook-panels.tsx —— 通知通道、团队与群聊订阅、投递历史面板
//
// 供告警通知中心（/webhooks?tab=channels|subscriptions|deliveries）按标签按需挂载。
// 遵循 web-design 规范（shadcn radix-nova + neutral），编辑表单直接采用页面内全宽卡片展开，不再使用狭小弹窗。

import { useState, type FormEvent } from 'react'
import {
  ArrowLeft,
  Bell,
  Check,
  CheckCircle2,
  ChevronDown,
  ChevronRight,
  Copy,
  MessageSquare,
  Pencil,
  Plus,
  RefreshCw,
  Send,
  Trash2,
  TriangleAlert,
  User,
  Users,
  X,
  XCircle,
} from 'lucide-react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import {
  ALL_SUBSCRIBABLE_EVENTS,
  EVENT_OPTIONS,
  eventLabel,
  isPopoGroupTarget,
  splitReceiversText,
} from '@/lib/alert-events'
import { api, ApiError } from '@/lib/api'
import { formatRelativeTime } from '@/lib/format'
import { Localized, useLocale } from '@/lib/i18n'
import { useSession } from '@/lib/use-session'
import { cn } from '@/lib/utils'
import { AlertRuleFields } from '@/components/alert-rule-fields'
import { ConfirmDialog } from '@/components/confirm-dialog'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from '@/components/ui/card'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from '@/components/ui/select'
import { Switch } from '@/components/ui/switch'
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from '@/components/ui/table'
import type {
  AlertSubscriptionSummary,
  SubscribableAlertEventType,
  WebhookDeliveryItem,
  WebhookFormat,
  WebhookTargetSummary,
} from '@schema'

const FORMAT_META: Record<
  WebhookFormat,
  {
    zh: string
    en: string
    badgeZh: string
    badgeEn: string
    urlPlaceholder: string
    hintZh: string
    hintEn: string
  }
> = {
  popo_app: {
    zh: 'POPO 应用机器人',
    en: 'POPO App Robot',
    badgeZh: '群聊 & 私聊 · 原生卡片',
    badgeEn: 'Groups & DMs · Cards',
    urlPlaceholder: 'https://open.chat.example.com',
    hintZh:
      '填写 POPO 应用机器人 AppKey 与 AppSecret。可添加多个 POPO 群 ID 或邮箱作为固定推送目标，也可留空仅用作「告警订阅」发信通道。',
    hintEn:
      'Configure AppKey and AppSecret for your POPO App Robot. Add group IDs or emails as fixed receivers, or leave blank to power Alert Subscriptions.',
  },
  popo: {
    zh: 'POPO 自定义机器人',
    en: 'POPO Custom Bot',
    badgeZh: '群聊直推 · 无需审批',
    badgeEn: 'Group Webhook',
    urlPlaceholder: 'https://open.chat.example.com/open-apis/robots/v1/hook/...',
    hintZh:
      '在目标 POPO 群聊「更多 → 机器人 → 添加机器人 → 自定义机器人」获取 Webhook 地址与可选签名密钥（自动附加 timestamp 与 signData）。',
    hintEn:
      'Create a custom robot in a POPO group ("More -> Robots -> Add Robot -> Custom Robot") to obtain the Webhook URL and optional signing secret.',
  },
  feishu: {
    zh: '飞书机器人',
    en: 'Feishu Bot',
    badgeZh: '群交互卡片',
    badgeEn: 'Group Interactive Card',
    urlPlaceholder: 'https://open.feishu.cn/open-apis/bot/v2/hook/...',
    hintZh: '支持飞书群自定义机器人交互式消息卡片；配置密钥后会自动附加秒级 timestamp 与 sign。',
    hintEn:
      'Sends interactive cards to Feishu custom bots; automatically attaches timestamp and HMAC sign when secret is set.',
  },
  dingtalk: {
    zh: '钉钉机器人',
    en: 'DingTalk Bot',
    badgeZh: '群 Markdown',
    badgeEn: 'Group Markdown',
    urlPlaceholder: 'https://oapi.dingtalk.com/robot/send?access_token=...',
    hintZh: '向钉钉群发送 Markdown 消息；配置密钥后会自动在 URL query 中附加加签参数 timestamp 与 sign。',
    hintEn:
      'Sends Markdown messages to DingTalk groups; automatically appends timestamp and HMAC sign query parameters when secret is set.',
  },
  slack: {
    zh: 'Slack',
    en: 'Slack',
    badgeZh: 'Incoming Webhook',
    badgeEn: 'Channel Webhook',
    urlPlaceholder: 'https://hooks.slack.com/services/...',
    hintZh: '使用 Slack Incoming Webhook Block Kit 格式推送到频道（无需额外密钥）。',
    hintEn: 'Sends Block Kit payloads to Slack Incoming Webhooks (no signing secret needed).',
  },
  generic: {
    zh: '通用 JSON',
    en: 'Generic JSON',
    badgeZh: '自建网关',
    badgeEn: 'Custom Endpoint',
    urlPlaceholder: 'https://example.internal/hooks/forge',
    hintZh: '发送完整 AlertEvent JSON；配置密钥后会附加 X-Forge-Signature-256 (HMAC-SHA256) 请求头。',
    hintEn:
      'Sends the full AlertEvent JSON payload; attaches X-Forge-Signature-256 (HMAC-SHA256) when secret is configured.',
  },
}

interface TestResultState {
  deliveryId: string
  ok: boolean
  httpStatus: number | null
  durationMs: number
  errorMessage: string | null
  responseSnippet: string | null
}

interface TargetFormState {
  name: string
  format: WebhookFormat
  url: string
  appKey: string
  receivers: string[]
  cardTemplateId: string
  secret: string
  clearSecret: boolean
  enabled: boolean
  events: SubscribableAlertEventType[]
  tags: string[]
  cooldownSeconds: number
}

function emptyFormState(): TargetFormState {
  return {
    name: '',
    format: 'popo_app',
    url: 'https://open.chat.example.com',
    appKey: '',
    receivers: [],
    cardTemplateId: '',
    secret: '',
    clearSecret: false,
    enabled: true,
    events: [...ALL_SUBSCRIBABLE_EVENTS],
    tags: [],
    cooldownSeconds: 300,
  }
}

function formStateFromTarget(target: WebhookTargetSummary): TargetFormState {
  return {
    name: target.name,
    format: target.format,
    url: target.url,
    appKey: target.appKey ?? '',
    receivers: splitReceiversText(target.receiver ?? ''),
    cardTemplateId: target.cardTemplateId ?? '',
    secret: '',
    clearSecret: false,
    enabled: target.enabled,
    events: [...target.events],
    tags: [...target.runnerTagsFilter],
    cooldownSeconds: target.cooldownSeconds,
  }
}

function ReceiverChip({ value, onRemove }: { value: string; onRemove?: () => void }) {
  const isGroup = isPopoGroupTarget(value)
  return (
    <span
      className={cn(
        'inline-flex items-center gap-1.5 rounded-md border px-2 py-0.5 text-xs',
        isGroup
          ? 'border-indigo-200 bg-indigo-50 text-indigo-800'
          : 'border-emerald-200 bg-emerald-50 text-emerald-800',
      )}
    >
      {isGroup ? (
        <Users className="size-3 shrink-0" aria-hidden="true" />
      ) : (
        <User className="size-3 shrink-0" aria-hidden="true" />
      )}
      <span className="font-medium">
        {isGroup ? <Localized zh="群聊" en="Group" /> : <Localized zh="私聊" en="DM" />}
      </span>
      <span className="font-mono">{value}</span>
      {onRemove && (
        <button
          type="button"
          onClick={onRemove}
          aria-label={`Remove ${value}`}
          className="ml-0.5 rounded p-0.5 hover:bg-black/10"
        >
          <X className="size-3" aria-hidden="true" />
        </button>
      )}
    </span>
  )
}

export function WebhookTargetsPanel() {
  const { locale, t } = useLocale()
  const { isAdmin } = useSession()
  const qc = useQueryClient()

  const [editorMode, setEditorMode] = useState<
    { mode: 'list' } | { mode: 'create' } | { mode: 'edit'; target: WebhookTargetSummary }
  >({ mode: 'list' })
  const [form, setForm] = useState<TargetFormState>(emptyFormState)
  const [receiverDraft, setReceiverDraft] = useState('')
  const [formError, setFormError] = useState<string | null>(null)
  const [pageError, setPageError] = useState<string | null>(null)
  const [testResults, setTestResults] = useState<Record<string, TestResultState>>({})
  const [testingId, setTestingId] = useState<string | null>(null)

  const targetsQuery = useQuery({
    queryKey: ['webhooks', 'targets'],
    queryFn: api.webhooks.list,
    refetchInterval: 15_000,
  })

  const metaQuery = useQuery({
    queryKey: ['public-subscriptions', 'meta'],
    queryFn: api.publicSubscriptions.meta,
    staleTime: 30_000,
  })

  const availableTags = metaQuery.data?.availableTags ?? []
  const editingTarget = editorMode.mode === 'edit' ? editorMode.target : null

  const saveMutation = useMutation({
    mutationFn: async () => {
      if (!Number.isInteger(form.cooldownSeconds) || form.cooldownSeconds < 0 || form.cooldownSeconds > 86400) {
        throw new Error(
          locale === 'en-US' ? 'Cooldown must be an integer between 0 and 86400.' : '冷却秒数必须为 0 ~ 86400 的整数。',
        )
      }
      if (form.events.length === 0) {
        throw new Error(locale === 'en-US' ? 'Select at least one alert event.' : '至少勾选一个订阅事件。')
      }

      // 将尚未点击“添加”的接收目标输入框内容自动合并，避免用户漏按添加按钮
      const pendingReceivers = splitReceiversText(receiverDraft)
      const mergedReceivers = [...new Set([...form.receivers, ...pendingReceivers])]
      const joinedReceivers = mergedReceivers.join(', ')

      if (form.format === 'popo_app') {
        if (!form.appKey.trim()) {
          throw new Error(locale === 'en-US' ? 'AppKey is required for POPO App Robot.' : 'POPO 应用机器人必须填写 AppKey。')
        }
        if ((!editingTarget || !editingTarget.hasSecret) && !form.secret.trim()) {
          throw new Error(
            locale === 'en-US' ? 'AppSecret is required for POPO App Robot.' : 'POPO 应用机器人必须填写 AppSecret。',
          )
        }
      }

      if (editingTarget) {
        return api.webhooks.update(editingTarget.id, {
          name: form.name.trim(),
          format: form.format,
          url: form.url.trim() || (form.format === 'popo_app' ? 'https://open.chat.example.com' : ''),
          appKey: form.format === 'popo_app' ? form.appKey.trim() : null,
          receiver: form.format === 'popo_app' ? joinedReceivers || null : null,
          cardTemplateId: form.format === 'popo_app' ? form.cardTemplateId.trim() || null : null,
          secret: form.format !== 'popo_app' && form.clearSecret ? undefined : form.secret.trim() || undefined,
          clearSecret: form.format === 'popo_app' ? false : form.clearSecret,
          enabled: form.enabled,
          events: form.events,
          runnerTagsFilter: form.tags,
          cooldownSeconds: form.cooldownSeconds,
        })
      }

      return api.webhooks.create({
        name: form.name.trim(),
        format: form.format,
        url: form.url.trim() || (form.format === 'popo_app' ? 'https://open.chat.example.com' : ''),
        appKey: form.format === 'popo_app' ? form.appKey.trim() : undefined,
        receiver: form.format === 'popo_app' ? joinedReceivers || undefined : undefined,
        cardTemplateId: form.format === 'popo_app' ? form.cardTemplateId.trim() || undefined : undefined,
        secret: form.secret.trim() || undefined,
        enabled: form.enabled,
        events: form.events,
        runnerTagsFilter: form.tags,
        cooldownSeconds: form.cooldownSeconds,
      })
    },
    onMutate: () => setFormError(null),
    onSuccess: () => {
      setEditorMode({ mode: 'list' })
      setReceiverDraft('')
      void qc.invalidateQueries({ queryKey: ['webhooks'] })
      void qc.invalidateQueries({ queryKey: ['public-subscriptions', 'meta'] })
    },
    onError: (err) => {
      setFormError(err instanceof ApiError ? err.localizedMessage(locale) : err instanceof Error ? err.message : String(err))
    },
  })

  const toggleMutation = useMutation({
    mutationFn: ({ id, enabled }: { id: string; enabled: boolean }) => api.webhooks.update(id, { enabled }),
    onMutate: () => setPageError(null),
    onSuccess: () => {
      void qc.invalidateQueries({ queryKey: ['webhooks'] })
    },
    onError: (err) => {
      setPageError(err instanceof ApiError ? err.localizedMessage(locale) : err instanceof Error ? err.message : String(err))
    },
  })

  const openCreate = () => {
    setForm(emptyFormState())
    setReceiverDraft('')
    setFormError(null)
    setEditorMode({ mode: 'create' })
  }

  const openEdit = (target: WebhookTargetSummary) => {
    setForm(formStateFromTarget(target))
    setReceiverDraft('')
    setFormError(null)
    setEditorMode({ mode: 'edit', target })
  }

  const addReceiverChips = () => {
    const items = splitReceiversText(receiverDraft)
    if (items.length === 0) return
    setForm((prev) => ({ ...prev, receivers: [...new Set([...prev.receivers, ...items])] }))
    setReceiverDraft('')
  }

  const handleSelectFormat = (nextFormat: WebhookFormat) => {
    setForm((prev) => ({
      ...prev,
      format: nextFormat,
      url:
        nextFormat === 'popo_app'
          ? prev.url.trim() && prev.url.includes('open.popo.example-org.com') && !prev.url.includes('/hook/')
            ? prev.url
            : 'https://open.chat.example.com'
          : prev.url === 'https://open.chat.example.com'
            ? ''
            : prev.url,
    }))
  }

  const handleTestSend = async (target: WebhookTargetSummary) => {
    setTestingId(target.id)
    setPageError(null)
    try {
      const res = await api.webhooks.test(target.id)
      setTestResults((prev) => ({ ...prev, [target.id]: res }))
      void qc.invalidateQueries({ queryKey: ['webhooks'] })
    } catch (err) {
      setPageError(err instanceof ApiError ? err.localizedMessage(locale) : err instanceof Error ? err.message : String(err))
    } finally {
      setTestingId(null)
    }
  }

  const formatMeta = FORMAT_META[form.format]

  if (editorMode.mode !== 'list') {
    const handleEditorSubmit = (e: FormEvent) => {
      e.preventDefault()
      saveMutation.mutate()
    }

    return (
      <form className="space-y-6" onSubmit={handleEditorSubmit}>
        <div className="flex flex-wrap items-center justify-between gap-3 rounded-lg border border-zinc-200 bg-white px-4 py-3">
          <div className="flex items-center gap-3">
            <Button
              type="button"
              size="sm"
              variant="outline"
              disabled={saveMutation.isPending}
              onClick={() => setEditorMode({ mode: 'list' })}
            >
              <ArrowLeft className="size-3.5" aria-hidden="true" />
              <Localized zh="返回通知通道列表" en="Back to channels" />
            </Button>
            <div>
              <h2 className="text-base font-semibold text-zinc-900">
                {editingTarget ? (
                  <Localized zh={`编辑通知通道：${editingTarget.name}`} en={`Edit Channel: ${editingTarget.name}`} />
                ) : (
                  <Localized zh="新增通知通道" en="Add Notification Channel" />
                )}
              </h2>
              <p className="text-xs text-zinc-500">
                <Localized
                  zh="在页面内完整配置渠道类型、群聊/私聊目标与告警规则，保存后立即生效。"
                  en="Configure channel adapter, group/DM destinations, and alert filters. Takes effect immediately."
                />
              </p>
            </div>
          </div>

          <div className="flex items-center gap-2">
            <Button
              type="button"
              variant="outline"
              disabled={saveMutation.isPending}
              onClick={() => setEditorMode({ mode: 'list' })}
            >
              {t('cancel')}
            </Button>
            <Button type="submit" disabled={saveMutation.isPending}>
              {saveMutation.isPending ? <Localized zh="保存中…" en="Saving…" /> : t('save')}
            </Button>
          </div>
        </div>

        {formError && (
          <div className="flex items-start gap-2 rounded-lg border border-red-200 bg-red-50 px-4 py-3 text-sm text-red-700">
            <TriangleAlert className="mt-0.5 size-4 shrink-0" aria-hidden="true" />
            <span>{formError}</span>
          </div>
        )}

        <Card>
          <CardHeader>
            <CardTitle className="text-base">
              <Localized zh="1. 基础信息与渠道类型" en="1. Basic Info & Channel Adapter" />
            </CardTitle>
            <CardDescription>
              <Localized
                zh="选择群聊机器人或应用机器人类型；团队内部通知推荐 POPO 应用机器人或各平台群机器人。"
                en="Select a bot or webhook adapter for group chats or direct messages."
              />
            </CardDescription>
          </CardHeader>
          <CardContent className="space-y-5">
            <div className="grid grid-cols-1 gap-4 md:grid-cols-[1fr_auto] md:items-end">
              <div className="space-y-1.5">
                <Label htmlFor="wh-name">
                  <Localized zh="通道名称" en="Channel Name" />
                </Label>
                <Input
                  id="wh-name"
                  value={form.name}
                  onChange={(e) => setForm((f) => ({ ...f, name: e.target.value }))}
                  placeholder={locale === 'en-US' ? 'e.g. iOS Build Alert Group' : '例如：iOS 构建告警群 / Forge构建告警'}
                  required
                />
              </div>

              <label className="flex h-9 cursor-pointer items-center gap-3 rounded-lg border border-zinc-200 bg-zinc-50/70 px-3.5 text-sm">
                <span className="font-medium text-zinc-700">
                  <Localized zh="启用此通道" en="Channel Enabled" />
                </span>
                <Switch
                  checked={form.enabled}
                  onCheckedChange={(checked) => setForm((f) => ({ ...f, enabled: checked }))}
                  aria-label={locale === 'en-US' ? 'Enable channel' : '启用此通道'}
                />
              </label>
            </div>

            <div className="space-y-2">
              <Label>
                <Localized zh="选择通知渠道" en="Notification Adapter" />
              </Label>
              <div className="grid grid-cols-1 gap-2.5 sm:grid-cols-2 lg:grid-cols-3" role="radiogroup" aria-label={locale === 'en-US' ? 'Notification Adapter' : '通知渠道'}>
                {(Object.keys(FORMAT_META) as WebhookFormat[]).map((key) => {
                  const meta = FORMAT_META[key]
                  const selected = form.format === key
                  return (
                    <button
                      key={key}
                      type="button"
                      role="radio"
                      aria-checked={selected}
                      onClick={() => handleSelectFormat(key)}
                      className={cn(
                        'flex flex-col items-start gap-1 rounded-lg border p-3.5 text-left transition-all',
                        selected
                          ? 'border-zinc-900 bg-zinc-900/[0.03] ring-1 ring-zinc-900'
                          : 'border-zinc-200 bg-white hover:border-zinc-300',
                      )}
                    >
                      <div className="flex w-full items-center justify-between gap-2">
                        <span className="text-sm font-medium text-zinc-900">
                          {locale === 'en-US' ? meta.en : meta.zh}
                        </span>
                        <span
                          className={cn(
                            'size-2 rounded-full',
                            selected ? 'bg-zinc-900' : 'bg-zinc-200',
                          )}
                        />
                      </div>
                      <span className="text-xs text-zinc-500">
                        {locale === 'en-US' ? meta.badgeEn : meta.badgeZh}
                      </span>
                    </button>
                  )
                })}
              </div>
              <p className="rounded-md border border-zinc-200 bg-zinc-50 px-3 py-2 text-xs text-zinc-600">
                {locale === 'en-US' ? formatMeta.hintEn : formatMeta.hintZh}
              </p>
            </div>
          </CardContent>
        </Card>

        <Card>
          <CardHeader>
            <CardTitle className="text-base">
              <Localized zh="2. 推送目标与平台凭证" en="2. Destinations & Credentials" />
            </CardTitle>
            <CardDescription>
              {form.format === 'popo_app' ? (
                <Localized
                  zh="既可固定推送到多个 POPO 群聊/成员邮箱，也可留空作为「告警订阅」标签页的发信底座。"
                  en="Push to fixed POPO groups/emails, or leave receivers empty to power the Alert Subscriptions portal."
                />
              ) : (
                <Localized
                  zh="填写群机器人 Webhook 地址与可选签名密钥，保存前支持先保存再点「发送测试」。"
                  en="Configure the webhook endpoint and optional signing secret."
                />
              )}
            </CardDescription>
          </CardHeader>
          <CardContent className="space-y-5">
            {form.format === 'popo_app' ? (
              <>
                <div className="space-y-2.5">
                  <Label htmlFor="wh-receiver-input">
                    <Localized zh="固定接收目标（可选：POPO 群 ID 或邮箱）" en="Fixed Receivers (optional: POPO group IDs or emails)" />
                  </Label>

                  {form.receivers.length > 0 && (
                    <div className="flex flex-wrap gap-1.5 rounded-lg border border-zinc-200 bg-zinc-50/50 p-2.5">
                      {form.receivers.map((item) => (
                        <ReceiverChip
                          key={item}
                          value={item}
                          onRemove={() =>
                            setForm((prev) => ({
                              ...prev,
                              receivers: prev.receivers.filter((r) => r !== item),
                            }))
                          }
                        />
                      ))}
                    </div>
                  )}

                  <div className="flex flex-wrap gap-2">
                    <Input
                      id="wh-receiver-input"
                      className="min-w-[260px] flex-1"
                      value={receiverDraft}
                      onChange={(e) => setReceiverDraft(e.target.value)}
                      onKeyDown={(e) => {
                        if (e.key === 'Enter') {
                          e.preventDefault()
                          addReceiverChips()
                        }
                      }}
                      placeholder={
                        locale === 'en-US'
                          ? 'Enter group ID (e.g. 1234567) or email (e.g. name@company.com), comma-separated'
                          : '输入 POPO 群 ID（如 1234567）或邮箱（如 name@company.com），支持逗号批量添加'
                      }
                    />
                    <Button type="button" variant="outline" onClick={addReceiverChips} disabled={!receiverDraft.trim()}>
                      <Plus className="size-3.5" aria-hidden="true" />
                      <Localized zh="添加目标" en="Add Receiver" />
                    </Button>
                  </div>
                  <p className="text-xs text-zinc-500">
                    <Localized
                      zh="提示：填入群 ID 前请先把应用机器人拉入该 POPO 群聊；如果只在「告警订阅」按 Tag 分别订阅给各群或个人，这里留空即可。"
                      en="Invite the bot into target POPO groups first; leave blank if you configure per-group/user subscriptions under Alert Subscriptions."
                    />
                  </p>
                </div>

                <div className="grid grid-cols-1 gap-4 sm:grid-cols-2">
                  <div className="space-y-1.5">
                    <Label htmlFor="wh-app-key">AppKey</Label>
                    <Input
                      id="wh-app-key"
                      value={form.appKey}
                      onChange={(e) => setForm((f) => ({ ...f, appKey: e.target.value }))}
                      placeholder="DEMO9..."
                      required
                    />
                  </div>
                  <div className="space-y-1.5">
                    <Label htmlFor="wh-secret">AppSecret</Label>
                    <Input
                      id="wh-secret"
                      type="password"
                      value={form.secret}
                      onChange={(e) => setForm((f) => ({ ...f, secret: e.target.value }))}
                      placeholder={
                        editingTarget?.hasSecret
                          ? locale === 'en-US'
                            ? 'Leave blank to keep existing secret'
                            : '留空保持原 AppSecret 不变'
                          : locale === 'en-US'
                            ? 'Enter POPO AppSecret'
                            : '填写应用机器人 AppSecret'
                      }
                      required={!editingTarget?.hasSecret}
                    />
                  </div>
                </div>

                <div className="grid grid-cols-1 gap-4 sm:grid-cols-2">
                  <div className="space-y-1.5">
                    <Label htmlFor="wh-card-template">
                      <Localized zh="消息卡片模板 ID（可选）" en="Card Template ID (optional)" />
                    </Label>
                    <Input
                      id="wh-card-template"
                      value={form.cardTemplateId}
                      onChange={(e) => setForm((f) => ({ ...f, cardTemplateId: e.target.value }))}
                      placeholder={
                        locale === 'en-US'
                          ? 'e.g. series_0000000 (blank = rich text)'
                          : '例如：series_0000000（留空自动发彩色富文本）'
                      }
                    />
                    <p className="text-xs text-zinc-500">
                      <Localized
                        zh="填写已发布的 BlitzCard Template_Series_ID 则推送原生交互卡片。"
                        en="Provide a published BlitzCard Template_Series_ID for interactive alert cards."
                      />
                    </p>
                  </div>

                  <div className="space-y-1.5">
                    <Label htmlFor="wh-url">
                      <Localized zh="POPO 开放平台地址" en="POPO Open API Base URL" />
                    </Label>
                    <Input
                      id="wh-url"
                      type="url"
                      value={form.url}
                      onChange={(e) => setForm((f) => ({ ...f, url: e.target.value }))}
                      placeholder={formatMeta.urlPlaceholder}
                      required
                    />
                  </div>
                </div>
              </>
            ) : (
              <div className="grid grid-cols-1 gap-4 md:grid-cols-2">
                <div className={cn('space-y-1.5', form.format === 'slack' && 'md:col-span-2')}>
                  <Label htmlFor="wh-url">Webhook URL</Label>
                  <Input
                    id="wh-url"
                    type="url"
                    value={form.url}
                    onChange={(e) => setForm((f) => ({ ...f, url: e.target.value }))}
                    placeholder={formatMeta.urlPlaceholder}
                    required
                  />
                </div>

                {form.format !== 'slack' && (
                  <div className="space-y-1.5">
                    <Label htmlFor="wh-secret">
                      <Localized zh="签名密钥（可选）" en="Signing Secret (optional)" />
                    </Label>
                    <Input
                      id="wh-secret"
                      type="password"
                      value={form.secret}
                      disabled={form.clearSecret}
                      onChange={(e) => setForm((f) => ({ ...f, secret: e.target.value }))}
                      placeholder={
                        editingTarget?.hasSecret
                          ? locale === 'en-US'
                            ? 'Leave blank to keep existing secret'
                            : '留空保持原密钥不变'
                          : locale === 'en-US'
                            ? 'Enter secret if signing is enabled'
                            : '启用加签校验时填写'
                      }
                    />
                    {editingTarget?.hasSecret && (
                      <label className="flex items-center gap-2 pt-1 text-xs text-zinc-600">
                        <input
                          type="checkbox"
                          checked={form.clearSecret}
                          onChange={(e) => setForm((f) => ({ ...f, clearSecret: e.target.checked }))}
                        />
                        <Localized zh="清除已保存的密钥" en="Clear saved secret" />
                      </label>
                    )}
                  </div>
                )}
              </div>
            )}
          </CardContent>
        </Card>

        <Card>
          <CardHeader>
            <CardTitle className="text-base">
              <Localized zh="3. 订阅事件与过滤范围" en="3. Events, Runner Tags & Cooldown" />
            </CardTitle>
            <CardDescription>
              <Localized
                zh="仅对当前固定通道推送生效；如果采用「告警订阅」按群或按个人细分配置，各订阅可单独覆盖以下过滤规则。"
                en="Applies to this channel's fixed receivers; per-group or personal subscriptions manage their own filters."
              />
            </CardDescription>
          </CardHeader>
          <CardContent>
            <AlertRuleFields
              events={form.events}
              onEventsChange={(events) => setForm((f) => ({ ...f, events }))}
              tags={form.tags}
              onTagsChange={(tags) => setForm((f) => ({ ...f, tags }))}
              availableTags={availableTags}
              cooldownSeconds={form.cooldownSeconds}
              onCooldownSecondsChange={(cooldownSeconds) => setForm((f) => ({ ...f, cooldownSeconds }))}
              eventColumns={3}
              allowCustomCooldown
            />
          </CardContent>
        </Card>

        <div className="flex items-center justify-end gap-2">
          <Button
            type="button"
            variant="outline"
            disabled={saveMutation.isPending}
            onClick={() => setEditorMode({ mode: 'list' })}
          >
            {t('cancel')}
          </Button>
          <Button type="submit" disabled={saveMutation.isPending}>
            {saveMutation.isPending ? <Localized zh="保存中…" en="Saving…" /> : t('save')}
          </Button>
        </div>
      </form>
    )
  }

  return (
    <div className="space-y-4">
      <div className="flex flex-wrap items-center justify-between gap-3">
        <div>
          <h2 className="text-base font-semibold text-zinc-900">
            <Localized zh="通知通道与 Webhook 目标" en="Notification Channels & Webhook Targets" />
          </h2>
          <p className="text-xs text-zinc-500">
            <Localized
              zh="配置 POPO 应用机器人、POPO 群机器人、飞书、钉钉、Slack 或通用 Webhook 推送通道。"
              en="Configure POPO App Robots, group bots, Feishu, DingTalk, Slack, or generic webhook destinations."
            />
          </p>
        </div>

        <Button
          onClick={openCreate}
          disabled={!isAdmin}
          title={!isAdmin ? (locale === 'en-US' ? 'Readonly session' : 'readonly 会话只读') : undefined}
        >
          <Plus className="size-4" aria-hidden="true" />
          <Localized zh="新增通知通道" en="Add Channel" />
        </Button>
      </div>

      {!isAdmin && (
        <p className="rounded-md border border-zinc-200 bg-white px-4 py-2.5 text-xs text-zinc-500">
          <Localized
            zh="当前为 readonly 会话：可以查看脱敏后的目标，但不能新增、修改、删除或发送测试。"
            en="Readonly session: you can inspect masked targets, but cannot create, edit, delete, or send test notifications."
          />
        </p>
      )}

      {pageError && (
        <div className="flex items-start gap-2 rounded-md border border-red-200 bg-red-50 px-4 py-3 text-sm text-red-700">
          <TriangleAlert className="mt-0.5 size-4 shrink-0" aria-hidden="true" />
          <span>{pageError}</span>
        </div>
      )}

      <section className="space-y-4">
        {targetsQuery.isLoading && <p className="text-sm text-zinc-400">{t('loading')}</p>}
        {targetsQuery.isError && (
          <div className="rounded-lg border border-red-200 bg-red-50 px-4 py-3 text-sm text-red-700">
            {t('errorLoading')}: {targetsQuery.error instanceof ApiError ? targetsQuery.error.localizedMessage(locale) : String(targetsQuery.error)}
          </div>
        )}

        {targetsQuery.data && targetsQuery.data.items.length === 0 && (
          <Card>
            <CardContent className="flex flex-col items-center justify-center gap-3 py-12 text-center">
              <Bell className="size-8 text-zinc-300" aria-hidden="true" />
              <div className="space-y-1">
                <p className="text-sm font-medium text-zinc-800">
                  <Localized zh="还没有配置任何通知通道" en="No notification channels configured yet" />
                </p>
                <p className="text-xs text-zinc-500">
                  <Localized
                    zh="支持 POPO 应用机器人、POPO 自定义群机器人、飞书、钉钉、Slack 与通用 JSON Webhook。"
                    en="Supports POPO App Robot, POPO group bots, Feishu, DingTalk, Slack, and generic JSON webhooks."
                  />
                </p>
              </div>
              {isAdmin && (
                <Button size="sm" onClick={openCreate}>
                  <Plus className="size-4" aria-hidden="true" />
                  <Localized zh="添加第一个通知通道" en="Add First Channel" />
                </Button>
              )}
            </CardContent>
          </Card>
        )}

        {targetsQuery.data && targetsQuery.data.items.length > 0 && (
          <div className="space-y-3">
            {targetsQuery.data.items.map((target) => {
              const testState = testResults[target.id]
              const fmt = FORMAT_META[target.format]
              const receivers = target.format === 'popo_app' ? splitReceiversText(target.receiver ?? '') : []
              return (
                <Card key={target.id}>
                  <CardContent className="space-y-3 pt-4">
                    <div className="flex flex-wrap items-start justify-between gap-3">
                      <div className="min-w-0 flex-1 space-y-1.5">
                        <div className="flex flex-wrap items-center gap-2">
                          <span className="font-medium text-zinc-900">{target.name}</span>
                          <Badge variant="secondary">{locale === 'en-US' ? fmt.en : fmt.zh}</Badge>
                          {target.format === 'popo_app' && target.cardTemplateId && (
                            <Badge variant="outline">
                              <Localized zh="消息卡片" en="Card" />
                            </Badge>
                          )}
                          {target.hasSecret && (
                            <Badge variant="outline">
                              <Localized zh="已加签" en="Signed" />
                            </Badge>
                          )}
                          {target.lastDelivery && (
                            <Badge
                              variant={target.lastDelivery.status === 'succeeded' ? 'secondary' : 'destructive'}
                              className={cn(
                                target.lastDelivery.status === 'succeeded' && 'border-emerald-200 bg-emerald-50 text-emerald-700',
                              )}
                            >
                              {target.lastDelivery.status === 'succeeded' ? (
                                <Localized zh="最近成功" en="Last ok" />
                              ) : target.lastDelivery.status === 'failed' ? (
                                <Localized zh="最近失败" en="Last failed" />
                              ) : (
                                <Localized zh="投递中" en="Pending" />
                              )}
                              {' · '}
                              {formatRelativeTime(target.lastDelivery.createdAt)}
                            </Badge>
                          )}
                        </div>

                        {target.format === 'popo_app' ? (
                          <div className="flex flex-wrap items-center gap-2 text-xs text-zinc-500">
                            {receivers.length > 0 ? (
                              receivers.map((item) => <ReceiverChip key={item} value={item} />)
                            ) : (
                              <Badge variant="outline" className="border-zinc-200 bg-zinc-50 text-zinc-600">
                                <Localized zh="仅告警订阅底座" en="Subscriptions only" />
                              </Badge>
                            )}
                            <span className="font-mono">AppKey: {target.appKey ?? '-'}</span>
                          </div>
                        ) : (
                          <p className="truncate font-mono text-xs text-zinc-500" title={target.url}>
                            {target.url}
                          </p>
                        )}
                      </div>

                      <div className="flex items-center gap-2">
                        <Switch
                          checked={target.enabled}
                          disabled={!isAdmin || toggleMutation.isPending}
                          aria-label={locale === 'en-US' ? `Toggle ${target.name}` : `启用或停用 ${target.name}`}
                          onCheckedChange={(checked) => toggleMutation.mutate({ id: target.id, enabled: checked })}
                        />
                        <Button
                          size="sm"
                          variant="outline"
                          disabled={!isAdmin || testingId === target.id}
                          onClick={() => void handleTestSend(target)}
                        >
                          <Send className="size-3.5" aria-hidden="true" />
                          {testingId === target.id ? (
                            <Localized zh="发送中…" en="Sending…" />
                          ) : (
                            <Localized zh="发送测试" en="Test" />
                          )}
                        </Button>
                        <Button
                          size="sm"
                          variant="outline"
                          disabled={!isAdmin}
                          aria-label={locale === 'en-US' ? `Edit ${target.name}` : `编辑 ${target.name}`}
                          onClick={() => openEdit(target)}
                        >
                          <Pencil className="size-3.5" aria-hidden="true" />
                        </Button>
                        <ConfirmDialog
                          trigger={
                            <Button
                              size="sm"
                              variant="outline"
                              disabled={!isAdmin}
                              aria-label={locale === 'en-US' ? `Delete ${target.name}` : `删除 ${target.name}`}
                            >
                              <Trash2 className="size-3.5 text-red-600" aria-hidden="true" />
                            </Button>
                          }
                          title={locale === 'en-US' ? `Delete "${target.name}"?` : `删除「${target.name}」？`}
                          confirmLabel={t('delete')}
                          description={
                            <Localized
                              zh="删除后该通道不再接收任何新告警；历史投递记录仍会保留用于审计。"
                              en="This channel will stop receiving alerts. Historical delivery logs are preserved."
                            />
                          }
                          onConfirm={async () => {
                            await api.webhooks.remove(target.id)
                            void qc.invalidateQueries({ queryKey: ['webhooks'] })
                          }}
                        />
                      </div>
                    </div>

                    <div className="flex flex-wrap items-center gap-x-4 gap-y-1.5 text-xs text-zinc-600">
                      <span>
                        <Localized zh="Tag 范围：" en="Tags: " />
                        {target.runnerTagsFilter.length === 0 ? (
                          <Badge variant="outline">
                            <Localized zh="全部 runner" en="All runners" />
                          </Badge>
                        ) : (
                          target.runnerTagsFilter.map((tag) => (
                            <Badge key={tag} variant="outline" className="mr-1">
                              {tag}
                            </Badge>
                          ))
                        )}
                      </span>
                      <span>
                        <Localized zh={`故障冷却：${target.cooldownSeconds}s`} en={`Cooldown: ${target.cooldownSeconds}s`} />
                      </span>
                    </div>

                    <div className="flex flex-wrap gap-1.5">
                      {target.events.map((evt) => (
                        <Badge key={evt} variant="outline" className="text-[11px] font-normal text-zinc-600">
                          {eventLabel(evt, locale)}
                        </Badge>
                      ))}
                    </div>

                    {testState && (
                      <div
                        className={cn(
                          'rounded-md border px-3 py-2 text-xs',
                          testState.ok
                            ? 'border-emerald-200 bg-emerald-50 text-emerald-800'
                            : 'border-red-200 bg-red-50 text-red-800',
                        )}
                      >
                        <div className="flex items-center gap-2 font-medium">
                          {testState.ok ? (
                            <CheckCircle2 className="size-4 shrink-0" aria-hidden="true" />
                          ) : (
                            <XCircle className="size-4 shrink-0" aria-hidden="true" />
                          )}
                          {testState.ok ? (
                            <Localized
                              zh={`测试发送成功（HTTP ${testState.httpStatus ?? 200} · ${testState.durationMs}ms）`}
                              en={`Test succeeded (HTTP ${testState.httpStatus ?? 200} · ${testState.durationMs}ms)`}
                            />
                          ) : (
                            <Localized
                              zh={`测试发送失败：${testState.errorMessage ?? '未知错误'}`}
                              en={`Test failed: ${testState.errorMessage ?? 'Unknown error'}`}
                            />
                          )}
                        </div>
                        {testState.responseSnippet && (
                          <pre className="mt-1.5 max-h-24 overflow-x-auto whitespace-pre-wrap rounded bg-white/70 p-2 font-mono text-[11px]">
                            {testState.responseSnippet}
                          </pre>
                        )}
                      </div>
                    )}
                  </CardContent>
                </Card>
              )
            })}
          </div>
        )}
      </section>
    </div>
  )
}

interface SubscriptionEditorDraft {
  mode: 'create' | 'edit'
  id?: string
  target: string
  enabled: boolean
  events: SubscribableAlertEventType[]
  tags: string[]
  cooldownSeconds: number
}

export function PersonalSubscriptionsAdminPanel() {
  const { locale, formatDateTime, t } = useLocale()
  const { isAdmin } = useSession()
  const qc = useQueryClient()

  const [copiedSubscribeUrl, setCopiedSubscribeUrl] = useState(false)
  const [pageError, setPageError] = useState<string | null>(null)
  const [editor, setEditor] = useState<SubscriptionEditorDraft | null>(null)
  const [editorError, setEditorError] = useState<string | null>(null)
  const [testingSubId, setTestingSubId] = useState<string | null>(null)
  const [subTestFeedback, setSubTestFeedback] = useState<{
    target: string
    ok: boolean
    detail: string
  } | null>(null)

  const subscriptionsQuery = useQuery({
    queryKey: ['webhooks', 'subscriptions'],
    queryFn: api.webhooks.subscriptions.list,
    refetchInterval: 15_000,
  })

  const metaQuery = useQuery({
    queryKey: ['public-subscriptions', 'meta'],
    queryFn: api.publicSubscriptions.meta,
    staleTime: 30_000,
  })

  const availableTags = metaQuery.data?.availableTags ?? []

  const toggleSubscriptionMutation = useMutation({
    mutationFn: ({ id, enabled }: { id: string; enabled: boolean }) => api.webhooks.subscriptions.update(id, { enabled }),
    onMutate: () => setPageError(null),
    onSuccess: () => {
      void qc.invalidateQueries({ queryKey: ['webhooks', 'subscriptions'] })
    },
    onError: (err) => {
      setPageError(err instanceof ApiError ? err.localizedMessage(locale) : err instanceof Error ? err.message : String(err))
    },
  })

  const saveSubscriptionMutation = useMutation({
    mutationFn: async (draft: SubscriptionEditorDraft) => {
      if (draft.events.length === 0) {
        throw new Error(locale === 'en-US' ? 'Select at least one alert event.' : '至少勾选一个订阅事件。')
      }
      if (draft.mode === 'create') {
        if (!draft.target.trim()) {
          throw new Error(
            locale === 'en-US'
              ? 'Enter a numeric POPO group ID or POPO email.'
              : '请填写纯数字 POPO 群 ID 或 POPO 邮箱。',
          )
        }
        return api.webhooks.subscriptions.create({
          target: draft.target.trim(),
          enabled: draft.enabled,
          events: draft.events,
          runnerTagsFilter: draft.tags,
          cooldownSeconds: draft.cooldownSeconds,
        })
      }
      return api.webhooks.subscriptions.update(draft.id!, {
        enabled: draft.enabled,
        events: draft.events,
        runnerTagsFilter: draft.tags,
        cooldownSeconds: draft.cooldownSeconds,
      })
    },
    onMutate: () => setEditorError(null),
    onSuccess: () => {
      setEditor(null)
      void qc.invalidateQueries({ queryKey: ['webhooks', 'subscriptions'] })
    },
    onError: (err) => {
      setEditorError(err instanceof ApiError ? err.localizedMessage(locale) : err instanceof Error ? err.message : String(err))
    },
  })

  const handleTestSubscription = async (sub: AlertSubscriptionSummary) => {
    setTestingSubId(sub.id)
    setSubTestFeedback(null)
    setPageError(null)
    try {
      const res = await api.webhooks.subscriptions.test(sub.id)
      setSubTestFeedback({
        target: sub.email,
        ok: res.ok,
        detail: res.ok
          ? locale === 'en-US'
            ? `Test message delivered to ${sub.email} (${res.durationMs}ms).`
            : `已向 ${sub.email} 发送测试告警卡片（${res.durationMs}ms）。`
          : res.errorMessage ?? (locale === 'en-US' ? 'Delivery failed' : '测试发送失败'),
      })
      void qc.invalidateQueries({ queryKey: ['webhooks'] })
    } catch (err) {
      setPageError(err instanceof ApiError ? err.localizedMessage(locale) : err instanceof Error ? err.message : String(err))
    } finally {
      setTestingSubId(null)
    }
  }

  const openCreateSubscription = () => {
    setEditorError(null)
    setEditor({
      mode: 'create',
      target: '',
      enabled: true,
      events: [...ALL_SUBSCRIBABLE_EVENTS],
      tags: [],
      cooldownSeconds: 300,
    })
  }

  const openEditSubscription = (sub: AlertSubscriptionSummary) => {
    setEditorError(null)
    setEditor({
      mode: 'edit',
      id: sub.id,
      target: sub.email,
      enabled: sub.enabled,
      events: [...sub.events] as SubscribableAlertEventType[],
      tags: [...sub.runnerTagsFilter],
      cooldownSeconds: sub.cooldownSeconds,
    })
  }

  const copySubscribeLink = async () => {
    const shareUrl = subscriptionsQuery.data?.subscribeUrl || `${window.location.origin}/subscribe`
    try {
      await navigator.clipboard.writeText(shareUrl)
      setCopiedSubscribeUrl(true)
      window.setTimeout(() => setCopiedSubscribeUrl(false), 1800)
    } catch {
      // 忽略无剪贴板权限环境
    }
  }

  const detectedKind = editor ? (isPopoGroupTarget(editor.target) ? 'group' : 'email') : 'email'

  return (
    <section className="space-y-4">
      <div className="flex flex-wrap items-center justify-between gap-3">
        <div>
          <h2 className="text-base font-semibold text-zinc-900">
            <Localized zh="团队与群聊订阅" en="Team & Group Subscriptions" />
          </h2>
          <p className="text-xs text-zinc-500">
            <Localized
              zh="复用「通知通道」里启用的 POPO 应用机器人，按群聊 ID 或成员邮箱分别订阅不同 Tag 的构建机告警，无需重复配 AppKey。"
              en="Reuse the active POPO App Robot to subscribe specific POPO group IDs or member emails to different runner tags."
            />
          </p>
        </div>

        <Button
          size="sm"
          onClick={openCreateSubscription}
          disabled={!isAdmin}
          title={!isAdmin ? (locale === 'en-US' ? 'Readonly session' : 'readonly 会话只读') : undefined}
        >
          <Plus className="size-4" aria-hidden="true" />
          <Localized zh="新增群聊 / 成员订阅" en="Add Group / Member Subscription" />
        </Button>
      </div>

      {pageError && (
        <div className="flex items-start gap-2 rounded-md border border-red-200 bg-red-50 px-4 py-3 text-sm text-red-700">
          <TriangleAlert className="mt-0.5 size-4 shrink-0" aria-hidden="true" />
          <span>{pageError}</span>
        </div>
      )}

      {subTestFeedback && (
        <div
          className={cn(
            'flex items-start gap-2 rounded-lg border px-4 py-3 text-xs',
            subTestFeedback.ok
              ? 'border-emerald-200 bg-emerald-50 text-emerald-900'
              : 'border-red-200 bg-red-50 text-red-800',
          )}
        >
          {subTestFeedback.ok ? (
            <CheckCircle2 className="mt-0.5 size-4 shrink-0 text-emerald-600" aria-hidden="true" />
          ) : (
            <XCircle className="mt-0.5 size-4 shrink-0" aria-hidden="true" />
          )}
          <span>{subTestFeedback.detail}</span>
        </div>
      )}

      {editor && (
        <Card className="border-zinc-300 shadow-sm">
          <CardHeader className="border-b border-zinc-100 pb-4">
            <div className="flex flex-wrap items-center justify-between gap-3">
              <div>
                <CardTitle className="flex items-center gap-2 text-base">
                  {editor.mode === 'create' ? (
                    <Localized zh="新增群聊 / 成员订阅" en="New Group / Member Subscription" />
                  ) : (
                    <>
                      <Localized zh="编辑订阅：" en="Edit Subscription: " />
                      <span className="font-mono">{editor.target}</span>
                      <Badge
                        variant="outline"
                        className={cn(
                          isPopoGroupTarget(editor.target)
                            ? 'border-indigo-200 bg-indigo-50 text-indigo-700'
                            : 'border-emerald-200 bg-emerald-50 text-emerald-700',
                        )}
                      >
                        {isPopoGroupTarget(editor.target) ? (
                          <Localized zh="群聊" en="Group" />
                        ) : (
                          <Localized zh="个人" en="Personal" />
                        )}
                      </Badge>
                    </>
                  )}
                </CardTitle>
                <CardDescription>
                  <Localized
                    zh="推送 POPO 群聊时请确保「Forge 应用机器人」已拉入对应群；个人邮箱支持任意 POPO 绑定邮箱。"
                    en="Ensure the POPO App Robot is in the target group before subscribing a group ID."
                  />
                </CardDescription>
              </div>

              <label className="flex cursor-pointer items-center gap-2 text-xs font-medium text-zinc-700">
                <Localized zh="启用推送" en="Enabled" />
                <Switch
                  checked={editor.enabled}
                  onCheckedChange={(checked) => setEditor((prev) => (prev ? { ...prev, enabled: checked } : prev))}
                />
              </label>
            </div>
          </CardHeader>

          <CardContent className="space-y-5 pt-5">
            {editor.mode === 'create' && (
              <div className="space-y-2">
                <div className="flex items-center justify-between gap-2">
                  <Label htmlFor="sub-admin-target">
                    <Localized zh="订阅目标（POPO 群 ID 或邮箱）" en="Target (POPO Group ID or Email)" />
                  </Label>
                  {editor.target.trim() && (
                    <Badge
                      variant="outline"
                      className={cn(
                        detectedKind === 'group'
                          ? 'border-indigo-200 bg-indigo-50 text-indigo-700'
                          : 'border-emerald-200 bg-emerald-50 text-emerald-700',
                      )}
                    >
                      {detectedKind === 'group' ? (
                        <Localized zh="识别为：POPO 群聊" en="Detected: POPO Group" />
                      ) : (
                        <Localized zh="识别为：个人邮箱" en="Detected: Personal Email" />
                      )}
                    </Badge>
                  )}
                </div>
                <Input
                  id="sub-admin-target"
                  value={editor.target}
                  onChange={(e) => setEditor((prev) => (prev ? { ...prev, target: e.target.value } : prev))}
                  placeholder={
                    locale === 'en-US'
                      ? 'Enter POPO group ID (e.g. 1234567) or email (e.g. name@company.com)'
                      : '输入纯数字 POPO 群 ID（如 1234567）或 POPO 邮箱（如 name@company.com）'
                  }
                />
              </div>
            )}

            <AlertRuleFields
              events={editor.events}
              onEventsChange={(events) => setEditor((prev) => (prev ? { ...prev, events } : prev))}
              tags={editor.tags}
              onTagsChange={(tags) => setEditor((prev) => (prev ? { ...prev, tags } : prev))}
              availableTags={availableTags}
              cooldownSeconds={editor.cooldownSeconds}
              onCooldownSecondsChange={(cooldownSeconds) =>
                setEditor((prev) => (prev ? { ...prev, cooldownSeconds } : prev))
              }
              eventColumns={3}
              allowCustomCooldown
            />

            {editorError && (
              <div className="flex items-start gap-2 rounded-md border border-red-200 bg-red-50 px-3 py-2 text-xs text-red-700">
                <TriangleAlert className="mt-0.5 size-3.5 shrink-0" aria-hidden="true" />
                <span>{editorError}</span>
              </div>
            )}

            <div className="flex justify-end gap-2 border-t border-zinc-100 pt-4">
              <Button
                type="button"
                variant="outline"
                disabled={saveSubscriptionMutation.isPending}
                onClick={() => setEditor(null)}
              >
                {t('cancel')}
              </Button>
              <Button
                type="button"
                disabled={saveSubscriptionMutation.isPending}
                onClick={() => saveSubscriptionMutation.mutate(editor)}
              >
                {saveSubscriptionMutation.isPending ? <Localized zh="保存中…" en="Saving…" /> : t('save')}
              </Button>
            </div>
          </CardContent>
        </Card>
      )}

      <Card>
        <CardContent className="flex flex-wrap items-center justify-between gap-3 pt-4">
          <div className="space-y-1">
            <div className="flex flex-wrap items-center gap-2 text-sm font-medium text-zinc-900">
              <MessageSquare className="size-4 text-zinc-600" aria-hidden="true" />
              <Localized zh="同事自助订阅入口（/subscribe）" en="Self-Service Subscription Portal (/subscribe)" />
              {subscriptionsQuery.data?.activeBotName ? (
                <Badge variant="outline" className="border-emerald-200 bg-emerald-50 text-emerald-700">
                  <Localized
                    zh={`发信机器人：${subscriptionsQuery.data.activeBotName}`}
                    en={`Bot: ${subscriptionsQuery.data.activeBotName}`}
                  />
                </Badge>
              ) : (
                <Badge variant="destructive">
                  <Localized zh="未启用 POPO 应用机器人" en="No active POPO App Robot" />
                </Badge>
              )}
            </div>
            <p className="text-xs text-zinc-500">
              <Localized
                zh="把下方订阅链接发给同事或挂到 POPO 机器人快捷按钮，个人同事无需管理员权限即可自助选择邮箱、事件和 Tag；群聊订阅可由管理员在上方直接新增。"
                en="Share this link with teammates for self-service personal subscriptions; admins can add group subscriptions above."
              />
            </p>
          </div>
          <div className="flex items-center gap-2">
            <Button size="sm" variant="outline" onClick={() => void copySubscribeLink()}>
              {copiedSubscribeUrl ? (
                <Check className="size-3.5 text-emerald-600" aria-hidden="true" />
              ) : (
                <Copy className="size-3.5" aria-hidden="true" />
              )}
              {copiedSubscribeUrl ? t('copiedLink') : t('copyLink')}
            </Button>
            <Button size="sm" variant="outline" asChild>
              <a href="/subscribe" target="_blank" rel="noreferrer">
                <Localized zh="打开免登录入口" en="Open Public Portal" />
              </a>
            </Button>
          </div>
        </CardContent>
      </Card>

      {subscriptionsQuery.isLoading && <p className="text-sm text-zinc-400">{t('loading')}</p>}
      {subscriptionsQuery.isError && (
        <div className="rounded-lg border border-red-200 bg-red-50 px-4 py-3 text-sm text-red-700">
          {t('errorLoading')}: {subscriptionsQuery.error instanceof ApiError ? subscriptionsQuery.error.localizedMessage(locale) : String(subscriptionsQuery.error)}
        </div>
      )}

      {subscriptionsQuery.data && subscriptionsQuery.data.items.length === 0 && (
        <Card>
          <CardContent className="flex flex-col items-center justify-center gap-2 py-10 text-center">
            <Users className="size-8 text-zinc-300" aria-hidden="true" />
            <p className="text-sm font-medium text-zinc-800">
              <Localized zh="暂无群聊或个人订阅记录" en="No group or personal subscriptions yet" />
            </p>
            <p className="text-xs text-zinc-500">
              <Localized
                zh="点击右上角「新增群聊 / 成员订阅」即可给指定群号配置推送，或由同事通过 /subscribe 自助订阅。"
                en="Click 'Add Group / Member Subscription' above, or let teammates self-subscribe via /subscribe."
              />
            </p>
          </CardContent>
        </Card>
      )}

      {subscriptionsQuery.data && subscriptionsQuery.data.items.length > 0 && (
        <Card>
          <CardContent className="overflow-x-auto p-0">
            <Table>
              <TableHeader>
                <TableRow>
                  <TableHead className="whitespace-nowrap"><Localized zh="订阅目标" en="Target" /></TableHead>
                  <TableHead className="whitespace-nowrap">{t('status')}</TableHead>
                  <TableHead className="whitespace-nowrap"><Localized zh="Tag 过滤" en="Tag Filter" /></TableHead>
                  <TableHead className="whitespace-nowrap"><Localized zh="订阅事件" en="Events" /></TableHead>
                  <TableHead className="whitespace-nowrap"><Localized zh="冷却" en="Cooldown" /></TableHead>
                  <TableHead className="whitespace-nowrap"><Localized zh="更新时间" en="Updated" /></TableHead>
                  <TableHead className="whitespace-nowrap text-right"><Localized zh="操作" en="Actions" /></TableHead>
                </TableRow>
              </TableHeader>
              <TableBody>
                {subscriptionsQuery.data.items.map((sub: AlertSubscriptionSummary) => {
                  const isGroup = isPopoGroupTarget(sub.email)
                  return (
                    <TableRow key={sub.id}>
                      <TableCell>
                        <div className="flex items-center gap-2">
                          <Badge
                            variant="outline"
                            className={cn(
                              'shrink-0 text-[11px]',
                              isGroup
                                ? 'border-indigo-200 bg-indigo-50 text-indigo-700'
                                : 'border-emerald-200 bg-emerald-50 text-emerald-700',
                            )}
                          >
                            {isGroup ? (
                              <Localized zh="群聊" en="Group" />
                            ) : (
                              <Localized zh="个人" en="Personal" />
                            )}
                          </Badge>
                          <span className="font-mono text-xs text-zinc-900">{sub.email}</span>
                        </div>
                      </TableCell>
                      <TableCell>
                        <Switch
                          checked={sub.enabled}
                          disabled={!isAdmin || toggleSubscriptionMutation.isPending}
                          aria-label={locale === 'en-US' ? `Toggle ${sub.email}` : `启用或停用 ${sub.email}`}
                          onCheckedChange={(checked) =>
                            toggleSubscriptionMutation.mutate({ id: sub.id, enabled: checked })
                          }
                        />
                      </TableCell>
                      <TableCell>
                        <div className="flex flex-wrap gap-1">
                          {sub.runnerTagsFilter.length === 0 ? (
                            <Badge variant="outline">
                              <Localized zh="全部 runner" en="All runners" />
                            </Badge>
                          ) : (
                            sub.runnerTagsFilter.map((tag) => (
                              <Badge key={tag} variant="outline" className="border-indigo-200 bg-indigo-50 text-indigo-700">
                                {tag}
                              </Badge>
                            ))
                          )}
                        </div>
                      </TableCell>
                      <TableCell className="text-xs text-zinc-600">
                        <Localized zh={`${sub.events.length} 项事件`} en={`${sub.events.length} events`} />
                      </TableCell>
                      <TableCell className="font-mono text-xs text-zinc-600">{sub.cooldownSeconds}s</TableCell>
                      <TableCell className="whitespace-nowrap text-xs text-zinc-500">
                        {formatDateTime(sub.updatedAt)}
                      </TableCell>
                      <TableCell className="text-right">
                        <div className="inline-flex items-center justify-end gap-1.5">
                          <Button
                            size="sm"
                            variant="outline"
                            disabled={!isAdmin || testingSubId === sub.id}
                            aria-label={locale === 'en-US' ? `Test ${sub.email}` : `测试发送 ${sub.email}`}
                            onClick={() => void handleTestSubscription(sub)}
                          >
                            <Send className="size-3.5" aria-hidden="true" />
                            <Localized zh="测试" en="Test" />
                          </Button>
                          <Button
                            size="sm"
                            variant="outline"
                            disabled={!isAdmin}
                            aria-label={locale === 'en-US' ? `Edit ${sub.email}` : `编辑订阅 ${sub.email}`}
                            onClick={() => openEditSubscription(sub)}
                          >
                            <Pencil className="size-3.5" aria-hidden="true" />
                          </Button>
                          <ConfirmDialog
                            trigger={
                              <Button
                                size="sm"
                                variant="outline"
                                disabled={!isAdmin}
                                aria-label={
                                  locale === 'en-US'
                                    ? `Delete subscription ${sub.email}`
                                    : `删除订阅 ${sub.email}`
                                }
                              >
                                <Trash2 className="size-3.5 text-red-600" aria-hidden="true" />
                              </Button>
                            }
                            title={locale === 'en-US' ? `Remove "${sub.email}"?` : `移除「${sub.email}」？`}
                            confirmLabel={t('delete')}
                            description={
                              <Localized
                                zh="移除后该目标将不再接收告警推送，可随时重新添加或由用户通过 /subscribe 恢复。"
                                en="This destination will stop receiving alert messages and can be re-added anytime."
                              />
                            }
                            onConfirm={async () => {
                              await api.webhooks.subscriptions.remove(sub.id)
                              void qc.invalidateQueries({ queryKey: ['webhooks', 'subscriptions'] })
                            }}
                          />
                        </div>
                      </TableCell>
                    </TableRow>
                  )
                })}
              </TableBody>
            </Table>
          </CardContent>
        </Card>
      )}
    </section>
  )
}

export function WebhookDeliveriesPanel() {
  const { locale, formatDateTime, t } = useLocale()
  const [filterTargetId, setFilterTargetId] = useState<string>('all')
  const [filterStatus, setFilterStatus] = useState<string>('all')
  const [filterEventType, setFilterEventType] = useState<string>('all')
  const [expandedDeliveryId, setExpandedDeliveryId] = useState<string | null>(null)

  const targetsQuery = useQuery({
    queryKey: ['webhooks', 'targets'],
    queryFn: api.webhooks.list,
    refetchInterval: 30_000,
  })

  const deliveriesQuery = useQuery({
    queryKey: ['webhooks', 'deliveries', filterTargetId, filterStatus, filterEventType],
    queryFn: () =>
      api.webhooks.deliveries({
        targetId: filterTargetId === 'all' ? undefined : filterTargetId,
        status: filterStatus === 'all' ? undefined : (filterStatus as 'pending' | 'succeeded' | 'failed'),
        eventType: filterEventType === 'all' ? undefined : filterEventType,
        limit: 50,
        offset: 0,
      }),
    refetchInterval: 10_000,
  })

  return (
    <section className="space-y-4">
      <div className="flex flex-wrap items-center gap-3">
        <Select value={filterTargetId} onValueChange={setFilterTargetId}>
          <SelectTrigger className="w-48 bg-white" aria-label={locale === 'en-US' ? 'Filter by target' : '按目标筛选'}>
            <SelectValue placeholder={locale === 'en-US' ? 'All targets' : '全部目标'} />
          </SelectTrigger>
          <SelectContent>
            <SelectItem value="all">{locale === 'en-US' ? 'All targets' : '全部目标'}</SelectItem>
            {targetsQuery.data?.items.map((item) => (
              <SelectItem key={item.id} value={item.id}>
                {item.name}
              </SelectItem>
            ))}
          </SelectContent>
        </Select>

        <Select value={filterStatus} onValueChange={setFilterStatus}>
          <SelectTrigger className="w-36 bg-white" aria-label={locale === 'en-US' ? 'Filter by status' : '按状态筛选'}>
            <SelectValue placeholder={locale === 'en-US' ? 'All statuses' : '全部状态'} />
          </SelectTrigger>
          <SelectContent>
            <SelectItem value="all">{locale === 'en-US' ? 'All statuses' : '全部状态'}</SelectItem>
            <SelectItem value="succeeded">{locale === 'en-US' ? 'Succeeded' : '成功'}</SelectItem>
            <SelectItem value="failed">{locale === 'en-US' ? 'Failed' : '失败'}</SelectItem>
            <SelectItem value="pending">{locale === 'en-US' ? 'Pending' : '投递中'}</SelectItem>
          </SelectContent>
        </Select>

        <Select value={filterEventType} onValueChange={setFilterEventType}>
          <SelectTrigger className="w-48 bg-white" aria-label={locale === 'en-US' ? 'Filter by event' : '按事件筛选'}>
            <SelectValue placeholder={locale === 'en-US' ? 'All events' : '全部事件'} />
          </SelectTrigger>
          <SelectContent>
            <SelectItem value="all">{locale === 'en-US' ? 'All events' : '全部事件'}</SelectItem>
            <SelectItem value="webhook.test">{locale === 'en-US' ? 'Test ping' : '测试通知'}</SelectItem>
            {EVENT_OPTIONS.map((opt) => (
              <SelectItem key={opt.value} value={opt.value}>
                {locale === 'en-US' ? opt.en : opt.zh}
              </SelectItem>
            ))}
          </SelectContent>
        </Select>

        <Button
          size="sm"
          variant="outline"
          onClick={() => void deliveriesQuery.refetch()}
          disabled={deliveriesQuery.isFetching}
        >
          <RefreshCw className={cn('size-3.5', deliveriesQuery.isFetching && 'animate-spin')} aria-hidden="true" />
          <Localized zh="刷新" en="Refresh" />
        </Button>
      </div>

      {deliveriesQuery.isLoading && <p className="text-sm text-zinc-400">{t('loading')}</p>}
      {deliveriesQuery.isError && (
        <div className="rounded-lg border border-red-200 bg-red-50 px-4 py-3 text-sm text-red-700">
          {t('errorLoading')}: {deliveriesQuery.error instanceof ApiError ? deliveriesQuery.error.localizedMessage(locale) : String(deliveriesQuery.error)}
        </div>
      )}

      {deliveriesQuery.data && deliveriesQuery.data.items.length === 0 && (
        <p className="text-sm text-zinc-400">
          <Localized zh="暂无投递记录" en="No delivery records yet" />
        </p>
      )}

      {deliveriesQuery.data && deliveriesQuery.data.items.length > 0 && (
        <Card>
          <CardContent className="overflow-x-auto p-0">
            <Table>
              <TableHeader>
                <TableRow>
                  <TableHead className="w-8" />
                  <TableHead className="whitespace-nowrap">{t('time')}</TableHead>
                  <TableHead className="whitespace-nowrap"><Localized zh="目标" en="Target" /></TableHead>
                  <TableHead className="whitespace-nowrap"><Localized zh="事件" en="Event" /></TableHead>
                  <TableHead className="whitespace-nowrap">Runner</TableHead>
                  <TableHead className="whitespace-nowrap">{t('status')}</TableHead>
                  <TableHead className="whitespace-nowrap"><Localized zh="重试" en="Attempts" /></TableHead>
                  <TableHead className="whitespace-nowrap">HTTP</TableHead>
                  <TableHead className="whitespace-nowrap"><Localized zh="耗时" en="Latency" /></TableHead>
                </TableRow>
              </TableHeader>
              <TableBody>
                {deliveriesQuery.data.items.map((item: WebhookDeliveryItem) => {
                  const expanded = expandedDeliveryId === item.id
                  return (
                    <DeliveryRowGroup
                      key={item.id}
                      item={item}
                      expanded={expanded}
                      locale={locale}
                      formatDateTime={formatDateTime}
                      onToggle={() => setExpandedDeliveryId(expanded ? null : item.id)}
                    />
                  )
                })}
              </TableBody>
            </Table>
          </CardContent>
        </Card>
      )}
    </section>
  )
}

function DeliveryRowGroup({
  item,
  expanded,
  locale,
  formatDateTime,
  onToggle,
}: {
  item: WebhookDeliveryItem
  expanded: boolean
  locale: 'zh-CN' | 'en-US'
  formatDateTime: (value: number | Date) => string
  onToggle: () => void
}) {
  return (
    <>
      <TableRow className="cursor-pointer hover:bg-zinc-50" onClick={onToggle}>
        <TableCell className="w-8">
          {expanded ? <ChevronDown className="size-4 text-zinc-400" /> : <ChevronRight className="size-4 text-zinc-400" />}
        </TableCell>
        <TableCell className="whitespace-nowrap text-xs text-zinc-600">{formatDateTime(item.createdAt)}</TableCell>
        <TableCell className="whitespace-nowrap text-xs font-medium text-zinc-800">{item.targetNameSnapshot}</TableCell>
        <TableCell className="whitespace-nowrap text-xs text-zinc-700">{eventLabel(item.eventType, locale)}</TableCell>
        <TableCell className="whitespace-nowrap text-xs text-zinc-600">{item.runnerNameSnapshot ?? '—'}</TableCell>
        <TableCell className="whitespace-nowrap">
          <Badge
            variant={item.status === 'succeeded' ? 'secondary' : item.status === 'failed' ? 'destructive' : 'outline'}
            className={cn(item.status === 'succeeded' && 'border-emerald-200 bg-emerald-50 text-emerald-700')}
          >
            {item.status === 'succeeded'
              ? locale === 'en-US'
                ? 'Succeeded'
                : '成功'
              : item.status === 'failed'
                ? locale === 'en-US'
                  ? 'Failed'
                  : '失败'
                : locale === 'en-US'
                  ? 'Pending'
                  : '投递中'}
          </Badge>
        </TableCell>
        <TableCell className="whitespace-nowrap text-xs text-zinc-600">{item.attemptCount}</TableCell>
        <TableCell className="whitespace-nowrap font-mono text-xs text-zinc-600">{item.httpStatus ?? '—'}</TableCell>
        <TableCell className="whitespace-nowrap font-mono text-xs text-zinc-600">
          {item.durationMs !== null ? `${item.durationMs}ms` : '—'}
        </TableCell>
      </TableRow>
      {expanded && (
        <TableRow className="bg-zinc-50/70">
          <TableCell colSpan={9} className="space-y-2 p-4">
            {item.errorMessage && (
              <p className="text-xs text-red-700">
                <span className="font-medium"><Localized zh="错误原因：" en="Error: " /></span>
                {item.errorMessage}
              </p>
            )}
            {item.responseSnippet && (
              <div className="space-y-1">
                <p className="text-xs font-medium text-zinc-600">
                  <Localized zh="响应摘要：" en="Response snippet:" />
                </p>
                <pre className="max-h-32 overflow-x-auto whitespace-pre-wrap rounded border border-zinc-200 bg-white p-2 font-mono text-[11px] text-zinc-700">
                  {item.responseSnippet}
                </pre>
              </div>
            )}
            <div className="space-y-1">
              <p className="text-xs font-medium text-zinc-600">
                <Localized zh="事件载荷：" en="Event payload:" />
              </p>
              <pre className="max-h-48 overflow-x-auto whitespace-pre-wrap rounded border border-zinc-200 bg-white p-2 font-mono text-[11px] text-zinc-700">
                {item.payloadJson}
              </pre>
            </div>
          </TableCell>
        </TableRow>
      )}
    </>
  )
}
