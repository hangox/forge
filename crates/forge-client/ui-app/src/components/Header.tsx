import { Bell, Hammer, LayoutGrid, Play } from 'lucide-react'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Switch } from '@/components/ui/switch'
import { connBadge } from '@/lib/connection'
import { useI18n } from '@/i18n-react'

/**
 * 页头：品牌、CLI 版本、总览入口、发起构建（本阶段禁用）、完成通知（本阶段禁用）、
 * 连接状态徽标。
 *
 * 🔴 「最后一条事件」的取值口径（旧页面注释原文，踩过坑）：取**信封 `recvAtMs`** 与
 * **侧栏 jobs 里这条的 `lastEventAt`** 的较大者。⚠️ 不能用 `detail.lastEventAt`——
 * 那是选中时的一次性快照，「疯狂刷日志但无状态事件」时两个值都是旧的 ⇒ 误报卡住。
 * jobs 数组每 3 秒轮询刷新，所以时间是新鲜的。
 *
 * ⚠️ 本阶段（阶段 1）的两处**故意禁用**：「发起构建」「完成通知」的真实接线在阶段 3。
 * 现在渲染成禁用态而不是不渲染：
 * - 不渲染 ⇒ 用户不知道这功能存在，阶段 3 上线时像凭空多出来一块；
 * - 渲染成可点 ⇒ 点了什么都不发生（静默失效）。
 * 两者都不如"看得见、点不动、title 说明原因"。
 */

/** 阶段 1 留下的「尚未开放」占位已随各控件接线完成而删除（2026-09-12）。 */

export function Header({
  version,
  lastEventAt,
  now,
  onHome,
  onOverview,
  overviewActive,
  onNewBuild,
  notifyEnabled,
  onToggleNotify,
  offline = false,
  writesDisabled = false,
  active = 0,
  listEmpty = false,
  writeTitle = null,
}: {
  version: string | null
  lastEventAt: number
  now: number
  onHome: () => void
  onOverview: () => void
  /** 「总览」按钮的高亮态（当前已经在总览页时）。 */
  overviewActive: boolean
  /** 打开「发起构建」对话框（阶段 3 接上了）。 */
  onNewBuild: () => void
  /** 完成通知开关的当前状态。 */
  notifyEnabled: boolean
  /** 切换完成通知（首次打开会请求浏览器权限）。 */
  onToggleNotify: () => void
  /**
   * **与本机 forge 断开**（设计稿 §5.2 的连接状态）。真时徽标改说「离线」并变 warn 配色，
   * 且写按钮禁用。⚠️ **数据不清空**——那是外壳的事，这里的徽标只描述"连不连得上"。
   */
  offline?: boolean
  /** 写操作是否不可用（断开 / 还没有已知工作目录）。带原因时按钮禁用并把它当 title。 */
  writesDisabled?: boolean
  /** 进行中的构建数（徽标第三种状态的判据）。 */
  active?: number
  /** 列表就绪且一条记录都没有（徽标第二种状态）。 */
  listEmpty?: boolean
  /** 写操作不可用的原因（**设计稿原文**：断连 / 没有已知工作目录）。进按钮 title。 */
  writeTitle?: string | null
}) {
  const { t, raw } = useI18n()
  // 四种状态的文案与那个 6px 圆点的配色：**纯函数**（`lib/connection.ts`，逐条单测）。
  const conn = connBadge({ offline, empty: listEmpty, active, lastEventAtMs: lastEventAt, nowMs: now })
  return (
    <header className="flex shrink-0 items-center gap-3 border-b border-border bg-background px-4 py-2">
      <button
        type="button"
        onClick={onHome}
        title={t('回到全部项目')}
        className="flex cursor-pointer items-center gap-2 text-sm font-semibold tracking-tight transition-colors hover:text-primary"
      >
        <Hammer className="size-4 text-muted-foreground" />
        {t('forge 构建观察台')}
      </button>
      <Badge variant="secondary" id="cli-version" className="font-mono">
        {version ? `CLI ${version}` : 'CLI —'}
      </Badge>
      <span className="flex-1" />
      <Button
        variant={overviewActive ? 'secondary' : 'ghost'}
        size="sm"
        id="go-overview"
        onClick={onOverview}
        title={t('回到总览')}
      >
        <LayoutGrid />
        {t('总览')}
      </Button>
      <Button
        variant="default"
        size="sm"
        id="new-build-btn"
        onClick={onNewBuild}
        disabled={writesDisabled}
        // title 是设计稿钉死的两句之一（`lib/connection.ts`）：断连 ⇒「本机 forge 未连接，暂时不可用」，
        // 没记录 ⇒「还没有已知的工作目录」。⚠️ 不要在这里另编一句——两处措辞不一致时没有任何东西会报错。
        title={writesDisabled ? (writeTitle ? raw(writeTitle) : undefined) : t('在某个工作目录发起一次构建')}
      >
        <Play />
        {t('发起构建')}
      </Button>
      <span className="h-5 w-px bg-border" />
      <label
        className="flex cursor-pointer items-center gap-2 text-xs text-muted-foreground"
        title={t('构建到终态时发浏览器通知（首次打开会请求权限；被拒会自动回到关闭）')}
      >
        <Bell className="size-3.5" />
        {t('完成通知')}
        <Switch id="notify-switch" size="sm" checked={notifyEnabled} onCheckedChange={onToggleNotify} />
      </label>
      {/* 连接状态徽标（设计稿 §5.2）。**同一枚徽标换文案与配色**，不是在旁边多长一个：
          两个徽标并存时，"现在到底连不连得上"要在两个元素之间比对（而 `最后一条事件 —`
          在两种情况下都长得一样）。 */}
      <Badge
        variant="outline"
        id="conn-state"
        data-offline={offline ? 'true' : 'false'}
        className={offline ? 'gap-1.5 border-warn-bd bg-warn-bg tabular-nums text-warn' : 'gap-1.5 tabular-nums'}
      >
        {/* 6px 圆点：**颜色与脉冲都来自 connBadge**（断连时是 warn 且不脉冲——设计稿原文）。 */}
        <span className={`size-1.5 shrink-0 rounded-full ${conn.dotClass}`} data-conn-dot />
        {conn.label}
      </Badge>
    </header>
  )
}
