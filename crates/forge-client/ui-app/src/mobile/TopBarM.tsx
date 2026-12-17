import { Bell, ChevronLeft, Languages, LifeBuoy, Terminal } from 'lucide-react'
import { cn } from 'cn'
import type { TopBarMProps } from './contracts'
import { useI18n } from '@/i18n-react'

/**
 * M1 · 移动端顶栏（返回 / 标题 / 连接徽标 / 铃铛 / 发起）。验收基线 14 号 §五 5.1。
 *
 * ## 这是一个**纯展示**组件：它不 import 任何 hook
 *
 * 契约（`mobile/contracts.ts` 的 `TopBarMProps` 上面那段注释）已经把口径定死了：
 * **副行文案由产出方（M11）拼好传进来**，因为三态的分支条件是**外壳级**的
 * （首页还是进度页 / 有没有进行中的构建），组件拿不到。
 *
 * ⚠️ 14 号 §4.3 的「接口 / 复用」列给 M1 写的 `useConnection` / `useNotify` /
 * `statusVisual` **不是在这个组件里消费的**——那是 M11 那一层的活：
 * - `useConnection` + `useNotify` 的结论分别就是这里的 `subtitle` 与 `notifyOn` 两个 prop；
 * - `statusVisual` 描述的是**构建状态**（颜色取自 `lib/status.ts`），而这一格画的是
 *   **"有没有东西在跑"**，设计稿给的是 `var(--ok)`，两者不是同一件事（见下面 `DOT_*`）。
 * 在这个组件里再调一遍那几个 hook = 同一台机器上开第二份探活/第二份通知权限请求，
 * 且组件不再能用假数据独立测完（14 号 §4.4 的判据）。
 *
 * ## 稳定 id（`docs/client/移动端稳定id约定.md` 的 M1 五行，验收按这些名字取元素）
 * `#m-header`（容器）/ `#m-back`（仅进度页**渲染**，首页不渲染而不是隐藏）/ `#m-title` /
 * `#m-sub` / `#m-live-dot` / `#m-notify` / `#m-open-term` / `#m-diag`。
 * 状态一律进 `data-state`（约定 ③：颜色只是表现，断言的是语义
 * ——`#m-live-dot` 的 `live|idle`、`#m-notify` 的 `on|off`）。
 *
 * ## 尺寸（§5.1 的「高 = padding 10/14 + 36px 控件」）
 * 容器 `px-3.5 py-2.5`（14/10），**四个直接子元素一律 36px**（`size-9` / `h-9`）⇒ 行高 56px。
 * 🔴 文字那一格给的是**固定 `h-9` + `justify-center`**，不是让两行字自己撑：
 * 两行字的高度是**字体度量**（`line-height: normal`）的函数，而 body 上的行高一旦变成 1.5，
 * 15px+11px 两行就会撑到 ~39px ⇒ 顶栏悄悄变成 59px，**而验收判据（56px）不会因此变红**
 * ——它只会读到另一个数。钉成 36px 之后，"多一行字把顶栏顶高"在结构上就不可能发生。
 * （单测里有一条断言把这条规则钉住：顶栏**每一个**直接子元素都必须是 36px 档。）
 */
export function TopBarM({
  title,
  subtitle,
  live,
  showBack,
  notifyOn,
  onBack,
  onToggleNotify,
  onOpenTerm,
  onOpenDiag,
}: TopBarMProps) {
  const { locale, toggleLocale, t, raw } = useI18n()
  return (
    <header
      id="m-header"
      className="flex shrink-0 items-center gap-2.5 border-b border-border bg-background px-3.5 py-2.5"
    >
      {/* 返回键：`showBack` 为假时**不渲染**（不是 `hidden`）——首页那格必须
          `querySelector('#m-back')` 查不到东西，否则"该不该出现"这件事没有任何断言表达
          （14 号 §五 5.6 那条 v2 返工过的同族缺陷）。 */}
      {showBack ? (
        <button
          id="m-back"
          type="button"
          onClick={onBack}
          aria-label={t('返回')}
          className="-ml-2.5 inline-flex size-9 shrink-0 cursor-pointer items-center justify-center border-0 bg-transparent text-foreground"
        >
          <ChevronLeft className="size-5" />
        </button>
      ) : null}

      <div className="relative flex h-9 min-w-0 flex-1 flex-col justify-center pr-7">
        {/* `leading-[normal]` 与设计稿一致（它没写 line-height ⇒ 浏览器用 normal）——
            不写的话会继承 body 的行高，两行字变高，顶栏跟着变高（见文件头）。 */}
        <div id="m-title" className="truncate text-[15px] leading-[normal] font-semibold tracking-[-0.01em]">
          {raw(title)}
        </div>
        <div id="m-sub" className="flex items-center gap-1.5 text-[11px] leading-[normal] text-muted-foreground">
          <span
            id="m-live-dot"
            data-state={live ? 'live' : 'idle'}
            className={cn('size-1.5 shrink-0 rounded-full', live ? DOT_LIVE : DOT_IDLE)}
          />
          {/* 文案包一层 `truncate`：jobId 那态可以很长，而**匿名 flex 项不会省略号截断**
              （它 `min-width:auto`，只会被容器裁掉半截字）。 */}
          <span className="truncate">{raw(subtitle)}</span>
        </div>
        <button
          id="m-locale"
          type="button"
          onClick={toggleLocale}
          aria-label={locale === 'zh-CN' ? '切换到 English' : 'Switch to Chinese'}
          title={locale === 'zh-CN' ? '切换到 English' : 'Switch to Chinese'}
          className="absolute top-1/2 right-0 inline-flex size-6 -translate-y-1/2 cursor-pointer items-center justify-center rounded-md text-muted-foreground hover:bg-muted"
        >
          <Languages className="size-3.5" />
        </button>
      </div>

      {/* 铃铛：`aria-pressed` 是"开没开"的稳定判据，开/关**只改字色**（设计稿：
          `color: var(--foreground) | var(--muted-foreground)`，底色两态都是 `--background`）。
          单测直接编码这条：两态 class 集合的差集必须只有那一个字色 class。 */}
      <button
        id="m-notify"
        type="button"
        onClick={onToggleNotify}
        aria-pressed={notifyOn}
        data-state={notifyOn ? 'on' : 'off'}
          title={t('完成通知')}
        className={cn(
          'inline-flex size-9 shrink-0 cursor-pointer items-center justify-center rounded-[9px] border border-border bg-background transition-colors hover:bg-muted',
          notifyOn ? 'text-foreground' : 'text-muted-foreground',
        )}
      >
        <Bell className="size-4" />
      </button>

      {/* 「发起」= primary 实底 + 终端图标，点开 M8 的终端引导弹层（`onOpenTerm` 由 M11 接）。 */}
      <button
        id="m-diag"
        type="button"
        onClick={onOpenDiag}
        title={t('排障')}
        aria-label={t('排障')}
        className="grid size-9 shrink-0 cursor-pointer place-items-center rounded-lg border border-border bg-background"
      >
        <LifeBuoy className="size-4" />
      </button>

      <button
        id="m-open-term"
        type="button"
        onClick={onOpenTerm}
        className="inline-flex h-9 shrink-0 cursor-pointer items-center gap-1.5 rounded-[9px] border-0 bg-primary px-3 text-[13px] font-medium text-primary-foreground transition-colors hover:bg-primary/80"
      >
        <Terminal className="size-3.5" />
        {t('发起')}
      </button>
    </header>
  )
}

/**
 * 副行那颗 6px 圆点的两种配色（设计稿 `liveDot = anyLive ? 'var(--ok)' : MUT`，
 * 其中 `MUT = 'var(--muted-foreground)'`）。
 *
 * 🔴 **为什么这里不引 `lib/connection.ts` 的 `connBadge()`，也不引 `statusVisual()`**
 * ——两个都试过，都会改错颜色或引入无关分支：
 * - `connBadge()` 的判据是五元组 `{offline, empty, active, lastEventAtMs, nowMs}`，
 *   而本组件只拿到外壳给的一个布尔（三态副行文案在 M11 就拼完了）。拿它去算，
 *   就得替 `empty` / `lastEventAtMs` 编两个这里根本没有的输入，
 *   而结论会随那两个**无关分支**变化——正是 CLAUDE.md §118 说的
 *   「看起来对，但换个分支就变」（连"编一个让两边都成立的机制"都是同一族）。
 * - `statusVisual()` 描述的是**构建状态**：现在 `statusVisual('running').dotClass` 也是 `bg-ok`
 *   + 脉冲，但它属于构建任务状态语义（携带了 `DOT_BASE` 基类与 `status` 契约）。
 *   这里表达的是**连接/在跑**的网络连接指示，因此只写配色本身 `bg-ok animate-pulse`。
 *   （同族的 `statusVisual('succeeded')` 也是 `bg-ok`，但拿它来表达"连接/在跑"
 *   是**借了另一个语义的颜色**，下一个人按它改配色就会改错地方。）
 * ⇒ 这里只写**配色本身**。这两个字面量与 `connBadge` 里那两条分支逐字相同
 * （PC 页头的连接徽标），**改配色时两处要一起改**——这是本模块唯一一处被迫的重复，
 * 收口办法（把这两个 class 提到 `lib/connection.ts` 导出）要动 PC 侧文件，不属于 M1。
 */
const DOT_LIVE = 'bg-ok animate-pulse'
const DOT_IDLE = 'bg-muted-foreground'
