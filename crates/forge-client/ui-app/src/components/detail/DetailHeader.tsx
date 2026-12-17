import { useState } from 'react'
import { Copy, Link2, RefreshCw, Trash2, LifeBuoy } from 'lucide-react'
import { fmtForgeCommand, fmtTime } from '@/lib/format'
import { networkPathSummary } from '@/lib/network'
import { lastOfKind } from '@/lib/network'
import { statusVisual, TERMINAL } from '@/lib/status'
import type { Envelope, JobDetail } from '@/lib/types'
import { Button } from '@/components/ui/button'
import { DropdownMenuItem } from '@/components/ui/dropdown-menu'
import { HistoryMenuTrigger } from '@/components/HistoryMenuTrigger'
import { useCopy } from '@/components/useCopy'
import { CancelButton } from './StatusCards'
import { CONCLUDED_STATUSES } from '@/lib/status'
import { jobStatusOf, runnerLine } from './derive'
import { useI18n } from '@/i18n-react'

/** 命令折叠阈值（设计稿 §6：超过 90 字符出现「展开 / 收起」）。 */
export const CMD_EXPAND_THRESHOLD = 90

/**
 * 详情头部：徽标 · exit · jobId · 复制链接 / 命令 / cwd · 项目 · runner · 网络 · 开始时间。
 *
 * 三处容易做错的地方，都在下面标了：
 * ① **命令默认两行、超 90 字符才给「展开」**——永远给"展开"会让两行的短命令也顶着一个
 *    没用的按钮；永远不给则长命令看不全。阈值是设计稿给的，不是拍的。
 * ② **cwd 单行省略但保留尾部**（`direction:rtl; text-align:left`）——路径的**尾部**才是
 *    人眼用来区分的部分（`…/feature-a` vs `…/feature-b`），从头省略等于什么都没说。
 * ③ **`exit` 只在有值时显示**：没有 exitCode 的（跑着的、提交阶段失败的）不显示"exit —"。
 */
export function DetailHeader({
  selected,
  detail,
  envelopes,
  live,
  stale,
  pending,
  onRerun,
  onCustomRerun,
  rerunPending,
  writesDisabled,
  writeBlockReason,
  cancelPending,
  cancelUnconfirmed,
  onCancel,
  toast,
  onDeleteJob,
  onOpenDiag,
}: {
  selected: string
  detail: JobDetail | null
  envelopes: Envelope[]
  live: boolean
  /** 疑似中断（大于 10 分钟没新事件且还没结论）——由 `JobDetail` 用 `lib/status.ts` 判定后传入。 */
  stale: boolean
  /** 提交阶段就失败、永远不会 promote 成正式 job 的记录（`meta.pending`）。 */
  pending: boolean
  onRerun: () => void
  /** 「改命令重跑」：打开发起构建对话框并预填当前目录（设计稿头部第三个按钮）。 */
  onCustomRerun: () => void
  /** M16：重跑请求在飞 ⇒ 「重跑」按钮禁用 + 文案「发起中…」（图标旋转）。 */
  rerunPending: boolean
  /** B3/B4：断开 / 没有记录 ⇒ 写按钮禁用（只影响按钮，不改任何状态）。 */
  writesDisabled: boolean
  /** 禁用原因（进 title）；为 null 时不写 title。 */
  writeBlockReason: string | null
  /** 取消：是否正在等 manager 确认（按钮「取消中…」禁用）。**只影响按钮**。 */
  cancelPending: boolean
  /** 取消：超过 30 秒仍无终态（按钮恢复可点、可重试）。 */
  cancelUnconfirmed: boolean
  onCancel: () => void
  toast: (t: string, k?: 'info' | 'error') => void
  /** 「删除这条记录…」（「管理构建历史」MVP v1）。 */
  onDeleteJob: () => void
  /** 打开排障抽屉（预选这条构建）。 */
  onOpenDiag: () => void
}) {
  const { t } = useI18n()
  const [cmdExpanded, setCmdExpanded] = useState(false)
  const { flash, copy } = useCopy()
  const m = detail?.meta
  // `command` 存的是**远端命令**（如 `["./gradlew", ":app:assembleDebug"]`），重跑时会补 `run`。
  // 这里照着显示同一个形状；已经以 `forge` 开头的（阶段 0 的 forgeArgv 落地后）原样显示，避免拼成 `forge run forge`。
  const argv = Array.isArray(m?.command) ? (m?.command as string[]) : []
  // 前缀规则收在 `fmtForgeCommand` 里（侧栏/总览表也用它，三处不再各写一遍——
  // 之前侧栏那两份多切了一个词，正是"同一件事写三遍"的代价）。
  const cmdText = fmtForgeCommand(argv) || selected
  const cmdLong = cmdText.length > CMD_EXPAND_THRESHOLD || cmdText.includes('\n')

  const completed = lastOfKind(envelopes, 'completed')
  const exitCode = m?.exitCode ?? (completed ? (completed.exitCode as number) : null)
  // 🔴 与 `JobDetail` 同一条口径：**事件流优先于 meta**。`meta.status` 是选中那一刻的快照
  // （`useJobDetail` 没有轮询）⇒ 只看它的话终态到了徽标也不变，
  // 用户取消完会一直看到「排队中」，像"manager 还没确认"。
  const rawStatus = jobStatusOf(detail, envelopes)
  // 状态点与徽标文案的**唯一来源**（同一次调用出，两个消费者不会再分叉）。
  // 🔴 `dotClass` 已经含基类 `status` 与动画，**不要再手拼 `status` 前缀或手加
  // `animate-pulse`**——手拼就会有两份真相源，而它们不一致时只是颜色/动画不对，不报错。
  // （真实事故：阶段 2F 删掉 v1 的 `.st-*` 语义类后，这里的手拼类名静默失去配色，
  //   那个 8px 的点变成透明的，界面只是"少了个点"。）
  const vis = statusVisual(rawStatus || 'unknown', { stale, pending })
  const net = lastOfKind(envelopes, 'network_path_reported')
  const runner = runnerLine(m?.runnerName)

  return (
    <div className="shrink-0 border-b border-border bg-background px-5 py-3">
      <div className="flex flex-wrap items-start gap-3">
        <div className="min-w-0 flex-1 basis-[360px]">
          <div className="flex flex-wrap items-center gap-2">
            <span
              // 配色走 `statusVisual().badgeClass`（**唯一出口**，与侧栏/总览同源）。
              // 🔴 这里原先自己写了一套 `live ? primary/10 + primary/40 描边 : bg-muted`：
              // 于是同一屏上「成功」的徽标是灰底黑字+灰描边（设计是 ok 14% 底 + ok 字、无描边），
              // 而侧栏同一个状态是对的——**同一件事实两处各画一遍**，这不一致不会报任何错。
              // 尺寸/圆角仍由这里给：徽标高 20px、全圆角（设计稿 §5）。
              className={`inline-flex h-5 items-center gap-1.5 rounded-4xl border px-2 text-xs font-medium whitespace-nowrap ${vis.badgeClass}`}
              id="detail-state"
            >
              {/* 状态点与文案**同一次调用**出（见上面 `vis` 的注释）：
                  `stale` / `pending` 两个 flag 由 `JobDetail` 传入（那里已经算过一遍）。
                  ⚠️ `size-1.5!` 的 `!` 不是随手加的：`dotClass` 自带基类 `status`（`size-2`），
                  而两个同属性工具类谁赢取决于 Tailwind 的输出顺序（按值排序，`size-1.5` 在前）
                  ⇒ **不加 `!` 会被静默压回 8px**。设计稿的头部徽标里那个点是 6px（侧栏列表行是 8px），
                  所以这是"按表面分尺寸"，不是同一处的大小写错。 */}
              <span className={`${vis.dotClass} size-1.5!`} data-status={rawStatus || 'unknown'} />
              {vis.label}
            </span>
            {exitCode != null ? (
              <span className="inline-flex h-5 items-center rounded-4xl border border-border px-2 font-mono text-xs" id="detail-exit">
                exit {String(exitCode)}
              </span>
            ) : null}
            <span className="font-mono text-[11px] text-muted-foreground" id="detail-id">
              {selected}
            </span>
            <Button
              type="button"
              variant="ghost"
              size="sm"
              id="detail-copy-link"
              className="h-6 gap-1 px-1.5 text-[11px] text-muted-foreground"
              title={t('复制此页链接')}
              onClick={() =>
                copy(
                  window.location.href,
                  { flash: t('已复制链接'), ok: t('已复制此页链接'), fail: t('复制失败，请检查浏览器权限') },
                  toast,
                )
              }
            >
              <Link2 className="size-3" />
              {flash ?? t('链接')}
            </Button>
          </div>

          <div className="mt-2 flex items-start gap-2">
            <div
              className={`min-w-0 flex-1 font-mono text-[13px] leading-5 break-words ${cmdExpanded ? '' : 'line-clamp-2'}`}
              id="detail-cmd"
              title={cmdText}
            >
              <span className="text-muted-foreground">$ </span>
              {cmdText}
            </div>
            <Button
              type="button"
              variant="ghost"
              size="sm"
              id="detail-copy-cmd"
              className="h-5 shrink-0 px-1 text-[11px] text-muted-foreground"
              title={t('复制完整命令')}
              onClick={() => copy(argv.length ? argv.join(' ') : cmdText, { flash: t('已复制'), ok: t('已复制命令'), fail: t('复制失败') }, toast)}
            >
              {flash ?? t('复制')}
            </Button>
            {cmdLong ? (
              <Button
                type="button"
                variant="ghost"
                size="sm"
                id="detail-cmd-toggle"
                className="h-5 shrink-0 px-1 text-[11px] text-muted-foreground"
                onClick={() => setCmdExpanded((v) => !v)}
              >
                {cmdExpanded ? t('收起') : t('展开')}
              </Button>
            ) : null}
          </div>

          <div className="mt-1.5 flex flex-wrap items-center gap-x-3.5 gap-y-1 text-xs text-muted-foreground">
            {m?.cwd ? (
              <span
                className="max-w-full truncate font-mono text-[11px]"
                // 保留尾部：路径末端才是人用来区分的那一段（见组件头注释 ②）。
                style={{ direction: 'rtl', textAlign: 'left' }}
                title={String(m.cwd)}
                id="detail-cwd"
              >
                {String(m.cwd)}
              </span>
            ) : null}
            {m?.project ? (
              <span className="max-w-[260px] truncate" title={String(m.project)}>
                {String(m.project)}
              </span>
            ) : null}
            {runner ? <span id="detail-runner">{runner}</span> : null}
            {net ? <span id="detail-net">{networkPathSummary(net)}</span> : null}
            {m?.startedAt ? <span id="detail-started">{fmtTime(Number(m.startedAt))}</span> : null}
          </div>
        </div>

        <div className="flex shrink-0 flex-wrap gap-1.5">
          {/* 顺序照设计稿：取消构建（进行中时）/ 重跑 / 改命令重跑。
              三个都是 h28、圆角 8、12.8px/500（设计稿 §6 的按钮规格）。 */}
          {rawStatus && CONCLUDED_STATUSES.has(rawStatus) ? null : (
            <CancelButton
              id="detail-cancel"
              surface="header"
              label={t('取消构建')}
              pending={cancelPending}
              unconfirmed={cancelUnconfirmed}
              disabled={writesDisabled}
              disabledReason={writeBlockReason}
              onCancel={onCancel}
            />
          )}
          <Button
            type="button"
            variant="outline"
            size="sm"
            id="rerun-btn"
            className="h-7 gap-1.5 rounded-md px-2.5 text-[12.8px] font-medium"
            disabled={rerunPending || writesDisabled}
            title={writesDisabled ? (writeBlockReason ?? undefined) : undefined}
            onClick={onRerun}
          >
            {/* M16：请求在飞时图标旋转 + 文案「发起中…」（设计稿）。 */}
            <RefreshCw className={`size-3.5${rerunPending ? ' animate-spin' : ''}`} />
            {rerunPending ? t('发起中…') : t('重跑')}
          </Button>
          {/* 「改命令重跑」：同一个对话框，只是预填当前目录与命令（设计稿第三个按钮）。 */}
          <Button
            type="button"
            variant="outline"
            size="sm"
            id="detail-custom-rerun"
            className="h-7 gap-1.5 rounded-md px-2.5 text-[12.8px] font-medium"
            disabled={writesDisabled}
            title={writesDisabled ? (writeBlockReason ?? undefined) : undefined}
            onClick={onCustomRerun}
          >
            {t('改命令重跑')}
          </Button>
          <HistoryMenuTrigger label="更多操作">
            <DropdownMenuItem
              onSelect={() =>
                void copy(selected, { flash: '已复制', ok: '已复制 jobId', fail: '复制失败' }, toast)
              }
            >
              <Copy /> 复制 jobId
            </DropdownMenuItem>
            {/* 上报诊断报告（设计稿 §11.1）：与「复制 jobId」「打开记录目录」同一组动作——
                用户看到某条构建不对时，第一反应是找这条记录自己的菜单。 */}
            <DropdownMenuItem id="detail-report" onSelect={onOpenDiag}>
              <LifeBuoy /> {t('上报诊断报告')}
            </DropdownMenuItem>
            <DropdownMenuItem
              variant="destructive"
              disabled={!rawStatus || !TERMINAL.has(rawStatus)}
              title={rawStatus && TERMINAL.has(rawStatus) ? undefined : '还在进行中，先取消再删'}
              onSelect={onDeleteJob}
            >
              <Trash2 /> 删除这条记录…
            </DropdownMenuItem>
          </HistoryMenuTrigger>
        </div>
      </div>
    </div>
  )
}
