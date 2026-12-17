// manager/web/src/components/copy-button.tsx
//
// 通用"复制到剪贴板"按钮——从 `pages/relays.tsx` 的部署模板面板抽出来（那里原本是唯一
// 消费方，行为完全没变）。批次 2（`docs/design/31`）新增 `/runners/:id`、`/projects/:id`、
// `/relays/:id` 三个实体深链接后，三个列表页都要一个"复制链接"入口——不能各写一份
// （§67：同一个动作有 N 个调用点时，抽成一份、照已经做对的那一处）。

import { useState } from 'react'
import { Button } from '@/components/ui/button'
import { useLocale } from '@/lib/i18n'

export function CopyButton({
  text,
  label,
  copiedLabel,
  size = 'sm',
}: {
  text: string
  label?: string
  copiedLabel?: string
  size?: 'sm' | 'default'
}) {
  const { t } = useLocale()
  const [copied, setCopied] = useState(false)
  return (
    <Button
      variant="outline"
      size={size}
      onClick={() => {
        void navigator.clipboard?.writeText(text).then(() => {
          setCopied(true)
          setTimeout(() => setCopied(false), 1500)
        })
      }}
    >
      {copied ? (copiedLabel ?? t('copied')) : (label ?? t('copy'))}
    </Button>
  )
}

/**
 * 复制"当前 origin + path"这条完整链接——三个实体列表页（批次 2）的"复制链接"入口统一
 * 走这个，不各自拼 `window.location.origin` 一遍。
 *
 * `window.location.origin` 在渲染期间读取而不是存进 state：它在一次会话里不会变，跟
 * `pages/login.tsx`/`components/require-auth.tsx` 读 `window.location` 的既有惯例一致。
 */
export function CopyLinkButton({ path, label }: { path: string; label?: string }) {
  const { t } = useLocale()
  return <CopyButton text={`${window.location.origin}${path}`} label={label ?? t('copyLink')} copiedLabel={t('copiedLink')} />
}
