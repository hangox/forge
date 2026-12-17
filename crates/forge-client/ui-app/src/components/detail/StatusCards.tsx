import { Square } from 'lucide-react'
import { fmtDuration, fmtTime } from '@/lib/format'
import type { Envelope, JobDetail } from '@/lib/types'
import { statusVisual } from '@/lib/status'
import { Button } from '@/components/ui/button'
import { lastOfKind } from '@/lib/network'
import { failureInfo, jobStatusOf, queueInfo } from './derive'

/**
 * 「下一步：」这五个字**归谁写**：服务端。
 *
 * 🔴 `meta.actionHint` 由 `ide/hints.rs` 按 `error_code` 查表写出，而那张表**自带**
 * 「下一步：」前缀——`hints.rs:74` 有一条断言强制每个提示都以它开头
 * （`assert!(hint.starts_with("下一步："))`）。界面过去无条件再加一次
 * ⇒ 渲染成「下一步：下一步：核对工程 `.forge/config.toml`…」（visual-qa 的 m15）。
 *
 * 这里按**有就不重复、没有才补**归一：两种来源都能显示成设计稿那一行，
 * 而且**不需要动服务端**（它那份前缀是被测试钉住的契约，不是随手加的装饰）。
 */
const NEXT_STEP = '下一步：'
function hintBody(hint: string): string {
  return hint.startsWith(NEXT_STEP) ? hint.slice(NEXT_STEP.length) : hint
}

/**
 * 四张状态卡（同一时刻最多出现一张，按严重程度排序）：
 * **失败诊断 → 疑似中断 → 排队 → 已取消**。
 *
 * 为什么按这个顺序：一张卡占的是日志上方最贵的那块版面，而"为什么失败"永远是用户此刻
 * 最想知道的事；排队信息在失败/中断之后已经没有意义（那次构建已经结束了）。
 *
 * 🔴 **有就显示、没有就整卡不渲染**（13 号 D4 的口径）：`meta.actionHint`（阶段 2B 才有）、
 * 排队 ETA 之外的排队信息、runner 概要（阶段 4 才有）现在都拿不到，
 * 所以这里**不写"下一步：—"这种占位**——占位会让人以为系统知道、只是没显示出来。
 */
export function StatusCards({
  detail,
  envelopes,
  now,
  lastEventAt,
  stale,
  onRerun,
  onJumpError,
  rerunPending,
  writesDisabled,
  writeBlockReason,
  cancelPending,
  cancelUnconfirmed,
  onCancel,
  onAttach,
  toast,
  onOpenDiag,
}: {
  detail: JobDetail | null
  envelopes: Envelope[]
  now: number
  /** 最后一条事件的时刻（调用方用 `lastEventAtMs` 算好，口径与顶部徽标一致）。 */
  lastEventAt: number
  /**
   * 「疑似中断」。🔴 **必须来自 `derive.staleOf()`**（它把**事件流的状态**也算进去）——
   * 直接 `isStale(detail.meta, now)` 会让**已经成功**的构建在页面开着 10 分钟后长出这张卡
   * （`isStale` 的终态豁免读的就是你传进去的那份状态，而 `meta` 是选中那一刻的快照）。
   */
  stale: boolean
  onRerun: () => void
  onJumpError: () => void
  /** M16：重跑请求在飞 ⇒ 失败卡的「重跑」禁用 + 文案「发起中…」。 */
  rerunPending: boolean
  /** B3/B4：断开 / 没有记录 ⇒ 写按钮禁用（只影响按钮）。 */
  writesDisabled: boolean
  /** 禁用原因（进 title）；为 null 时不写 title。 */
  writeBlockReason: string | null
  /**
   * 取消：是否正在等 manager 确认（按钮「取消中…」禁用）。
   * ⚠️ 它**只影响按钮**。"已取消"这件事只有一个来源——服务端在终态里说 `canceled`。
   */
  cancelPending: boolean
  /** 取消：超过 30 秒仍无终态（按钮恢复可点 + 提示可重试）。 */
  cancelUnconfirmed: boolean
  onCancel: () => void
  onAttach: () => void
  /** 打开排障抽屉（预选这条构建）。失败卡上的那个按钮是「上报」的第三个入口。 */
  onOpenDiag: () => void
  toast: (t: string, k?: 'info' | 'error') => void
}) {
  // 🔴 调**出口函数**，不要手抄它的函数体。
  // 这里原本是 `latestJobStatus(envelopes) ?? detail?.meta?.status ?? detail?.meta?.childState`
  // 的**逐字重写**（第 4 份副本）——语义当时恰好一样，所以 531 条测试里没有一条能发现它；
  // 而"改了 3 处、漏了第 4 处"正是这次缺陷的来源（reviewer-web 2026-09-12 指出）。
  const status = jobStatusOf(detail, envelopes)
  const failure = failureInfo(envelopes)
  // 「已取消」卡上的时刻：优先 meta.finishedAt（服务端写终态时落盘的），
  // 缺失时退到 completed 事件的接收时刻。**两个都没有就不显示时刻**（不编一个）。
  const canceledAt = (detail?.meta?.finishedAt as number | null | undefined) ?? (lastOfKind(envelopes, 'completed')?.recvAtMs as number | undefined) ?? null

  if (failure) {
    const hint = typeof detail?.meta?.actionHint === 'string' ? (detail.meta.actionHint as string) : null
    return (
      <div className="rounded-lg border border-err-bd bg-err-bg px-3.5 py-2.5 text-xs" id="card-failed">
        <div className="flex flex-wrap items-center gap-2">
          <b className="whitespace-nowrap text-destructive">✕ 失败在「{failure.stage || '未知阶段'}」</b>
          {failure.code ? (
            <span className="inline-flex h-4.5 items-center rounded-4xl border border-err-bd px-1.5 font-mono text-[11px]">
              {failure.code}
            </span>
          ) : null}
          <span className="inline-flex h-4.5 items-center rounded-4xl border border-err-bd px-1.5 text-[11px]">
            {failure.retryable ? '可重试' : '重跑不会变好'}
          </span>
        </div>
        {failure.message ? (
          <div className="mt-1 font-mono text-[12px] break-all" id="card-failed-msg">
            {failure.message}
          </div>
        ) : null}
        {/* 「下一步 + 三个按钮」**同一行**（设计稿 §详情·失败诊断卡）：提示占满剩余宽度、
            按钮靠右。`flex-1 basis-[240px]` 让窄屏时按钮能整行折下去。
            🔴 `actionHint` 由阶段 2B 写入 meta；**没有就只留空位、不写"下一步：—"**
            ——占位会让人以为系统知道、只是没显示出来。 */}
        <div className="mt-1.5 flex flex-wrap items-center gap-2">
          <span className="flex-1 basis-[240px]">
            {hint ? (
              <>
                <b className="next-step-label">{NEXT_STEP}</b>
                {hintBody(hint)}
              </>
            ) : null}
          </span>
          <Button type="button" variant="outline" size="sm" className="h-6 rounded-sm px-2 text-[11px]" id="card-jump-error" onClick={onJumpError}>
            跳到错误行
          </Button>
          <Button
            type="button"
            variant="outline"
            size="sm"
            className="h-6 rounded-sm px-2 text-[11px]"
            id="card-copy-error"
            onClick={() => {
              const text = [failure.stage && `stage=${failure.stage}`, failure.code && `code=${failure.code}`, failure.message]
                .filter(Boolean)
                .join(' ')
              void navigator.clipboard?.writeText(text)
              toast('已复制错误摘要')
            }}
          >
            复制摘要
          </Button>
          <Button
            type="button"
            size="sm"
            className="h-6 rounded-sm px-2 text-[11px]"
            id="card-rerun"
            disabled={rerunPending || writesDisabled}
            title={writesDisabled ? (writeBlockReason ?? undefined) : undefined}
            onClick={onRerun}
          >
            {rerunPending ? '发起中…' : '重跑'}
          </Button>
          {/* 上报诊断报告（设计稿 §11.1）：**失败是真实触发点**，不该让用户再去找菜单。
              ⚠️ 它**不随 `writesDisabled` 禁用**：上报读的是本机日志、走的是 manager 的
              `/v1/reports`，与"本机 daemon 有没有断"无关（自检同理）。把只读操作跟着写闸一起
              关掉，会让"daemon 断了正需要求救"那一刻反而没有求救入口。 */}
          <Button
            type="button"
            variant="outline"
            size="sm"
            className="h-6 rounded-sm px-2 text-[11px]"
            id="card-report"
            onClick={onOpenDiag}
          >
            上报诊断报告
          </Button>
        </div>
      </div>
    )
  }

  if (stale) {
    // 🔴 文案全部走 `statusVisual`（**唯一出口**），分两个用途、不要混：
    //  - `vis`（带 `stale`）：这张卡**怎么称呼当前局面**。非终态 ⇒「疑似中断」；
    //    而 `uncertain` 是**有结论**的（`STALE_EXEMPT`）⇒ 保持「结果未知」。
    //    ⚠️ 这一格是明知故犯的例外：`uncertain` 仍要**给**这张卡（attach/取消正是这时候
    //    该给的动作，所以 `staleOf` 不动），但**不叫**它「疑似中断」——
    //    否则同一屏上徽标写「结果未知」、卡片标题写「疑似中断」，自相矛盾
    //    （reviewer-web 2026-09-12 裁定的口径分歧）。
    //  - `rawLabel`（不带 `stale`）：**这条构建真实的状态**，正文那句「状态仍是…」用它。
    //    两者分开，正文才不是把标题复述一遍 —— ⚠️ **这句话只在非终态那一支成立**：
    //    `uncertain` 这一支两边都会取到「结果未知」（它的状态**就是**"结果未知"，
    //    没有一个更"底层"的词可显示），标题与正文于是同词。这是接受的：
    //    同词只是啰嗦，**不同词才是自相矛盾**；要修掉"啰嗦"得给这一支另写一句文案，
    //    那是文案/设计侧的事（reviewer-web 2026-09-12：不改也不会误导用户）。
    const vis = statusVisual(status || 'unknown', { stale: true })
    const rawLabel = statusVisual(status || 'unknown').label
    return (
      <div
        // warn token **三件套成对使用**（设计稿 §5.1：这组就是给排队卡与疑似中断的）。
        // 🔴 原先写的是 `border-amber-500/50 bg-amber-50 text-amber-700 dark:…`：Tailwind v4 的
        // amber 是 oklch，与设计稿的 --warn/--warn-bg/--warn-bd 不是同色 ⇒ 同一屏上
        // 「阶段条的中断段」和这张卡会是两个不同的黄。
        className="flex flex-wrap items-center gap-2 rounded-lg border border-warn-bd bg-warn-bg px-3.5 py-2.5 text-xs text-warn"
        id="card-stale"
      >
        <b className="whitespace-nowrap">⚠ {vis.label}</b>
        <span className="flex-1 basis-[200px]">
          {/* ⚠️ 这里**不许**直接拼 `status`（原始协议值）：那会写出「状态仍是「running」」。
              走 `rawLabel`（`statusVisual().label`）。 */}
          最后事件 {fmtDuration(Math.max(0, now - lastEventAt))} 前，状态仍是「{rawLabel}」· forge 进程可能被 kill（kill 连 error 事件都发不出）
        </span>
        {/* 两个出口都留着：attach 是"我猜它还在跑"，取消是"我确认它没救了"。
            用户比界面更知道那次构建到底怎么了。 */}
        <Button
          type="button"
          variant="outline"
          size="sm"
          id="card-attach"
          className="h-6 border-warn-bd bg-background px-2 text-[11px]"
          disabled={writesDisabled}
          title={writesDisabled ? (writeBlockReason ?? undefined) : undefined}
          onClick={onAttach}
        >
          forge attach 重新接上
        </Button>
        <CancelButton
          pending={cancelPending}
          unconfirmed={cancelUnconfirmed}
          disabled={writesDisabled}
          disabledReason={writeBlockReason}
          onCancel={onCancel}
        />
      </div>
    )
  }

  const queued = status === 'queued' || status === 'ready' || status === 'assigned' || status === 'waiting' || status === 'leased'
  if (queued) {
    const q = queueInfo(envelopes)
    return (
      <div
        className="flex flex-wrap items-center gap-x-4 gap-y-2 rounded-lg border border-warn-bd bg-warn-bg px-3.5 py-2.5 text-xs text-warn"
        id="card-queued"
      >
        {q?.position != null ? <b className="text-base whitespace-nowrap text-foreground">第 {q.position} 位</b> : null}
        {q?.etaMs != null ? <span className="flex-1 basis-[200px]">预计 {fmtDuration(q.etaMs)} 后开始</span> : null}
        <CancelButton
          pending={cancelPending}
          unconfirmed={cancelUnconfirmed}
          disabled={writesDisabled}
          disabledReason={writeBlockReason}
          onCancel={onCancel}
          label="不等了，取消"
        />
        {/* 排在前面的是哪些构建、有几台机器：manager 没有提供 ⇒ 不显示这一行（不写"另有 0 个"）。 */}
      </div>
    )
  }

  if (status === 'canceled') {
    // 设计稿：「已取消 · 由本机在 hh:mm 发起 · manager 已确认，产物已丢弃」。
    // 🔴 **本地没有任何地方记录"是谁发起的取消"**（取消是 CLI/ui server 的 POST，
    // history 里只有结果）⇒ 不写"由本机发起"这句，只给**我们确实有的那个时刻**：
    // `meta.finishedAt`（= 它变成终态的时刻，缺失时退到 completed 事件的时刻）。
    return (
      <div className="rounded-lg border border-border bg-card px-3.5 py-2.5 text-xs text-muted-foreground" id="card-canceled">
        已取消 · {canceledAt ? `${fmtTime(canceledAt)} ` : ''}manager 已确认，产物已丢弃
      </div>
    )
  }

  return null
}

/**
 * 「取消」按钮。三个状态：可点 / 「取消中…」禁用 / 超时未确认（**恢复可点**）。
 *
 * ⚠️ **导出**给 `DetailHeader` 共用（阶段 3 收尾时加的头部入口）：同一个动作不要有两份实现，
 * 否则"超时恢复"那条规则迟早只在一处生效。`id` 必须能传——同一屏可能同时出现卡片里那个
 * 和头部那个，两个同 id 的元素会让 `querySelector` 拿到不确定的那一个。
 *
 * 🔴 第三个状态不能省：请求发出去了、manager 一直没回，按钮如果永远停在「取消中…」，
 * 用户只能干等——而"还在处理"与"石沉大海"在界面上必须能区分，否则他只能反复点或刷新页面。
 * 超时不是失败：`isUnconfirmed` 只是把**按钮**放开，**状态一个字都不改**。
 */
export function CancelButton({
  pending,
  unconfirmed,
  onCancel,
  label = '向 manager 取消',
  id = 'card-cancel',
  surface = 'card',
  disabled = false,
  disabledReason = null,
}: {
  pending: boolean
  unconfirmed: boolean
  onCancel: () => void
  /** B3/B4：断开 / 没有记录 ⇒ 再禁一层（与 `pending` 是两回事，只是同一颗按钮）。 */
  disabled?: boolean
  /** 禁用的原因（进 title）；为 null 时不给 title。 */
  disabledReason?: string | null
  label?: string
  /** DOM id（卡片与头部各一个，**不能相同**）。 */
  id?: string
  /**
   * 长在哪个表面上 —— 设计稿给这两种的规格**不同**，所以必须分开，不能共用一个样式：
   * - `card`（排队卡 / 疑似中断卡里的）：h24、圆角 6、**warn 描边 + 白底**、11px/400；
   * - `header`（详情头右侧）：h28、圆角 8、**destructive 10% 底 + destructive 字**、
   *   12.8px/500 + 方块图标。
   * 三个状态（可点 / 取消中… / 超时恢复）**只有这一份实现**——超时那条规则只在一处生效。
   */
  surface?: 'card' | 'header'
}) {
  const skin =
    surface === 'header'
      ? 'h-7 gap-1.5 rounded-md border-transparent bg-destructive/10 px-2.5 text-[12.8px] font-medium text-destructive hover:bg-destructive/15'
      : 'h-6 rounded-sm border-warn-bd bg-background px-2 text-[11px] text-foreground'
  return (
    <Button
      type="button"
      variant="outline"
      size="sm"
      id={id}
      disabled={pending || disabled}
      title={
        // 断开 / 没有记录时的原因**优先**：那时候"取消这次构建"这种提示是误导。
        disabled && disabledReason
          ? disabledReason
          : pending
            ? '已发给 manager，等它确认（收到终态才会变「已取消」）'
            : unconfirmed
              ? 'manager 还没确认，可以再试一次'
              : '取消这次构建'
      }
      className={skin}
      onClick={onCancel}
    >
      {surface === 'header' ? <Square className="size-3.5" /> : null}
      {pending ? '取消中…' : label}
    </Button>
  )
}
