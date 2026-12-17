// manager/web/src/components/clear-reports-dialog.tsx —— Reports 两阶段清空对话框（docs/design/19 阶段 1）
//
// 【先讲意图】清空报告是破坏性、不可逆操作，交互做成两阶段：
//   ① 打开对话框时先调 preview，冻结一份快照（数量/预估字节/确认短语/5 分钟过期）；
//   ② 用户输入 `DELETE N REPORTS` 短语后才能 confirm，confirm 同步返回逐 target 结果。
// 快照驱动（§5.4 设计）：对话框显示的是 preview 的冻结数字，不是 React Query 当前列表长度
// 冒充执行目标数——确认窗口开着时新上传的报告不在本次清理范围（C1），后端点名"确认集合 =
// 执行集合"。结果页展示 succeeded/partial_failed + 实际释放字节 + 失败项，部分失败**不**自动
// 关对话框装成功（§8.1）。

import { useState } from 'react'
import { Trash2 } from 'lucide-react'
import { useQueryClient } from '@tanstack/react-query'
import { api, ApiError, type CleanupConfirm } from '@/lib/api'
import { formatBytes } from '@/lib/format'
import {
  AlertDialog,
  AlertDialogCancel,
  AlertDialogContent,
  AlertDialogDescription,
  AlertDialogFooter,
  AlertDialogHeader,
  AlertDialogTitle,
  AlertDialogTrigger,
} from '@/components/ui/alert-dialog'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { Localized, useLocale } from '@/lib/i18n'

export function ClearReportsDialog() {
  const { locale, t } = useLocale()
  const qc = useQueryClient()
  const [open, setOpen] = useState(false)
  // preview 快照；confirm 最终结果。
  const [preview, setPreview] = useState<{ previewId: string; targetCount: number; estimatedBytes: number; confirmationPhrase: string; expiresAt: number } | null>(null)
  const [result, setResult] = useState<CleanupConfirm | null>(null)
  const [phrase, setPhrase] = useState('')
  const [pending, setPending] = useState(false)
  const [error, setError] = useState<ApiError | string | null>(null)

  const loadPreview = async () => {
    setPending(true)
    setError(null)
    setResult(null)
    setPhrase('')
    try {
      setPreview(await api.clearPreview())
    } catch (err) {
      setError(err instanceof ApiError ? err.message : String(err))
      setPreview(null)
    } finally {
      setPending(false)
    }
  }

  const runConfirm = async () => {
    if (!preview) return
    setPending(true)
    setError(null)
    try {
      setResult(await api.clearConfirm({ previewId: preview.previewId, confirmationPhrase: phrase }))
      void qc.invalidateQueries({ queryKey: ['reports'] })
    } catch (err) {
      setError(err instanceof ApiError ? err.message : String(err))
    } finally {
      setPending(false)
    }
  }

  const phraseMatches = preview !== null && phrase === preview.confirmationPhrase

  return (
    <AlertDialog
      open={open}
      onOpenChange={(next) => {
        if (pending) return
        setOpen(next)
        if (next) void loadPreview()
        else {
          setPreview(null)
          setResult(null)
          setError(null)
          setPhrase('')
        }
      }}
    >
      <AlertDialogTrigger asChild>
        <Button variant="ghost" size="sm" className="text-red-600 hover:text-red-700">
          <Trash2 className="size-3.5" aria-hidden="true" />
          <Localized zh="清空报告" en="Clear reports" />
        </Button>
      </AlertDialogTrigger>
      <AlertDialogContent>
        <AlertDialogHeader>
          <AlertDialogTitle><Localized zh="清空全部客户端日志？" en="Clear all client reports?" /></AlertDialogTitle>
          <AlertDialogDescription asChild>
            <div className="space-y-2 text-left">
              {error && <p className="text-sm text-red-600">{error instanceof ApiError ? error.localizedMessage(locale) : error}</p>}
              {result ? (
                <CleanupResultView result={result} />
              ) : preview && preview.targetCount > 0 ? (
                <>
                  <p>
                    将删除<strong> {preview.targetCount} 条</strong>报告（预估 {formatBytes(preview.estimatedBytes)}
                    ）。<Localized zh="已冻结快照：确认之后新上传的报告" en="The snapshot is frozen; reports uploaded after confirmation " /><strong><Localized zh="不属于" en="are not part of" /></strong><Localized zh="本次清理。" en=" this cleanup." />
                  </p>
                  <p>
                    请输入确认短语{' '}
                    <code className="rounded bg-zinc-100 px-1 font-mono text-xs">{preview.confirmationPhrase}</code>{' '}
                    以继续。诊断日志没有回收站，删除不可恢复。
                  </p>
                  <Input
                    value={phrase}
                    onChange={(e) => setPhrase(e.target.value)}
                    placeholder={preview.confirmationPhrase}
                    aria-label={locale === 'en-US' ? 'Confirmation phrase' : '确认短语'}
                    className="font-mono"
                  />
                </>
              ) : preview ? (
                <p><Localized zh="当前没有可清空的报告。" en="There are no reports to clear." /></p>
              ) : (
                <p><Localized zh="正在冻结报告快照…" en="Freezing report snapshot…" /></p>
              )}
            </div>
          </AlertDialogDescription>
        </AlertDialogHeader>
        <AlertDialogFooter>
          <AlertDialogCancel disabled={pending}>{result ? t('close') : t('cancel')}</AlertDialogCancel>
          {!result && (
            <Button variant="destructive" disabled={pending || !phraseMatches} onClick={() => void runConfirm()}>
              {pending ? (locale === 'en-US' ? 'Working…' : '处理中…') : (locale === 'en-US' ? 'Delete all' : '全部删除')}
            </Button>
          )}
        </AlertDialogFooter>
      </AlertDialogContent>
    </AlertDialog>
  )
}

/** confirm 结果视图：成功/失败/已不存在计数 + 实际释放字节 + 失败项（含重试指引）。 */
function CleanupResultView({ result }: { result: CleanupConfirm }) {
  const failedTargets = result.targets.filter((t) => t.result === 'failed')
  return (
    <div className="space-y-2">
      <p>
        <Localized zh={result.result === 'succeeded' ? '清理完成。' : '清理部分完成。'} en={result.result === 'succeeded' ? 'Cleanup complete.' : 'Cleanup partially complete.'} />
        <Localized zh={`删除 ${result.succeededCount} 条、已不存在 ${result.alreadyAbsentCount} 条、失败 ${result.failedCount} 条，实际释放 ${formatBytes(result.freedBytes)}。`} en={`Deleted ${result.succeededCount}, already absent ${result.alreadyAbsentCount}, failed ${result.failedCount}; freed ${formatBytes(result.freedBytes)}.`} />
      </p>
      {failedTargets.length > 0 && (
        <div className="rounded-md border border-red-200 bg-red-50 px-3 py-2">
          <p className="text-sm font-medium text-red-700"><Localized zh="以下报告删除失败（行已保留，可稍后重试）：" en="The following reports could not be deleted (rows were retained for retry):" /></p>
          <ul className="mt-1 list-inside list-disc text-xs text-red-600">
            {failedTargets.map((t) => (
              <li key={t.reportId} className="font-mono">
                {t.reportId}
                {t.error ? <span className="text-red-500"> — {t.error}</span> : null}
              </li>
            ))}
          </ul>
        </div>
      )}
    </div>
  )
}
