import { useState } from 'react'
import { Button } from '@/components/ui/button'
import { failureReasonFrom, postRerun } from '@/lib/api'
import type { Confirm } from './Feedback'
import type { Job } from '@/lib/types'
import { useI18n } from '@/i18n-react'
import { getLocale } from '@/i18n'

/** 按钮文案（与旧页面逐字一致）。 */
export const GROUP_BUILD_LABEL = '↻ 上次命令'

/**
 * 🔴 防重守卫是**模块级**的，不是组件 state——与旧页面同款，理由写在案：
 * 自定义 modal 是异步的，确认框展示期间第二次点击会重新进 JS 事件循环；
 * ⚠️ 失败理由**不在这个组件里写死**（2026-09-12 修）：见下面 else 分支的注释——
 * 服务端对同一个状态码给的理由不止一句，写死会**说错**。
 *
 * 标志位若设在 `await` 之后就会双发 POST。**防重靠这个标志位，不靠 `disabled`**
 * （`disabled` 只为视觉禁用态/键盘可达/语义正确）。
 * 复位放 `finally`：取消 modal / 确认 / 网络失败都复位——否则用户取消一次后按钮永久废掉。
 */
let groupBuildInflight = false

/**
 * 「按工作目录发起构建」按钮。
 *
 * 复用 `POST /api/jobs/{id}/rerun` 端点：命令**只从 meta.json 读**、CSRF 双闸照旧——
 * 后端零改动（本机 HTTP 服务若接受任意命令 = 本地 RCE，这条红线不能碰）。
 */
export function GroupBuildButton({ src, cwd, ask, toast, refreshJobs, className, blocked = false, blockReason = null }: {
  src: Job
  cwd: string
  ask: Confirm['ask']
  toast: (t: string, k?: 'info' | 'error') => void
  refreshJobs: () => void
  /**
   * 覆盖按钮的外观。阶段 2F 起它从"目录卡头部的小图标按钮"挪进展开区的按钮行
   * （设计稿要求等宽两格），所以外观不能再写死在这里。
   * ⚠️ 只传**外观**类，别在这里改 `data-gb`（页面级测试与 E2E 都按它取这个按钮）。
   */
  className?: string
  /**
   * 外部禁止（B3 断开 / B4 还没有记录）——**与组件自己的"防重 `disabled`"是两件事**：
   * 那个是"这一次请求还在飞"，这个是"现在整个写操作不可用"（判据在外壳）。
   * 合并成一个的话，请求结束后会把外部禁用一起解开（而在断连状态下那正是错的）。
   */
  blocked?: boolean
  /** 外部禁用的原因（当 title；用户停上去才看得到）。 */
  blockReason?: string | null
}) {
  const { locale, t, raw } = useI18n()
  const [label, setLabel] = useState(GROUP_BUILD_LABEL)
  const [disabled, setDisabled] = useState(false)
  const cmd = (src.command || []).join(' ')

  const start = async () => {
    // 外部禁用（断开 / 还没有记录）：直接不发。**不能只靠 `disabled`**——防重的那个标志位
    // 是模块级的，而 `disabled` 只是视觉（键盘/程序化点击仍可能进来，见文件头注释）。
    if (blocked) return
    if (groupBuildInflight) return
    groupBuildInflight = true
    setDisabled(true)
    try {
      const ok = await ask({
        title: t('发起远程构建'),
        message: locale === 'en-US' ? `Rerun the last command in ${cwd}?\n\n${cmd}\n\nThis starts a real remote build and uses a runner.` : `在 ${cwd} 重跑上次命令？\n\n${cmd}\n\n这会真实发起一次远程构建（占用 runner）。`,
        confirmLabel: t('确认发起'),
      })
      if (!ok) return
      setLabel(t('发起中…'))
      const r = await postRerun(src.id)
      if (r.ok) {
        setLabel(t('已拉起 ✓ 等列表刷新'))
        refreshJobs() // 立即刷一次；新构建几秒内出现在列表顶部
        window.setTimeout(() => setLabel(GROUP_BUILD_LABEL), 4000)
      } else {
        // 🔴 **理由原样来自服务端，不要按状态码写死一句**（2026-09-12 修的真缺陷）。
        // `rerun` 的 409 至少有三句**不同**的可读话：cwd 被删/移走、`meta` 没有可用的 cwd、
        // `meta` 没有可重跑的命令——按状态码写死只能覆盖最后一种，前两种情况下会
        // **给用户一个错的理由**（他照着一个错指引去查，失败后还会怀疑自己：§㉞「说了但说错了比不说糟」）。
        // 这里体面地读一次 body，与共享 reader（`api.readWriteResult`）的做法一致
        //（⚠️ `Response` 的 body **只能读一次**，所以只在这里读，后面不许再读）。
        // ⚠️ 用共享的 `failureReasonFrom`，**不要**自己 `text()`：服务端这几种 409 的体
        // **不是同一种形态**（`CwdMissing` 是 JSON、另两档是纯文本），
        // 只按文本取会把 `{"ok":false,…}` 原样贴给用户（这正是我第一版漏掉的那层）。
        const reason = failureReasonFrom(r.status, await r.text())
        toast(`${t('发起失败')}：${reason}`, 'error')
        setLabel(GROUP_BUILD_LABEL)
      }
    } catch (e) {
      toast(`${t('发起失败（daemon 不可达？）')}：${e}`, 'error')
      setLabel(GROUP_BUILD_LABEL)
    } finally {
      groupBuildInflight = false
      setDisabled(false)
    }
  }

  return (
    <Button
      type="button"
      variant="ghost"
      size="sm"
      data-gb
      disabled={disabled || blocked}
      title={blocked ? (blockReason ? raw(blockReason) : t('现在不能发起构建')) : (locale === 'en-US' ? `Rerun last command: ${cmd}` : `用上次命令重跑：${cmd}`)}
      onClick={start}
      className={`op-mini h-6 gap-1 px-1.5 text-[11px] ${className ?? 'text-muted-foreground'}`}
    >
      {label === GROUP_BUILD_LABEL ? raw(GROUP_BUILD_LABEL) : raw(label)}
    </Button>
  )
}
