/**
 * 日志查看器上的**判据型**小函数：空态文案、尾部截断提示、行数标签、过滤命中与 DOM 下标映射。
 *
 * 全部是纯函数（能被单测直接钉住），理由与 `lib/log-buffer.ts` 一样：这些原来埋在
 * DOM 事件回调里，只能靠探查间接观察，而它们每一条都对应一次真实回归。
 *
 * ⚠️ 这几条**不是**「日志截断」——`lib/viewport.ts` 的 `logTruncationInfo` 管的是
 * 「日志文件本身被截断」与「浏览器只保留最近 5000 行」，本文件的 `logTailOnlyInfo` 管的是
 * **「页面是从尾部 64KB 开始拉的，前面那段根本没请求过」**。三者是三件事，
 * 混成一个信号会让用户以为「文件里就这么多」（`ui-app/README.md` §7 已知问题 1）。
 */

import { fmtBytes } from './format'
import { CONCLUDED_STATUSES } from './status'

/**
 * 首次加载日志时从尾部往回取多少字节（旧页面同值）。
 *
 * 🔴 **这里是唯一的定义处**：`hooks/useJobLog.ts` 的 `initialLogOffset` 从它算，
 * 而 `logTailOnlyInfo` 也用它——两处各写一遍 65536 的话，"提示"和"实际起点"会在
 * 某次改动后悄悄对不上，而那看起来只是提示文案有点不准。
 */
export const LOG_TAIL_BYTES = 65536

/** 首连起始偏移：尾部 `LOG_TAIL_BYTES` 字节。 */
export function initialLogOffset(buildLogBytes: number): number {
  if (!Number.isFinite(buildLogBytes) || buildLogBytes <= 0) return 0
  return Math.max(0, buildLogBytes - LOG_TAIL_BYTES)
}

/**
 * 「页面只加载了尾部」的提示（`ui-app/README.md` §7 已知问题 1）。
 * 日志没超过一个尾部窗口 ⇒ `null`（**不给提示，而不是给个 0 字节的提示**）。
 */
export function logTailOnlyInfo(buildLogBytes: number): string | null {
  const start = initialLogOffset(buildLogBytes)
  if (start <= 0) return null
  return `页面只加载了日志的尾部 ${fmtBytes(buildLogBytes - start)}；前面还有 ${fmtBytes(start)} 没有加载——完整日志见本机 build.log`
}

export interface LogEmptyInput {
  /** 缓冲里已有多少行。 */
  lineCount: number
  /** 当前过滤词（大小写不敏感子串）。 */
  filter: string
  /** 过滤命中的行数（`filter` 为空时忽略）。 */
  matched: number
  /** 当前状态串（`meta.status` / `childState`）。 */
  status: string | null
  /** 详情是否已经拿到——没拿到时日志流还没开始连。 */
  detailLoaded: boolean
}

/**
 * 空态文案。**四种不能混**（13 号「日志功能表」+ 交接文档 §3）：
 * 「加载中」= 还没拉到详情；「过滤无命中」；「这次构建没有产生日志」；「还在排队…」。
 *
 * ⚠️ 最后那句覆盖**所有非终态**（排队/同步中/构建中），不是只覆盖排队：对用户来说
 * 「还没有日志」时的下一步动作是同一个——等，不需要刷新。文案里的"runner 开始跑之后"
 * 对构建中同样成立（日志还没刷出来）。
 */
export function logEmptyText(i: LogEmptyInput): string | null {
  if (!i.detailLoaded) return '加载中…'
  if (i.filter && i.matched === 0) return '没有匹配过滤条件的日志行'
  if (i.lineCount > 0) return null
  if (isTerminalStatus(i.status)) return '这次构建没有产生日志'
  return '还在排队，runner 开始跑之后日志会自动接上——无需刷新'
}

/**
 * 终态判定（「还会不会有日志」）。**不复用** `lib/status.ts` 的 `TERMINAL`：那个集合不含
 * `uncertain`，因为它的用途是"推断这条记录是不是卡住了"；而"还会不会有日志"这个问题里，
 * `uncertain`（runner 失联）显然不会有日志了。理由与 `lib/stages.ts` 的 `STAGE_TERMINAL` 同
 * ——但**值不各列一遍**，三处都从 `status.ts` 的 `CONCLUDED_VALUES` 派生。
 *
 * 导出它是因为调用方有两处要问同一个问题：空态文案（`logEmptyText`）与
 * 「实时接收中…」指示器（`LogPane`）。两处各写一份就会漂移。
 */
export function isTerminalStatus(status: string | null): boolean {
  // 值来自 `status.ts` 的 `CONCLUDED_VALUES`（唯一一份 5 值列表）——不再自己列一遍。
  return status != null && CONCLUDED_STATUSES.has(status)
}

/** 行数标签（`#log-count` 的文本；E2E 断言依赖 `显示 X/Y 行` 这个形状）。 */
export function logCountLabel(shown: number, total: number, filter: string): string {
  return filter ? `显示 ${shown}/${total} 行` : `${total} 行`
}

/** 「跳到底部 · 新增 N 行」胶囊的文案。 */
export function jumpToBottomLabel(newLines: number): string {
  return `跳到底部 · 新增 ${newLines} 行`
}

/**
 * 一行是否命中过滤词。**渲染路径与计数、跳转都必须走它**——三处各写一遍
 * `toLowerCase().includes()` 的话，某天给过滤加上"忽略空白差异"就会只改到一处，
 * 而现象是"计数说有、列表里没有"这种自相矛盾。
 */
export function matchLogLine(raw: string, filter: string): boolean {
  if (!filter) return true
  return (raw || '').toLowerCase().includes(filter.toLowerCase())
}

/**
 * 一行里**所有**命中过滤词的区间 `[start, end)`，供渲染侧做高亮。
 *
 * ## 为什么必须住在 `matchLogLine` 旁边（而不是让渲染侧自己写一份）
 * 上面那条注释点了名：渲染路径与计数、跳转**必须走同一份判断**，否则某天给过滤加上
 * "忽略空白差异"只会改到一处，现象是"计数说有、列表里没有"这种自相矛盾。
 * 高亮需要的是**位置**（`matchLogLine` 只给布尔），所以它是那条纪律的补充而不是例外。
 * ⇒ 大小写口径与 `matchLogLine` **逐字一致**（双方都 `toLowerCase()`），
 *   并有单测把两者绑在一起（见 `log-view.test.ts` 的 "matchRanges 与 matchLogLine 口径一致"）。
 *
 * ## ⚠️ 一个已知边界（如实标注，不假装没有）
 * `toLowerCase()` **可能改变字符串长度**（如 `'İ'` → `'i̇'`，一个字符变两个），
 * 那时在**小写串**上得到的下标**映射不回原串**，高亮位置会错位。
 * 这里用"长度不变才走小写定位，否则退回原串的区分大小写查找"来规避——
 * 退化的只是**高亮位置**（罕见字符下不染色），**判定本身不受影响**（`matchLogLine` 照旧，
 * 所以"行该不该出现"永远是对的）。
 */
export function matchRanges(raw: string, filter: string): Array<[number, number]> {
  if (!filter) return []
  const src = raw || ''
  const needle = filter.toLowerCase()
  if (!needle) return []
  const folded = src.toLowerCase()
  // 长度一致才保证下标可映射回原串（见上面的边界说明）。
  const hay = folded.length === src.length ? folded : src
  const want = folded.length === src.length ? needle : filter

  const out: Array<[number, number]> = []
  let from = 0
  for (;;) {
    const at = hay.indexOf(want, from)
    if (at < 0) break
    out.push([at, at + want.length])
    from = at + want.length
  }
  return out
}

/**
 * 缓冲下标 → 日志盒子里第几个 DOM 行。
 *
 * 过滤开启时两者**不是一一对应**（只有命中的行才在 DOM 里），用它换算。
 * 该行自己没命中过滤词 ⇒ `null`（调用方要给出"当前过滤条件下看不到"的提示，
 * 而不是把用户送到错误的那一行）。
 */
export function domIndexUnderFilter(lines: string[], bufferIndex: number, filter: string): number | null {
  const line = lines[bufferIndex]
  if (line == null) return null
  if (!matchLogLine(line, filter)) return null
  let domIndex = 0
  for (let i = 0; i < bufferIndex; i++) {
    if (matchLogLine(lines[i] || '', filter)) domIndex++
  }
  return domIndex
}
