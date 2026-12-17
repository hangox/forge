import { useCallback, useEffect, useState } from 'react'
import { deleteJob, restoreJob } from '@/lib/api'
import { fmtRemoteCommand } from '@/lib/format'
import type { Job } from '@/lib/types'
import type { Confirm, ToastOptions } from '@/components/Feedback'

const UNDO_WINDOW_MS = 10_000

type ToastFn = (t: string, k?: 'info' | 'error', opts?: ToastOptions) => void

/**
 * 单条删除的完整交互（「管理构建历史」MVP v1；批量删除留给下一轮）：
 * 确认框 → `DELETE` → 乐观从界面移除 → 撤销 toast（10 秒，点击调 `restore`）。
 * ⚠️ 最后那一步**只在 `undoable`（默认 `true`）时发生**——给不出撤销入口的外壳（移动端）
 * 传 `false`，那时确认框不承诺 10 秒、toast 只说回收站那条路。见 `undoable` 的文档注释。
 *
 * 🔴 **乐观删除落在一个 `deletedIds: Set<string>` 上，不是直接改 `jobs` 数组**——`jobs`
 * 来自 `useJobs` 的轮询，外壳没有"本地权威列表"可改；调用方用这个集合在渲染前过滤。
 *
 * ⚠️ **`deletedIds` 会跟着 `jobs` 自动纠正**（见下面那个 effect）：如果某个 id 后来又出现在
 * 服务端列表里（无论是这次撤销、还是别的标签页/CLI 独立还原的），就把它从集合里摘掉——
 * 否则一个已经真实恢复的记录会因为一条陈旧的本地标记继续被界面隐藏，而没有任何东西报错。
 */
export function useDeleteJob({
  jobs,
  ask,
  toast,
  refreshJobs,
  undoable = true,
}: {
  jobs: Job[]
  ask: Confirm['ask']
  toast: ToastFn
  refreshJobs: () => void
  /**
   * 这次删除**能不能**给"撤销"入口（默认 `true`）。
   *
   * 🔴 **它同时决定两处文案，必须是一个判据**：确认框正文里那句承诺（「10 秒内可撤销」）
   * 和成功 toast 上那颗「撤销」。分开判的后果 2026-09-15 被 qa 实测到——移动端当初只适配了
   * **toast**（`useMobileModel` 的 `deleteToast` 换成真话），确认框那条**照旧承诺 10 秒**
   * ⇒ 用户去找一个不存在的按钮（CLAUDE.md §㉞：不是不说话，是说了但说错了）。
   * 把两处收在同一个参数上之后，「承诺了却给不出」在**调用点**就写不出来了。
   *
   * 什么时候传 `false`：外壳渲染不了这个动作。移动端的 `ToastM` 按 §5.10 是**纯展示**
   * （2 秒淡出、`pointer-events-none`），既放不下按钮、也塞不进 10 秒窗口
   * ⇒ 那边只能走**回收站**那条路（文案就照实说这一条）。
   */
  undoable?: boolean
}) {
  const [deletedIds, setDeletedIds] = useState<Set<string>>(new Set())

  useEffect(() => {
    if (deletedIds.size === 0) return
    const present = new Set(jobs.map((j) => j.id))
    setDeletedIds((prev) => {
      let changed = false
      const next = new Set(prev)
      for (const id of prev) {
        if (present.has(id)) {
          next.delete(id)
          changed = true
        }
      }
      return changed ? next : prev
    })
    // eslint-disable-next-line react-hooks/exhaustive-deps -- `deletedIds` 只用来判断要不要跑，改动它自己触发的那一轮不需要再跑一次
  }, [jobs])

  const confirmAndDelete = useCallback(
    /** 返回是否**真的**删掉了——取消确认框 / 请求失败都是 `false`。调用方（比如详情页
     * 「删掉当前正看着的这条」）要靠这个区分"该不该离开这个页面"，不能假设调用一定生效。 */
    async (job: Job): Promise<boolean> => {
      const label = fmtRemoteCommand(job.command) || job.id
      const ok = await ask({
        title: '删除这条构建记录？',
        // 🔴 那半句承诺只在**真给得出撤销**时才写（见 `undoable` 的文档注释）。
        message: `${label}\n${job.cwd ?? ''}\n\n只影响本机；${
          undoable ? '10 秒内可撤销，' : ''
        }之后仍能在回收站里手动还原。`,
        confirmLabel: '删除',
        tone: 'destructive',
      })
      if (!ok) return false
      setDeletedIds((prev) => new Set(prev).add(job.id))
      const r = await deleteJob(job.id)
      if (!r.ok) {
        // 失败：摘回来，界面上重新出现，并如实报告原因——不能让用户以为删成了。
        setDeletedIds((prev) => {
          const next = new Set(prev)
          next.delete(job.id)
          return next
        })
        toast('删除失败：' + r.error, 'error')
        return false
      }
      refreshJobs()
      if (!undoable) {
        // 给不出撤销的外壳：**只说人真的能走的那条路**。不提那个不存在的按钮，
        // 也不传 `onAction`——传了也没有任何东西会渲染它（那是"静默失效"的形状）。
        toast('已删除，可在回收站里还原', 'info')
        return true
      }
      toast('已删除 · 撤销', 'info', {
        actionLabel: '撤销',
        durationMs: UNDO_WINDOW_MS,
        onAction: () => {
          void restoreJob(job.id).then((rr) => {
            if (rr.ok) {
              setDeletedIds((prev) => {
                const next = new Set(prev)
                next.delete(job.id)
                return next
              })
              refreshJobs()
              toast('已还原')
            } else {
              toast('撤销失败：' + rr.error, 'error')
            }
          })
        },
      })
      return true
    },
    [ask, toast, refreshJobs, undoable],
  )

  return { deletedIds, confirmAndDelete }
}
