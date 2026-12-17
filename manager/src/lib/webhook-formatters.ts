// manager/src/lib/webhook-formatters.ts
//
// Webhook URL 安全校验/脱敏、多格式载荷构造、加签与 HTTP/业务错误码判别（docs/design/46 §六）。
//
// POPO 自定义机器人协议已按官方《自定义机器人使用指南》与返回码表锁定：
//   - 接口：POST /open-apis/robots/v1/hook/{{webhookIdentify}}
//   - 请求体：{ message, timestamp?, signData? }
//   - 加签：以 `${timestampMs}\n${secret}` 为 key 对空字节做 HmacSHA256 再 Base64
//   - 成功判据：HTTP 2xx 且 JSON body 中 errcode === 0

import { createHmac } from 'node:crypto'

export const WEBHOOK_FORMATS = ['generic', 'popo', 'popo_app', 'feishu', 'dingtalk', 'slack'] as const
export type WebhookFormat = (typeof WEBHOOK_FORMATS)[number]

export const DEFAULT_POPO_OPEN_API_BASE = 'https://open.chat.example.com'
const POPO_APP_TEXT_MAX_CHARS = 2900
const POPO_APP_RICH_TEXT_MAX_CHARS = 3800

const DETAIL_KEY_LABEL_ZH: Record<string, string> = {
  diskFreePct: '可用磁盘',
  thresholdPct: '告警阈值',
  recoveryPct: '恢复阈值',
  silentSeconds: '静默时长',
  thresholdSeconds: '判定阈值',
  disconnectedSeconds: '断连时长',
  faultKind: '故障类型',
  errorCode: '错误码',
  error: '错误详情',
  jobId: '关联任务',
  project: '关联工程',
  suppressedCount: '期间抑制',
  source: '读数来源',
  targetId: '目标 ID',
  targetName: '目标名称',
  format: '通道格式',
  managerControlProtocol: '服务端协议',
  runnerControlProtocol: 'Runner 协议',
  controlProtocolRevision: '控制协议版本',
  nativeProtocolRevision: 'Native 协议版本',
  offlineDurationSeconds: '离线持续',
  lastHeartbeatAt: '最后心跳',
  recoveredAt: '恢复时间',
  downtimeMs: '中断时长',
  maintenanceReason: '维护原因',
  maintenanceExpiredAt: '维护截止',
  gracefulShutdownExpiredAt: '宽限截止',
}

const TIMESTAMP_DETAIL_KEYS = new Set([
  'lastHeartbeatAt',
  'recoveredAt',
  'maintenanceExpiredAt',
  'gracefulShutdownExpiredAt',
])

function formatDetailLabelZh(key: string): string {
  return DETAIL_KEY_LABEL_ZH[key] ?? key
}

function formatDetailValueText(key: string, val: unknown): string {
  if (TIMESTAMP_DETAIL_KEYS.has(key) && typeof val === 'number' && Number.isFinite(val)) {
    return formatTimeIsoPlus8(val)
  }
  if (key === 'downtimeMs' && typeof val === 'number' && Number.isFinite(val)) {
    return `${Math.max(0, Math.round(val / 1000))}s`
  }
  if (typeof val === 'object') return JSON.stringify(val)
  const raw = String(val)
  if ((key === 'diskFreePct' || key === 'thresholdPct' || key === 'recoveryPct') && !raw.endsWith('%')) {
    return `${raw}%`
  }
  if ((key === 'silentSeconds' || key === 'thresholdSeconds' || key === 'disconnectedSeconds' || key === 'offlineDurationSeconds') && !raw.endsWith('s')) {
    return `${raw}s`
  }
  return raw
}

export const SUBSCRIBABLE_ALERT_EVENT_TYPES = [
  'runner.offline',
  'runner.recovered',
  'runner.disk_critical',
  'runner.disk_recovered',
  'runner.fault',
  'runner.tunnel_disconnected',
  'runner.tunnel_recovered',
  'runner.protocol_incompatible',
  'runner.protocol_recovered',
] as const

export const ALERT_EVENT_TYPES = [...SUBSCRIBABLE_ALERT_EVENT_TYPES, 'webhook.test'] as const
export type SubscribableAlertEventType = (typeof SUBSCRIBABLE_ALERT_EVENT_TYPES)[number]
export type AlertEventType = (typeof ALERT_EVENT_TYPES)[number]

export type AlertSeverity = 'info' | 'warning' | 'critical'

export interface AlertRunnerInfo {
  id: string
  name: string
  hostname: string
  executorKind: 'docker' | 'native'
  tags: string[]
}

export interface AlertEvent {
  deliveryId: string
  event: AlertEventType
  severity: AlertSeverity
  occurredAt: number
  summary: string
  runner: AlertRunnerInfo | null
  details: Record<string, unknown>
  links: {
    runnerUrl: string | null
    manageUrl?: string | null
  }
}

export interface FormattedWebhookRequest {
  url: string
  headers: Record<string, string>
  body: string
}

export interface WebhookResponseCheck {
  ok: boolean
  retryable: boolean
  errorMessage: string | null
}

const BLOCKED_METADATA_HOSTS = new Set([
  '169.254.169.254',
  'metadata.google.internal',
  'metadata.goog',
  'fd00:ec2::254',
  '[fd00:ec2::254]',
])

/** 校验管理员配置的 Webhook URL：允许内网主机与私有网段，禁止非 http/https、内嵌凭据与云元数据地址。 */
export function validateWebhookUrl(raw: string): string {
  const trimmed = raw.trim()
  if (!trimmed) throw new Error('Webhook URL 不能为空')
  let parsed: URL
  try {
    parsed = new URL(trimmed)
  } catch {
    throw new Error('Webhook URL 格式无效')
  }
  if (parsed.protocol !== 'http:' && parsed.protocol !== 'https:') {
    throw new Error(`不支持的 Webhook 协议：${parsed.protocol}，仅支持 http/https`)
  }
  if (parsed.username || parsed.password) {
    throw new Error('Webhook URL 不允许包含内嵌账号或密码')
  }
  const host = parsed.hostname.toLowerCase()
  if (!host) throw new Error('Webhook URL 缺少主机名')
  if (BLOCKED_METADATA_HOSTS.has(host)) {
    throw new Error(`禁止使用云元数据地址作为 Webhook 目标：${host}`)
  }
  return trimmed
}

/** 遮蔽 URL 末尾 path token 与全部 query 参数值，用于日志、错误摘要与 readonly 视图。 */
export function redactWebhookUrl(raw: string): string {
  try {
    const parsed = new URL(raw)
    const segments = parsed.pathname.split('/').filter((s) => s.length > 0)
    const redactedPath =
      segments.length >= 2 ? `/${segments.slice(0, -1).join('/')}/***` : parsed.pathname || '/'
    const queryKeys = [...new Set(Array.from(parsed.searchParams.keys()))]
    const redactedQuery = queryKeys.length > 0 ? `?${queryKeys.map((k) => `${k}=***`).join('&')}` : ''
    return `${parsed.origin}${redactedPath}${redactedQuery}`
  } catch {
    return '***'
  }
}

/** 将任意错误文本里可能夹带的 http/https URL 统一脱敏，防止钉钉 access_token 或路径 token 进日志/DB。 */
export function redactUrlsInText(text: string): string {
  return text.replace(/https?:\/\/[^\s"'`<>]+/gi, (matched) => redactWebhookUrl(matched))
}

/** 遮蔽 POPO 应用机器人的 appKey，用于 readonly 会话展示。 */
export function redactAppKey(raw: string | null): string | null {
  if (!raw) return raw
  const trimmed = raw.trim()
  if (trimmed.length <= 4) return '***'
  return `${trimmed.slice(0, 4)}***`
}

/** 规范化 POPO 开放平台 Base URL（默认 https://open.chat.example.com）。 */
export function normalizePopoOpenApiBase(rawUrl: string | null | undefined): string {
  const candidate = rawUrl && rawUrl.trim().length > 0 ? rawUrl.trim() : DEFAULT_POPO_OPEN_API_BASE
  return validateWebhookUrl(candidate).replace(/\/+$/, '')
}

/** 拆分并去重 POPO 应用机器人的多个接收目标（支持逗号、顿号、分号、换行分隔；留空返回空数组表示纯订阅通道）。 */
export function parsePopoAppReceivers(raw: string | null | undefined): string[] {
  if (!raw) return []
  const seen = new Set<string>()
  const out: string[] = []
  for (const part of raw.split(/[,\u3001;\r\n]+/)) {
    const trimmed = part.trim()
    if (!trimmed || seen.has(trimmed)) continue
    seen.add(trimmed)
    out.push(trimmed)
  }
  return out
}

const SUBSCRIPTION_EMAIL_RE = /^[a-z0-9._%+-]+@[a-z0-9.-]+\.[a-z]{2,}$/
const POPO_GROUP_ID_RE = /^\d{4,20}$/

/** 判断订阅目标是否为纯数字 POPO 群 ID。 */
export function isPopoGroupReceiver(raw: string): boolean {
  return POPO_GROUP_ID_RE.test(raw.trim())
}

/** 校验并规范化个人订阅邮箱（去空白并转小写，拒绝群 ID 与非法字符）。 */
export function normalizeSubscriptionEmail(raw: string): string {
  const normalized = raw.trim().toLowerCase()
  if (!normalized || normalized.length > 200 || !SUBSCRIPTION_EMAIL_RE.test(normalized)) {
    throw new Error('请输入有效的 POPO 邮箱地址（如 user@company.com）')
  }
  return normalized
}

/** 校验并规范化管理员可添加的 POPO 订阅目标（支持纯数字群 ID 或任意 POPO 邮箱）。 */
export function normalizeSubscriptionTarget(raw: string): { target: string; kind: 'email' | 'group' } {
  const trimmed = raw.trim()
  if (POPO_GROUP_ID_RE.test(trimmed)) {
    return { target: trimmed, kind: 'group' }
  }
  const normalized = trimmed.toLowerCase()
  if (normalized.length > 0 && normalized.length <= 200 && SUBSCRIPTION_EMAIL_RE.test(normalized)) {
    return { target: normalized, kind: 'email' }
  }
  throw new Error('请输入有效的 POPO 邮箱或纯数字群 ID（如 name@company.com 或 1234567）')
}

function popoCardHeader(event: AlertEvent): { headerType: number; headerTitle: string } {
  if (event.event === 'webhook.test') {
    return { headerType: 1, headerTitle: 'Forge 通知测试 · 链路验证' }
  }
  if (event.severity === 'critical') {
    return { headerType: 4, headerTitle: 'Forge 严重告警' }
  }
  if (event.severity === 'warning') {
    return { headerType: 3, headerTitle: 'Forge 运行警告' }
  }
  return { headerType: 2, headerTitle: 'Forge 状态恢复' }
}

/** 构造 POPO 应用机器人 BlitzCard 原生消息卡片请求体（`msgType: 'card'`）。 */
export function formatPopoAppCardBody(
  event: AlertEvent,
  receiver: string,
  templateUuid: string,
): {
  receiver: string
  msgType: 'card'
  message: Record<string, unknown>
} {
  const { headerType, headerTitle } = popoCardHeader(event)
  const detailEntries = Object.entries(event.details).filter(([, v]) => v !== undefined && v !== null && v !== '')
  const fields: Array<{ label: string; val: string }> = detailEntries.slice(0, 14).map(([key, val]) => ({
    label: formatDetailLabelZh(key),
    val: formatDetailValueText(key, val),
  }))
  fields.push({ label: '发生时间', val: formatTimeIsoPlus8(event.occurredAt) })

  const tagsSummary = event.runner && event.runner.tags.length > 0 ? event.runner.tags.join(', ') : '无 tag'
  const runnerSub = event.runner ? `${event.runner.hostname} · ${event.runner.executorKind} · ${tagsSummary}` : ''
  const linkUrl = event.links.runnerUrl ?? ''
  const manageUrl = event.links.manageUrl ?? ''
  const fallbackText = buildHumanMessage(event).slice(0, POPO_APP_TEXT_MAX_CHARS)

  return {
    receiver,
    msgType: 'card',
    message: {
      templateUuid,
      instanceUuid: event.deliveryId,
      options: {
        enableForward: true,
        lastMessage: `[Forge ${severityLabelZh(event.severity)}] ${event.summary}`.slice(0, 200),
        compatibleMessage: fallbackText,
      },
      publicVariableMap: {
        headerType,
        headerTitle,
        summary: event.summary,
        hasRunner: event.runner !== null,
        runnerTitle: event.runner?.name ?? '',
        runnerSub,
        hasFields: fields.length > 0,
        fields,
        hasLink: linkUrl.length > 0,
        linkLabel: '查看 Runner 详情 ↗',
        linkUrl,
        hasManageLink: manageUrl.length > 0,
        manageLabel: '管理订阅',
        manageUrl,
        footerMeta: event.event,
      },
    },
  }
}

/** 构造个人自助订阅邮箱验证卡片/富文本载荷（复用同一 BlitzCard 模板或降级为 rich_text）。 */
export function formatPopoSubscriptionVerifyBody(input: {
  receiver: string
  templateUuid: string | null | undefined
  manageUrl: string
  expiresMinutes: number
  deliveryId: string
}): Record<string, unknown> {
  const trimmedTemplateId = input.templateUuid?.trim() ?? ''
  const summary = '请点击下方链接打开 Forge 个人告警订阅管理页，配置你关注的告警事件与 Runner Tag 过滤。'
  if (trimmedTemplateId.length > 0) {
    return {
      receiver: input.receiver,
      msgType: 'card',
      message: {
        templateUuid: trimmedTemplateId,
        instanceUuid: input.deliveryId,
        options: {
          enableForward: false,
          lastMessage: `[Forge 订阅验证] 请打开链接管理 ${input.receiver} 的告警订阅（${input.expiresMinutes} 分钟内有效）`,
          compatibleMessage: `${summary}\n订阅管理链接：${input.manageUrl}\n有效期：${input.expiresMinutes} 分钟`,
        },
        publicVariableMap: {
          headerType: 1,
          headerTitle: 'Forge 告警订阅验证',
          summary,
          hasRunner: false,
          runnerTitle: '',
          runnerSub: '',
          hasFields: true,
          fields: [
            { label: '订阅邮箱', val: input.receiver },
            { label: '有效期', val: `${input.expiresMinutes} 分钟` },
          ],
          hasLink: true,
          linkLabel: '打开订阅管理 ↗',
          linkUrl: input.manageUrl,
          hasManageLink: false,
          manageLabel: '管理订阅',
          manageUrl: '',
          footerMeta: `${input.expiresMinutes} 分钟内有效`,
        },
      },
    }
  }

  return {
    receiver: input.receiver,
    msgType: 'rich_text',
    message: {
      content: [
        {
          tag: 'text',
          style: ['bold', 'background_color'],
          backgroundColor: 'purple',
          text: ' Forge 告警订阅验证 ',
        },
        {
          tag: 'text',
          text: `\n${summary}\n订阅邮箱：${input.receiver}\n有效期：${input.expiresMinutes} 分钟\n`,
        },
        {
          tag: 'text',
          style: ['bold', 'link'],
          text: '打开订阅管理 ↗',
          href: input.manageUrl,
        },
      ],
    },
  }
}

/** 构造 POPO 应用机器人彩色富文本请求体（未配置卡片模板时的默认呈现）。 */
export function formatPopoAppRichTextBody(
  event: AlertEvent,
  receiver: string,
): {
  receiver: string
  msgType: 'rich_text'
  message: { content: Array<Record<string, unknown>> }
} {
  const badgeColor =
    event.event === 'webhook.test'
      ? 'purple'
      : event.severity === 'critical'
        ? 'red'
        : event.severity === 'warning'
          ? 'orange'
          : 'green'
  const content: Array<Record<string, unknown>> = [
    {
      tag: 'text',
      style: ['bold', 'background_color'],
      backgroundColor: badgeColor,
      text: ` Forge ${severityLabelZh(event.severity)} `,
    },
    {
      tag: 'text',
      style: ['bold'],
      text: ` ${event.summary}\n`,
    },
  ]

  const lines: string[] = []
  if (event.runner) {
    const tagsText = event.runner.tags.length > 0 ? event.runner.tags.join(', ') : '（无）'
    lines.push(`Runner：${event.runner.name} (${event.runner.hostname}, ${event.runner.executorKind})`)
    lines.push(`Tags：${tagsText}`)
  }
  const detailEntries = Object.entries(event.details).filter(([, v]) => v !== undefined && v !== null && v !== '')
  for (const [key, val] of detailEntries) {
    lines.push(`${formatDetailLabelZh(key)}：${formatDetailValueText(key, val)}`)
  }
  lines.push(`事件类型：${event.event}`)
  lines.push(`发生时间：${formatTimeIsoPlus8(event.occurredAt)}`)

  let bodyText = lines.join('\n')
  if (bodyText.length > POPO_APP_RICH_TEXT_MAX_CHARS) {
    bodyText = `${bodyText.slice(0, POPO_APP_RICH_TEXT_MAX_CHARS - 1)}…`
  }
  content.push({
    tag: 'text',
    text: bodyText,
  })

  if (event.links.runnerUrl) {
    content.push({
      tag: 'text',
      text: '\n',
    })
    content.push({
      tag: 'text',
      style: ['bold', 'link'],
      text: '查看 Runner 详情 ↗',
      href: event.links.runnerUrl,
    })
  }

  return {
    receiver,
    msgType: 'rich_text',
    message: { content },
  }
}

/** 构造 POPO 应用机器人 `/open-apis/robots/v1/im/send-msg` 请求体：有模板 ID 发原生卡片，否则发彩色富文本。 */
export function formatPopoAppMessageBody(
  event: AlertEvent,
  receiver: string,
  cardTemplateId?: string | null,
): Record<string, unknown> {
  const trimmedTemplateId = cardTemplateId?.trim() ?? ''
  if (trimmedTemplateId.length > 0) {
    return formatPopoAppCardBody(event, receiver, trimmedTemplateId)
  }
  return formatPopoAppRichTextBody(event, receiver)
}

/** 判定 POPO 开放平台返回是否属于 accessToken 过期/失效（42001）。 */
export function isPopoTokenExpiredResponse(rawBody: string): boolean {
  const parsed = parseJsonSafe(rawBody)
  if (!parsed) return false
  return Number(parsed.errcode) === 42001 || Number(parsed.status) === 42001
}

function severityLabelZh(severity: AlertSeverity): string {
  if (severity === 'critical') return '严重告警'
  if (severity === 'warning') return '警告'
  return '恢复 / 通知'
}

function formatTimeIsoPlus8(epochMs: number): string {
  const d = new Date(epochMs + 8 * 3600_000)
  const pad = (n: number) => String(n).padStart(2, '0')
  return `${d.getUTCFullYear()}-${pad(d.getUTCMonth() + 1)}-${pad(d.getUTCDate())} ${pad(d.getUTCHours())}:${pad(d.getUTCMinutes())}:${pad(d.getUTCSeconds())} +08:00`
}

function formatDetailLines(event: AlertEvent): string[] {
  const lines: string[] = []
  if (event.runner) {
    const tagsText = event.runner.tags.length > 0 ? event.runner.tags.join(', ') : '（无）'
    lines.push(`Runner：${event.runner.name} (${event.runner.hostname}, ${event.runner.executorKind})`)
    lines.push(`Tags：${tagsText}`)
  }
  const detailEntries = Object.entries(event.details).filter(([, v]) => v !== undefined && v !== null && v !== '')
  for (const [key, val] of detailEntries) {
    lines.push(`${formatDetailLabelZh(key)}：${formatDetailValueText(key, val)}`)
  }
  lines.push(`事件类型：${event.event}`)
  lines.push(`时间：${formatTimeIsoPlus8(event.occurredAt)}`)
  if (event.links.runnerUrl) {
    lines.push(`详情链接：${event.links.runnerUrl}`)
  }
  return lines
}

function buildHumanMessage(event: AlertEvent): string {
  const header = `[Forge ${severityLabelZh(event.severity)}] ${event.summary}`
  return [header, ...formatDetailLines(event)].join('\n')
}

export function computeGenericSignature(secret: string, timestampMs: number, rawBody: string): string {
  const hex = createHmac('sha256', secret).update(`${timestampMs}.${rawBody}`).digest('hex')
  return `sha256=${hex}`
}

/** POPO 自定义机器人加签：key = `${timestampMs}\n${secret}`，对空字节做 HmacSHA256 再 Base64。 */
export function computePopoSign(secret: string, timestampMs: number): string {
  const stringToSign = `${timestampMs}\n${secret}`
  return createHmac('sha256', stringToSign).update('').digest('base64')
}

/** 飞书自定义机器人加签：timestamp 为秒级，key = `${timestampSec}\n${secret}`，对空字节做 HmacSHA256 再 Base64。 */
export function computeFeishuSign(secret: string, timestampSec: number): string {
  const stringToSign = `${timestampSec}\n${secret}`
  return createHmac('sha256', stringToSign).update('').digest('base64')
}

/** 钉钉自定义机器人加签：key = secret，对 `${timestampMs}\n${secret}` 做 HmacSHA256 再 Base64。 */
export function computeDingTalkSign(secret: string, timestampMs: number): string {
  const stringToSign = `${timestampMs}\n${secret}`
  return createHmac('sha256', secret).update(stringToSign).digest('base64')
}

export function formatWebhookRequest(
  format: WebhookFormat,
  url: string,
  secret: string | null,
  event: AlertEvent,
  timestampMs: number,
): FormattedWebhookRequest {
  if (format === 'generic') {
    const body = JSON.stringify(event)
    const headers: Record<string, string> = {
      'Content-Type': 'application/json',
      'X-Forge-Event': event.event,
      'X-Forge-Delivery': event.deliveryId,
      'X-Forge-Timestamp': String(timestampMs),
    }
    if (secret) {
      headers['X-Forge-Signature-256'] = computeGenericSignature(secret, timestampMs, body)
    }
    return { url, headers, body }
  }

  if (format === 'popo') {
    const payload: Record<string, string> = {
      message: buildHumanMessage(event),
    }
    if (secret) {
      payload.timestamp = String(timestampMs)
      payload.signData = computePopoSign(secret, timestampMs)
    }
    return {
      url,
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(payload),
    }
  }

  if (format === 'feishu') {
    const template = event.severity === 'critical' ? 'red' : event.severity === 'warning' ? 'orange' : 'green'
    const markdownLines = formatDetailLines(event).map((l) => `- ${l}`)
    if (event.links.runnerUrl) {
      markdownLines.push(`[查看 Runner 详情](${event.links.runnerUrl})`)
    }
    const payload: Record<string, unknown> = {
      msg_type: 'interactive',
      card: {
        config: { wide_screen_mode: true },
        header: {
          template,
          title: {
            tag: 'plain_text',
            content: `[Forge ${severityLabelZh(event.severity)}] ${event.summary}`,
          },
        },
        elements: [
          {
            tag: 'markdown',
            content: markdownLines.join('\n'),
          },
        ],
      },
    }
    if (secret) {
      const timestampSec = Math.floor(timestampMs / 1000)
      payload.timestamp = String(timestampSec)
      payload.sign = computeFeishuSign(secret, timestampSec)
    }
    return {
      url,
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(payload),
    }
  }

  if (format === 'dingtalk') {
    const title = `[Forge ${severityLabelZh(event.severity)}] ${event.summary}`
    const markdownLines = [`### ${title}`, '', ...formatDetailLines(event).map((l) => `- ${l}`)]
    let targetUrl = url
    if (secret) {
      const parsed = new URL(url)
      parsed.searchParams.set('timestamp', String(timestampMs))
      parsed.searchParams.set('sign', computeDingTalkSign(secret, timestampMs))
      targetUrl = parsed.toString()
    }
    return {
      url: targetUrl,
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({
        msgtype: 'markdown',
        markdown: {
          title,
          text: markdownLines.join('\n'),
        },
      }),
    }
  }

  if (format === 'popo_app') {
    throw new Error('popo_app 格式须通过 POPO 应用机器人 token + send-msg 专用链路投递')
  }

  // slack
  const title = `[Forge ${severityLabelZh(event.severity)}] ${event.summary}`
  const sectionText = formatDetailLines(event).join('\n')
  return {
    url,
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({
      text: title,
      blocks: [
        {
          type: 'header',
          text: { type: 'plain_text', text: title.slice(0, 150) },
        },
        {
          type: 'section',
          text: { type: 'mrkdwn', text: sectionText },
        },
        {
          type: 'context',
          elements: [{ type: 'mrkdwn', text: `delivery: \`${event.deliveryId}\` · event: \`${event.event}\`` }],
        },
      ],
    }),
  }
}

const POPO_RETRYABLE_ERRCODES = new Set([-1, 408, 416, 480, 42001])

function parseJsonSafe(rawBody: string): Record<string, unknown> | null {
  try {
    const parsed: unknown = JSON.parse(rawBody)
    if (parsed !== null && typeof parsed === 'object' && !Array.isArray(parsed)) {
      return parsed as Record<string, unknown>
    }
    return null
  } catch {
    return null
  }
}

export function verifyWebhookResponse(format: WebhookFormat, httpStatus: number, rawBody: string): WebhookResponseCheck {
  if (httpStatus < 200 || httpStatus >= 300) {
    const retryable = httpStatus >= 500 || httpStatus === 408 || httpStatus === 429
    return {
      ok: false,
      retryable,
      errorMessage: `HTTP ${httpStatus}`,
    }
  }

  if (format === 'generic') {
    return { ok: true, retryable: false, errorMessage: null }
  }

  if (format === 'slack') {
    const trimmed = rawBody.trim()
    if (trimmed === '' || trimmed === 'ok') {
      return { ok: true, retryable: false, errorMessage: null }
    }
    const parsed = parseJsonSafe(trimmed)
    if (parsed && parsed.ok === false) {
      return {
        ok: false,
        retryable: false,
        errorMessage: `Slack 业务错误：${String(parsed.error ?? 'unknown')}`,
      }
    }
    return { ok: true, retryable: false, errorMessage: null }
  }

  const parsed = parseJsonSafe(rawBody)
  if (!parsed) {
    return {
      ok: false,
      retryable: false,
      errorMessage: `${format} 响应不是合法 JSON`,
    }
  }

  if (format === 'popo' || format === 'popo_app') {
    const errcode = parsed.errcode
    if (errcode === 0) return { ok: true, retryable: false, errorMessage: null }
    const numericCode = typeof errcode === 'number' ? errcode : Number(errcode)
    const retryable = Number.isFinite(numericCode) && POPO_RETRYABLE_ERRCODES.has(numericCode)
    const errmsg = typeof parsed.errmsg === 'string' ? parsed.errmsg : ''
    return {
      ok: false,
      retryable,
      errorMessage: `POPO 业务错误 errcode=${String(errcode ?? 'missing')}${errmsg ? ` (${errmsg})` : ''}`,
    }
  }

  if (format === 'feishu') {
    const code = parsed.code ?? parsed.StatusCode
    if (code === 0) return { ok: true, retryable: false, errorMessage: null }
    const numericCode = typeof code === 'number' ? code : Number(code)
    const retryable = numericCode === 9499 || numericCode === 11232 || numericCode === 429
    const msg = typeof parsed.msg === 'string' ? parsed.msg : typeof parsed.StatusMessage === 'string' ? parsed.StatusMessage : ''
    return {
      ok: false,
      retryable,
      errorMessage: `飞书业务错误 code=${String(code ?? 'missing')}${msg ? ` (${msg})` : ''}`,
    }
  }

  // dingtalk
  const errcode = parsed.errcode
  if (errcode === 0) return { ok: true, retryable: false, errorMessage: null }
  const numericCode = typeof errcode === 'number' ? errcode : Number(errcode)
  const errmsg = typeof parsed.errmsg === 'string' ? parsed.errmsg : ''
  const retryable = numericCode === -1 || numericCode === 408 || numericCode === 429 || errmsg.toLowerCase().includes('rate')
  return {
    ok: false,
    retryable,
    errorMessage: `钉钉业务错误 errcode=${String(errcode ?? 'missing')}${errmsg ? ` (${errmsg})` : ''}`,
  }
}
