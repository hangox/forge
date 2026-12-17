import { fmtAgo, fmtTime } from './format'
import { getLocale } from '@/i18n'

/**
 * 连接状态相关的**文案与共享常量**（设计稿原文，逐字）。
 *
 * 🔴 收在这里的理由：同一句话有多个消费者，各写一遍就会漂移——而"断连时按钮禁用"这件事
 * 有 7 个按钮 + 2 个对话框要说话，其中任何一处说错都不会报错（§㉞：说了但说错，比不说更糟）。
 * 设计稿把它们写成了固定文案，所以这里就是那份文案的唯一副本。
 */

/** 「forge ui」按钮复制的**命令原文**（设计稿：复制 `forge ui`，不是 `forge ui --open`）。 */
export const FORGE_UI_CMD = 'forge ui'

/** 断连期间所有写按钮的 `title`（设计稿原文）。 */
export const OFFLINE_WRITE_TITLE = '本机 forge 未连接，暂时不可用'

/** 断连期间从别处触发了发起构建时的 toast（设计稿原文）。 */
export const OFFLINE_SUBMIT_TOAST = '本机 forge 未连接，暂时不能发起'

/** 没有已知工作目录时「发起构建」的 `title`（设计稿原文）。 */
export const NO_CWD_WRITE_TITLE = '还没有已知的工作目录'

/** 重新连上之后的 toast（设计稿原文）。 */
export const RECONNECTED_TOAST = '已重新连上本机 forge，列表已同步'

/**
 * 页头那枚**连接状态徽标**的四种文案（设计稿原文，逐字）。
 *
 * 收成纯函数是为了**可断言**：这四种状态各自对应一种真实情形，而它们很容易写反——
 * 比如把"空库"说成"最后一条事件 —"、或在断连时仍然显示"SSE 已连接"。
 * 那种错在界面上完全看不出来（两种都是一行灰字）。
 */
export interface ConnBadgeInput {
  /** 与本机 daemon 失联（`useConnection`）。 */
  offline: boolean
  /** 列表已就绪且一条记录都没有。 */
  empty: boolean
  /** 进行中的构建数（`countActive().running + queued`）。 */
  active: number
  /** 最后一条事件的时刻（0 = 还没有过）。 */
  lastEventAtMs: number
  /** 当前时刻（毫秒）。 */
  nowMs: number
}

export interface ConnBadge {
  label: string
  /** 那个 6px 圆点的 class（颜色 + 是否脉冲）。 */
  dotClass: string
}

export function connBadge(i: ConnBadgeInput): ConnBadge {
  const en = getLocale() === 'en-US'
  // ⚠️ 断连**优先**：那时"最后一条事件 X 分钟前"是对的但没用——用户要知道的是"现在连不上"。
  if (i.offline) {
    return { label: en ? `Offline · data through ${fmtTime(i.lastEventAtMs || null)}` : `离线 · 数据截至 ${fmtTime(i.lastEventAtMs || null)}`, dotClass: 'bg-warn' }
  }
  if (i.empty) return { label: en ? 'SSE connected · waiting for the first record' : 'SSE 已连接 · 等待第一条记录', dotClass: 'bg-muted-foreground' }
  if (i.active > 0) return { label: en ? 'SSE connected · last event just now' : 'SSE 已连接 · 最后事件 刚刚', dotClass: 'bg-ok animate-pulse' }
  // 有记录、但这条老记录的 meta 里没有时刻（旧数据）⇒ **说「未知」，不要编一个时间**。
  // （没有这一支的话 `nowMs - 0` 会算出「55 年 8 个月前」，看起来像个真读数。）
  if (!i.lastEventAtMs) return { label: en ? 'Last event —' : '最后一条事件 —', dotClass: 'bg-muted-foreground' }
  const sec = Math.max(0, Math.round((i.nowMs - i.lastEventAtMs) / 1000))
  return { label: en ? `Last event ${fmtAgo(sec)}` : `最后一条事件 ${fmtAgo(sec)}`, dotClass: 'bg-muted-foreground' }
}
