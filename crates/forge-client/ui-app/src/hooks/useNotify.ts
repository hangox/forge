import { useCallback, useEffect, useRef, useState } from 'react'
import { fmtDuration, fmtRemoteCommand } from '@/lib/format'
import { CONCLUDED_STATUSES, statusOf } from '@/lib/status'
import type { Job } from '@/lib/types'

/**
 * 完成通知：构建到终态时发一条浏览器通知。
 *
 * 三条口径（13 号阶段 3）：
 * ① **首次打开开关时请求权限**；被拒 ⇒ 开关**回弹**并 toast
 *    （不能把它留在"开"上——那看起来开了，但永远不会响）。
 * ② 只在**页面不可见**（`document.hidden`）时发：用户正看着页面时，列表和徽标比他手机上的
 *    通知更快也更准。
 * ③ 点击通知 `focus()` 回该 job 的深链。
 *
 * 🔴 **只对"这次会话里新变成终态"的 job 发**：不记账的话，打开页面那一刻列表里的历史
 * 终态构建会**一次性全炸出来**，而几十条通知看起来跟"通知功能正常工作"一模一样。
 */

const STORAGE_KEY = 'forge.ui.notify'

function readEnabled(): boolean {
  try {
    return window.localStorage.getItem(STORAGE_KEY) === '1'
  } catch {
    // 存储不可用（隐私模式）⇒ 不记忆；开关仍可在本次会话里用
    return false
  }
}

function writeEnabled(on: boolean): void {
  try {
    window.localStorage.setItem(STORAGE_KEY, on ? '1' : '0')
  } catch {
    /* 降级为"不记忆" */
  }
}

/** 浏览器是否支持通知（jsdom 里没有 `Notification`）。 */
function supported(): boolean {
  return typeof window !== 'undefined' && 'Notification' in window
}

export interface Notify {
  enabled: boolean
  /** 切换开关。打开时请求权限；**被拒时保持关闭**并 toast。 */
  toggle: () => Promise<void>
}

export function useNotify({
  jobs,
  loaded,
  onOpenJob,
  toast,
}: {
  /** 只用来发现"新变成终态"的 job（通常是 `/api/jobs` 的投影）。 */
  jobs: Job[]
  /**
   * 列表**是否已经拉到过**（`useJobs().loaded`，= 首次查询成功）。
   *
   * 🔴 **不能用 `jobs.length === 0` 代替它**：查询返回前 `jobs` 就是 `[]`，拿它当"列表是空的"
   * 会把 `seenRef` 初始化成**空集**——等真实数据到达时，列表里那几十条**历史终态**全被当成
   * "这次会话里新变成终态"，一开页面就炸出几十条通知（qa 2026-09-12 界面级验收实测：29 条）。
   * 而那个形态**看起来跟"通知功能正常工作"一模一样**，所以它必须靠一个显式的"加载完了没有"来区分。
   */
  loaded: boolean
  onOpenJob: (id: string) => void
  toast: (t: string, k?: 'info' | 'error') => void
}): Notify {
  const [enabled, setEnabled] = useState(readEnabled)
  // 已见过的 job id。**第一次拿到列表时把当时的终态全部记为已见**——
  // 否则打开页面就会把历史终态构建全推一遍。
  const seenRef = useRef<Set<string> | null>(null)

  useEffect(() => {
    // 🔴 还没加载完 ⇒ **什么都不做**（既不发、也不记账）：此处的 `jobs` 是 `[]`，
    // 记一次就等于把"还不知道有什么"当成了"什么都没有"（见 `loaded` 的注释）。
    if (!loaded) return
    if (!seenRef.current) {
      seenRef.current = new Set(jobs.filter((j) => CONCLUDED_STATUSES.has(statusOf(j))).map((j) => j.id))
      return
    }
    for (const j of jobs) {
      if (!CONCLUDED_STATUSES.has(statusOf(j))) continue
      const first = !seenRef.current.has(j.id)
      seenRef.current.add(j.id)
      // ⚠️ 页面可见时**也记账**：否则切到后台那一刻会把"可见期间已经跑完的"
      // 一次性补发——用户会收到一批他刚亲眼看着完成的构建。
      if (first && enabled && supported() && document.hidden) fire(j, onOpenJob)
    }
  }, [jobs, loaded, enabled, onOpenJob])

  const toggle = useCallback(async () => {
    if (enabled) {
      writeEnabled(false)
      setEnabled(false)
      return
    }
    if (!supported()) {
      toast('这个浏览器不支持通知', 'error')
      return
    }
    let perm: NotificationPermission = Notification.permission
    if (perm === 'default') {
      try {
        perm = await Notification.requestPermission()
      } catch {
        perm = 'denied'
      }
    }
    if (perm !== 'granted') {
      // 回弹：**保持关闭**。
      toast('通知权限被拒绝，开关已回到关闭', 'error')
      return
    }
    writeEnabled(true)
    setEnabled(true)
  }, [enabled, toast])

  return { enabled, toggle }
}

/** 发一条通知，点击时 focus 回该 job。 */
function fire(j: Job, onOpenJob: (id: string) => void): void {
  const ok = statusOf(j) === 'succeeded'
  const folder = (j.cwd || '').replace(/\/+$/, '').split('/').pop() || j.cwd || '构建'
  const elapsed = j.finishedAt && j.startedAt ? fmtDuration(j.finishedAt - j.startedAt) : null
  const body = [fmtRemoteCommand(j.command), elapsed].filter(Boolean).join(' · ')
  try {
    const n = new Notification(`${ok ? '构建成功' : '构建失败'} · ${folder}`, { body, tag: j.id })
    n.onclick = () => {
      window.focus()
      onOpenJob(j.id)
      n.close()
    }
  } catch {
    /* 通知构造失败（权限在窗口期内被撤销等）：不影响页面 */
  }
}
