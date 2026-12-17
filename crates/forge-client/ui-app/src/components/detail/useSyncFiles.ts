import { useEffect, useRef, useState } from 'react'
import { fetchSyncFiles } from '@/lib/api'
import type { SyncFilesManifest } from '@/lib/types'

/**
 * 「同步文件」卡的数据源：`GET /api/jobs/{id}/sync-files`。
 *
 * 五个状态，每个都要能被界面上区分（**不能都退化成"什么都没有"**）：
 * - `loading`：正在拉；
 * - `absent`：服务端说 **404** = 这次构建压根没有清单（提交阶段就失败的、或老记录）
 *   ——与"清单是空的"不同，文案也不一样；
 * - `ready`：拿到了（`manifest.entries` 可能是空数组，那是"真的一个文件都没同步"）；
 * - `error`：真的出错（非 404）；
 * - `idle`：还没开始（jobId 为空）。
 *
 * 🔴 **世代守卫**：切换 job 时旧请求可能晚到。没有它的话，A 的清单会覆盖到 B 的卡上，
 * 而"B 的清单长这样"看起来完全正常（`useDiag` 的同类注释记了这一族事故）。
 */
export type SyncFilesState = 'idle' | 'loading' | 'ready' | 'absent' | 'error'

export interface SyncFilesResult {
  state: SyncFilesState
  manifest: SyncFilesManifest | null
}

export function useSyncFiles(jobId: string | null): SyncFilesResult {
  const [state, setState] = useState<SyncFilesState>('idle')
  const [manifest, setManifest] = useState<SyncFilesManifest | null>(null)
  const genRef = useRef(0)

  useEffect(() => {
    genRef.current += 1
    const gen = genRef.current
    if (!jobId) {
      setState('idle')
      setManifest(null)
      return
    }
    setState('loading')
    setManifest(null)
    fetchSyncFiles(jobId)
      .then((m) => {
        if (gen !== genRef.current) return
        setManifest(m)
        setState(m ? 'ready' : 'absent')
      })
      .catch(() => {
        if (gen !== genRef.current) return
        setState('error')
      })
  }, [jobId])

  return { state, manifest }
}
