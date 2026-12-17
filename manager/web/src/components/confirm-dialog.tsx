// manager/web/src/components/confirm-dialog.tsx
//
// 危险操作的统一模式（05 篇「组件复用总表」：AlertDialog = 取消构建/吊销 token/禁用 runner/
// 回收 workspace，红色主按钮 + 后果文案）。封装一层，统一"确认中禁用按钮 + 失败时把错误
// 显示在对话框里而不是关闭对话框"这套交互，四个危险操作页面各自复用，不用各写一遍状态机。

import { useState, type ReactNode } from 'react'
import {
  AlertDialog,
  AlertDialogContent,
  AlertDialogDescription,
  AlertDialogFooter,
  AlertDialogHeader,
  AlertDialogTitle,
  AlertDialogTrigger,
} from '@/components/ui/alert-dialog'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { useLocale } from '@/lib/i18n'

export function ConfirmDialog({
  trigger,
  title,
  description,
  confirmLabel = '确认',
  destructive = true,
  onConfirm,
  reasonField,
  onOpenChange,
}: {
  trigger: ReactNode
  title: string
  description: ReactNode
  confirmLabel?: string
  destructive?: boolean
  onConfirm: () => Promise<void> | void
  onOpenChange?: (open: boolean) => void
  // 【2026-09-04 补】可选的单行原因输入——目前只有"禁用 runner"用它（一个没有填写入口的
  // 原因字段永远是 null，那是假审计）。不做成 onConfirm(reason) 参数传递，是因为这四个
  // 危险操作共用同一个组件，改 onConfirm 签名会牵动另外三处调用点；调用方自己在闭包里
  // 拿 value，组件只负责渲染输入框和维护它的本地状态。
  reasonField?: { label: string; placeholder?: string; value: string; onChange: (v: string) => void }
}) {
  const { locale, t } = useLocale()
  const [open, setOpen] = useState(false)
  const [pending, setPending] = useState(false)
  const [error, setError] = useState<string | null>(null)

  const handleConfirm = async () => {
    setPending(true)
    setError(null)
    try {
      await onConfirm()
      setOpen(false)
      onOpenChange?.(false)
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err))
    } finally {
      setPending(false)
    }
  }

  return (
    <AlertDialog
      open={open}
      onOpenChange={(next) => {
        if (!pending) {
          setOpen(next)
          onOpenChange?.(next)
          if (!next) setError(null)
        }
      }}
    >
      <AlertDialogTrigger asChild>{trigger}</AlertDialogTrigger>
      <AlertDialogContent>
        <AlertDialogHeader>
          <AlertDialogTitle>{title}</AlertDialogTitle>
          <AlertDialogDescription>{description}</AlertDialogDescription>
        </AlertDialogHeader>
        {reasonField && (
          <div className="px-4">
            <label className="mb-1 block text-xs text-zinc-500">{reasonField.label}</label>
            <Input
              value={reasonField.value}
              onChange={(e) => reasonField.onChange(e.target.value)}
              placeholder={reasonField.placeholder}
              disabled={pending}
            />
          </div>
        )}
        {error && <p className="px-4 text-sm text-red-600">{error}</p>}
        <AlertDialogFooter>
          <Button variant="outline" disabled={pending} onClick={() => { setOpen(false); onOpenChange?.(false) }}>
            {t('cancel')}
          </Button>
          <Button variant={destructive ? 'destructive' : 'default'} disabled={pending} onClick={handleConfirm}>
            {pending ? (locale === 'en-US' ? 'Working…' : '处理中…') : confirmLabel}
          </Button>
        </AlertDialogFooter>
      </AlertDialogContent>
    </AlertDialog>
  )
}
