// manager/web/src/components/alert-rule-fields.tsx —— 告警规则共用字段（事件勾选 + Runner Tag + 冷却期）
//
// 供「通知通道编辑页」「团队与群聊订阅编辑卡片」「个人自助订阅面板」共同复用，避免三处各写一份逻辑。

import { useState } from 'react'
import { Sparkles, Tag } from 'lucide-react'
import {
  ALL_SUBSCRIBABLE_EVENTS,
  COOLDOWN_PRESETS,
  CRITICAL_ALERT_EVENTS,
  EVENT_OPTIONS,
  eventLabel,
} from '@/lib/alert-events'
import { Localized, useLocale } from '@/lib/i18n'
import { cn } from '@/lib/utils'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import type { SubscribableAlertEventType } from '@schema'

export interface AlertRuleFieldsProps {
  events: SubscribableAlertEventType[]
  onEventsChange: (next: SubscribableAlertEventType[]) => void
  tags: string[]
  onTagsChange: (next: string[]) => void
  availableTags?: string[]
  cooldownSeconds: number
  onCooldownSecondsChange: (next: number) => void
  disabled?: boolean
  eventColumns?: 2 | 3
  allowCustomCooldown?: boolean
}

export function AlertRuleFields({
  events,
  onEventsChange,
  tags,
  onTagsChange,
  availableTags = [],
  cooldownSeconds,
  onCooldownSecondsChange,
  disabled = false,
  eventColumns = 2,
  allowCustomCooldown = false,
}: AlertRuleFieldsProps) {
  const { locale } = useLocale()
  const [customTagInput, setCustomTagInput] = useState('')

  const toggleEvent = (event: SubscribableAlertEventType, checked: boolean) => {
    const nextSet = new Set(events)
    if (checked) {
      nextSet.add(event)
      const opt = EVENT_OPTIONS.find((o) => o.value === event)
      if (opt?.pair) nextSet.add(opt.pair)
    } else {
      nextSet.delete(event)
    }
    onEventsChange(ALL_SUBSCRIBABLE_EVENTS.filter((item) => nextSet.has(item)))
  }

  const toggleTag = (tag: string) => {
    if (tags.includes(tag)) {
      onTagsChange(tags.filter((item) => item !== tag))
    } else {
      onTagsChange([...tags, tag])
    }
  }

  const addCustomTags = () => {
    const tokens = customTagInput
      .split(/[\s,]+/)
      .map((s) => s.trim())
      .filter((s) => s.length > 0)
    if (tokens.length === 0) return
    onTagsChange([...new Set([...tags, ...tokens])])
    setCustomTagInput('')
  }

  const displayTags = [...new Set([...availableTags, ...tags])]

  return (
    <div className="space-y-5">
      <div className="space-y-2.5">
        <div className="flex flex-wrap items-center justify-between gap-2">
          <Label className="text-sm font-medium">
            <Localized zh="订阅告警事件" en="Alert Events" />
          </Label>
          <div className="flex flex-wrap gap-1.5">
            <Button
              type="button"
              size="sm"
              variant="outline"
              disabled={disabled}
              className="h-7 px-2.5 text-xs"
              onClick={() => onEventsChange([...ALL_SUBSCRIBABLE_EVENTS])}
            >
              <Sparkles className="size-3" aria-hidden="true" />
              <Localized zh="全部告警" en="All events" />
            </Button>
            <Button
              type="button"
              size="sm"
              variant="outline"
              disabled={disabled}
              className="h-7 px-2.5 text-xs"
              onClick={() => onEventsChange([...CRITICAL_ALERT_EVENTS])}
            >
              <Localized zh="仅严重与故障" en="Critical & faults only" />
            </Button>
          </div>
        </div>

        <div
          className={cn(
            'grid grid-cols-1 gap-2.5 rounded-lg border border-zinc-200 bg-zinc-50/50 p-3.5',
            eventColumns === 3 ? 'sm:grid-cols-2 lg:grid-cols-3' : 'sm:grid-cols-2',
          )}
        >
          {EVENT_OPTIONS.map((opt) => (
            <label
              key={opt.value}
              className={cn(
                'flex items-center gap-2 text-xs text-zinc-700',
                disabled ? 'cursor-not-allowed opacity-60' : 'cursor-pointer',
              )}
            >
              <input
                type="checkbox"
                disabled={disabled}
                checked={events.includes(opt.value)}
                onChange={(e) => toggleEvent(opt.value, e.target.checked)}
              />
              <span>{eventLabel(opt.value, locale)}</span>
            </label>
          ))}
        </div>
      </div>

      <div className="space-y-2.5">
        <div className="flex items-center justify-between gap-2">
          <Label className="flex items-center gap-1.5 text-sm font-medium">
            <Tag className="size-3.5 text-zinc-500" aria-hidden="true" />
            <Localized zh="Runner Tag 过滤（留空=接收全部构建机）" en="Runner Tag Filter (empty = all runners)" />
          </Label>
          {tags.length > 0 && (
            <button
              type="button"
              disabled={disabled}
              className="text-xs text-zinc-500 hover:text-zinc-900"
              onClick={() => onTagsChange([])}
            >
              <Localized zh="清空为全部" en="Clear (all)" />
            </button>
          )}
        </div>

        {displayTags.length > 0 && (
          <div className="flex flex-wrap gap-1.5">
            {displayTags.map((tag) => {
              const active = tags.includes(tag)
              return (
                <button
                  key={tag}
                  type="button"
                  disabled={disabled}
                  onClick={() => toggleTag(tag)}
                  className={cn(
                    'rounded-md border px-2.5 py-1 text-xs font-medium transition-colors',
                    active
                      ? 'border-zinc-900 bg-zinc-900 text-white'
                      : 'border-zinc-200 bg-white text-zinc-600 hover:border-zinc-300 hover:text-zinc-900',
                  )}
                >
                  {tag}
                </button>
              )
            })}
          </div>
        )}

        <div className="flex max-w-md gap-2">
          <Input
            value={customTagInput}
            disabled={disabled}
            onChange={(e) => setCustomTagInput(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === 'Enter') {
                e.preventDefault()
                addCustomTags()
              }
            }}
            placeholder={
              locale === 'en-US' ? 'Add custom tag, e.g. acme-app-ios' : '手动补充 Tag，例如 acme-app-ios'
            }
          />
          <Button type="button" variant="outline" onClick={addCustomTags} disabled={disabled || !customTagInput.trim()}>
            <Localized zh="添加" en="Add" />
          </Button>
        </div>
      </div>

      <div className="space-y-2">
        <Label className="text-sm font-medium">
          <Localized zh="瞬时故障冷却间隔（runner.fault）" en="Fault Cooldown (runner.fault)" />
        </Label>
        <div className="flex flex-wrap items-center gap-2">
          {COOLDOWN_PRESETS.map((preset) => (
            <button
              key={preset.value}
              type="button"
              disabled={disabled}
              onClick={() => onCooldownSecondsChange(preset.value)}
              className={cn(
                'rounded-md border px-3 py-1.5 text-xs font-medium transition-colors',
                cooldownSeconds === preset.value
                  ? 'border-zinc-900 bg-zinc-900 text-white'
                  : 'border-zinc-200 bg-white text-zinc-600 hover:border-zinc-300',
              )}
            >
              {locale === 'en-US' ? preset.en : preset.zh}
            </button>
          ))}

          {allowCustomCooldown && (
            <div className="flex items-center gap-1.5 pl-1">
              <Input
                type="number"
                min={0}
                max={86400}
                disabled={disabled}
                aria-label={locale === 'en-US' ? 'Cooldown seconds' : '冷却秒数'}
                className="h-8 w-24"
                value={cooldownSeconds}
                onChange={(e) => {
                  const parsed = Number(e.target.value)
                  if (Number.isFinite(parsed) && parsed >= 0) {
                    onCooldownSecondsChange(Math.min(86400, Math.floor(parsed)))
                  }
                }}
              />
              <span className="text-xs text-zinc-500">
                <Localized zh="秒" en="sec" />
              </span>
            </div>
          )}
        </div>
      </div>
    </div>
  )
}
