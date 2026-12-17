// manager/web/src/lib/alert-events.ts —— 告警事件选项与展示文案共享模块（webhooks.tsx 与 subscribe.tsx 共用）

import type { Locale } from '@/lib/i18n'
import type { AlertEventType, SubscribableAlertEventType } from '@schema'

export const EVENT_OPTIONS: Array<{
  value: SubscribableAlertEventType
  zh: string
  en: string
  pair?: SubscribableAlertEventType
}> = [
  { value: 'runner.offline', zh: 'Runner 心跳离线', en: 'Runner offline', pair: 'runner.recovered' },
  { value: 'runner.recovered', zh: 'Runner 恢复上线', en: 'Runner recovered' },
  { value: 'runner.disk_critical', zh: '磁盘空间危急 (<10%)', en: 'Disk critical (<10%)', pair: 'runner.disk_recovered' },
  { value: 'runner.disk_recovered', zh: '磁盘空间恢复', en: 'Disk recovered' },
  { value: 'runner.fault', zh: 'Runner 侧故障 / 软降级', en: 'Runner-side fault / demotion' },
  { value: 'runner.tunnel_disconnected', zh: '反向隧道断连', en: 'Tunnel disconnected', pair: 'runner.tunnel_recovered' },
  { value: 'runner.tunnel_recovered', zh: '反向隧道恢复', en: 'Tunnel recovered' },
  { value: 'runner.protocol_incompatible', zh: '协议不兼容', en: 'Protocol incompatible', pair: 'runner.protocol_recovered' },
  { value: 'runner.protocol_recovered', zh: '协议恢复兼容', en: 'Protocol recovered' },
]

export const ALL_SUBSCRIBABLE_EVENTS: SubscribableAlertEventType[] = EVENT_OPTIONS.map((o) => o.value)

export const CRITICAL_ALERT_EVENTS: SubscribableAlertEventType[] = [
  'runner.offline',
  'runner.recovered',
  'runner.disk_critical',
  'runner.disk_recovered',
  'runner.fault',
]

export function eventLabel(event: AlertEventType, locale: Locale): string {
  if (event === 'webhook.test') return locale === 'en-US' ? 'Test ping' : '测试通知'
  const found = EVENT_OPTIONS.find((e) => e.value === event)
  if (!found) return event
  return locale === 'en-US' ? found.en : found.zh
}

export const COOLDOWN_PRESETS: Array<{ value: number; zh: string; en: string }> = [
  { value: 300, zh: '5 分钟', en: '5 min' },
  { value: 900, zh: '15 分钟', en: '15 min' },
  { value: 1800, zh: '30 分钟', en: '30 min' },
  { value: 3600, zh: '1 小时', en: '1 hour' },
]

const POPO_GROUP_ID_RE = /^\d{4,20}$/

/** 判断接收目标是否为纯数字 POPO 群 ID。 */
export function isPopoGroupTarget(raw: string): boolean {
  return POPO_GROUP_ID_RE.test(raw.trim())
}

/** 将逗号、顿号、分号、换行分隔的接收目标字符串拆分为去重列表。 */
export function splitReceiversText(raw: string): string[] {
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
