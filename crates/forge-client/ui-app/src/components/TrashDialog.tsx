import { useEffect, useState } from 'react'
import { Loader2 } from 'lucide-react'
import { Button } from '@/components/ui/button'
import { ModalShell } from '@/components/Feedback'
import { fetchTrash, restoreJob, type TrashItem } from '@/lib/api'
import { fmtBytes, fmtRemoteCommand, fmtTime } from '@/lib/format'

/**
 * 「回收站」对话框（设计稿 §9.2/9.3/9.4）。
 *
 * 每次打开都重新拉 `GET /api/trash`（不常驻轮询——回收站不是高频变化的东西，打开时
 * 是新鲜的就够了）。还原走 `POST /api/jobs/{id}/restore`，成功后：从本地列表移除该条 +
 * `refreshJobs()` 让侧栏/总览重新拉取（还原的记录要在那边重新出现）。
 */
export function TrashDialog({
  open,
  onClose,
  toast,
  refreshJobs,
}: {
  open: boolean
  onClose: () => void
  toast: (t: string, k?: 'info' | 'error') => void
  refreshJobs: () => void
}) {
  const [items, setItems] = useState<TrashItem[] | null>(null)
  const [totalBytes, setTotalBytes] = useState(0)
  const [err, setErr] = useState<string | null>(null)
  const [restoringId, setRestoringId] = useState<string | null>(null)

  useEffect(() => {
    if (!open) return
    let alive = true
    setErr(null)
    setItems(null)
    fetchTrash()
      .then((r) => {
        if (!alive) return
        setItems(r.items)
        setTotalBytes(r.bytes)
      })
      .catch((e: unknown) => {
        if (alive) setErr(String((e as Error)?.message ?? e))
      })
    return () => {
      alive = false
    }
  }, [open])

  const onRestore = async (id: string) => {
    if (restoringId) return
    setRestoringId(id)
    try {
      const r = await restoreJob(id)
      if (r.ok) {
        // 🔴 真机走查发现的缺陷：只摘 `items`、没扣 `totalBytes`，还原到"回收站是空的"
        // 之后脚注仍然写着上一条记录的体积——数字和它旁边那句话对不上。
        const restored = items?.find((it) => it.id === id)
        setItems((prev) => prev?.filter((it) => it.id !== id) ?? null)
        if (restored) setTotalBytes((prev) => Math.max(0, prev - restored.bytes))
        toast('已还原，记录重新出现在左栏')
        refreshJobs()
      } else {
        toast('还原失败：' + r.error, 'error')
      }
    } finally {
      setRestoringId(null)
    }
  }

  return (
    <ModalShell
      open={open}
      title="回收站"
      width="md"
      onDismiss={onClose}
      footer={
        <div className="flex items-center justify-between gap-2">
          <span className="text-xs text-muted-foreground">
            {items ? `${items.length} 条 · 共 ${fmtBytes(totalBytes)}` : null}
          </span>
          <Button type="button" variant="outline" onClick={onClose}>
            关闭
          </Button>
        </div>
      }
    >
      {err ? (
        <div id="trash-error" className="rounded-lg border border-err-bd bg-err-bg px-2.5 py-2 text-xs break-words text-destructive">
          {err}
        </div>
      ) : items === null ? (
        <div className="flex items-center gap-1.5 text-xs text-muted-foreground">
          <Loader2 className="size-3 animate-spin" />
          正在读回收站…
        </div>
      ) : items.length === 0 ? (
        <div id="trash-empty" className="py-6 text-center text-xs text-muted-foreground">
          回收站是空的
        </div>
      ) : (
        <ul className="scroll-thin flex max-h-[50vh] flex-col gap-1.5 overflow-y-auto text-xs">
          {items.map((it) => (
            <li
              key={it.id}
              data-trash-item={it.id}
              className="flex items-start gap-2 rounded-md border border-border px-2 py-1.5"
            >
              <div className="min-w-0 flex-1">
                <div className="truncate font-mono">{fmtRemoteCommand(it.command ?? undefined) || it.id}</div>
                <div className="mt-0.5 truncate text-[11px] text-muted-foreground" title={it.cwd ?? undefined}>
                  {it.cwd ?? '—'}
                </div>
                <div className="mt-0.5 text-[11px] text-muted-foreground">
                  {it.deletedAt ? `删除于 ${fmtTime(new Date(it.deletedAt).getTime())}` : null} · {fmtBytes(it.bytes)}
                </div>
              </div>
              <Button
                type="button"
                variant="outline"
                size="xs"
                disabled={restoringId === it.id}
                onClick={() => void onRestore(it.id)}
                className="shrink-0"
              >
                {restoringId === it.id ? '还原中…' : '恢复'}
              </Button>
            </li>
          ))}
        </ul>
      )}
    </ModalShell>
  )
}
