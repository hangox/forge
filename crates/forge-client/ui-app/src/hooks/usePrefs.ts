import { useCallback, useEffect, useState } from 'react'
import { fetchPrefs, putPrefs, type Prefs } from '@/lib/api'

const EMPTY_PREFS: Prefs = { hiddenProjects: [], hiddenCwds: [] }

/**
 * 隐藏偏好（「管理构建历史」MVP v1）：`GET/PUT /api/prefs` 的前端状态。
 *
 * **乐观更新 + 失败回滚**：点击隐藏/恢复立即在本地生效（界面不等网络往返），`PUT` 失败时
 * 重新拉一次服务端真值覆盖回去——不在这里手写"撤销刚才那个改动"的逻辑，直接信服务端。
 *
 * 本轮没有做 SSE `prefs_changed` 推送（多标签页不会互相同步），这是刻意的范围收窄，
 * 不是遗漏——见 `history_manage` 模块头「本轮范围」。
 */
export interface PrefsApi {
  prefs: Prefs
  /** 首次拉取是否已完成——挂载那一帧 `prefs` 还是空对象，用它区分"真的没隐藏"与"还没读到"。 */
  loaded: boolean
  hideProject: (project: string) => void
  unhideProject: (project: string) => void
  hideCwd: (cwd: string) => void
  unhideCwd: (cwd: string) => void
}

export function usePrefs(): PrefsApi {
  const [prefs, setPrefs] = useState<Prefs>(EMPTY_PREFS)
  const [loaded, setLoaded] = useState(false)

  const reload = useCallback(() => {
    fetchPrefs()
      .then((p) => setPrefs(p))
      .catch(() => setPrefs(EMPTY_PREFS))
      .finally(() => setLoaded(true))
  }, [])

  useEffect(() => {
    reload()
  }, [reload])

  const save = useCallback(
    (next: Prefs) => {
      setPrefs(next)
      putPrefs(next)
        .then((r) => {
          if (!r.ok) reload() // 写失败：回滚成服务端真值，不留一个"界面说隐藏了、其实没生效"的假象。
        })
        .catch(() => reload())
    },
    [reload],
  )

  const hideProject = useCallback(
    (project: string) => save({ ...prefs, hiddenProjects: [...new Set([...prefs.hiddenProjects, project])] }),
    [prefs, save],
  )
  const unhideProject = useCallback(
    (project: string) => save({ ...prefs, hiddenProjects: prefs.hiddenProjects.filter((p) => p !== project) }),
    [prefs, save],
  )
  const hideCwd = useCallback(
    (cwd: string) => save({ ...prefs, hiddenCwds: [...new Set([...prefs.hiddenCwds, cwd])] }),
    [prefs, save],
  )
  const unhideCwd = useCallback(
    (cwd: string) => save({ ...prefs, hiddenCwds: prefs.hiddenCwds.filter((c) => c !== cwd) }),
    [prefs, save],
  )

  return { prefs, loaded, hideProject, unhideProject, hideCwd, unhideCwd }
}
