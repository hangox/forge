import { BookOpen, Languages, LifeBuoy, Monitor, Moon, Sun } from 'lucide-react'
import { nextThemeMode, THEME_LABEL, TOPBAR_COLOR, useTheme, type ThemeMode } from '@/hooks/useTheme'
import { useI18n } from '@/i18n-react'

/** 当前模式对应的图标（三态各一个，别用同一个图标——图标是用户唯一能区分模式的东西）。 */
const THEME_ICON: Record<ThemeMode, typeof Sun> = {
  light: Sun,
  dark: Moon,
  system: Monitor,
}

/**
 * 顶部黑条（设计稿顶栏；13 号计划 D2 拍板进产品）。
 *
 * 三段：左「本机 <主机名> · daemon 运行中」· 中（主题三态 + 使用说明）· 右「N 个构建进行中 · M 个排队」。
 *
 * ⚠️ 这条**不跟主题走**（两种主题下都是黑底），所以配色用固定的 neutral 系，
 * 底色的**唯一来源是 `TOPBAR_COLOR`**（内联 style），不是 Tailwind 类也不是 CSS token。
 * 🔴 原因：同一个值还要写给 PWA 的 `<meta name="theme-color">`（`useTheme.applyTheme`）。
 * 落在两处就会漂移，而"浏览器标题栏和页面黑条是两个颜色"**没有任何东西会报错**。
 * 放在 TS 常量里，两个消费者引用的是同一个符号，从结构上不可能不一致。
 */
export function TopBar({
  hostname,
  running,
  queued,
  countsReady,
  helpOpen,
  onToggleHelp,
  onOpenDiag,
}: {
  /**
   * daemon 所在机器的主机名（`/api/health` 的 `hostname`）。
   * 🔴 `null` 时**只显示「本机」**，不兜底任何名字——`hostname` 是后加的字段，
   * 老 daemon 不返回它；写死一个名字会在别人的机器上显示成这里写死的那个。
   */
  hostname: string | null
  running: number
  queued: number
  /**
   * 这些计数**可不可信**（`useJobs` 拉到过列表没有）。
   *
   * 🔴 未就绪时**整句隐藏**，而不是显示 0——"0 个构建进行中"是一句**断言**，
   * 而我们此时还不知道有没有（qa 2026-09-12 的缺陷同族：把"还没拉到"当成了"确实没有"）。
   * ⚠️ 与下面那条**不冲突**：**已经拉到、计数确实为 0** 时照常显示 0（那是有信息量的）。
   */
  countsReady: boolean
  helpOpen: boolean
  onToggleHelp: () => void
  /**
   * 打开「排障」抽屉（设计稿 §11 的三个入口之一）。
   * ⚠️ 它在**最左那一组**（与主题/语言/说明同组），不在右侧计数区——右侧那块是状态显示，
   * 点进去会做事的东西不放那儿。
   */
  onOpenDiag: () => void
}) {
  const { mode, cycle } = useTheme()
  const { locale, toggleLocale, t, raw } = useI18n()
  const Icon = THEME_ICON[mode]
  const next = nextThemeMode(mode)

  // 按钮上写的是**当前**模式（三态下这样才知道现在是哪一档），点一下切到下一档。
  // ⚠️ 设计稿原型是两态开关，那时按钮上写的是**目标**（`☾ 深色` / `☀ 浅色`）——
  // 三态之后"写目标"就说不清了（现在是什么？），所以这里改成了写当前值，
  // 由 `title` 说明点一下会变成什么。
  const label = `${t('主题')}：${raw(THEME_LABEL[mode])}`

  return (
    <div
      id="topbar"
      style={{ backgroundColor: TOPBAR_COLOR }}
      className="flex shrink-0 items-center gap-2 px-3 py-1.5 text-xs text-neutral-200"
    >
      {/* 左：本机身份。主机名拿不到时这一格就是「本机」，不是「本机 未知」。
          ⚠️ 分隔符那个 span 的文本是 `{' · daemon 运行中'}`（前导空格写在表达式里）——
          JSX 会把行首的空白吃掉，直接写 ` · daemon 运行中` 的话读屏和复制出来的文本
          会变成「本机X13209· daemon 运行中」。视觉上的间距同时还有 flex 的 gap。 */}
      <span id="topbar-host" className="font-semibold tracking-[.02em]">
        {t('本机')}{hostname ? ` ${hostname}` : ''}
      </span>
      <span className="text-neutral-400">{` · ${t('daemon 运行中')}`}</span>

      <span className="h-3.5 w-px bg-neutral-700" />

      <button
        type="button"
        id="theme-toggle"
        onClick={cycle}
        title={`${label} · ${t('点击切到')} “${raw(THEME_LABEL[next])}”`}
        aria-label={label}
        className="flex h-[22px] cursor-pointer items-center gap-1.5 rounded-md border border-neutral-700 bg-neutral-800 px-2 transition-colors hover:bg-neutral-700"
      >
        <Icon className="size-3.5" />
        {raw(THEME_LABEL[mode])}
      </button>

      <button
        type="button"
        id="locale-toggle"
        onClick={toggleLocale}
        title={locale === 'zh-CN' ? '切换到 English' : 'Switch to Chinese'}
        aria-label={locale === 'zh-CN' ? '切换到 English' : 'Switch to Chinese'}
        className="flex h-[22px] cursor-pointer items-center gap-1.5 rounded-md border border-neutral-700 bg-neutral-800 px-2 transition-colors hover:bg-neutral-700"
      >
        <Languages className="size-3.5" />
        {locale === 'zh-CN' ? '中' : 'EN'}
      </button>

      <button
        type="button"
        id="diag-toggle"
        onClick={onOpenDiag}
        title={t('排障')}
        className="flex h-[22px] cursor-pointer items-center gap-1.5 rounded-md border border-neutral-700 bg-neutral-800 px-2 transition-colors hover:bg-neutral-700"
      >
        <LifeBuoy className="size-3.5" />
        {t('排障')}
      </button>

      <button
        type="button"
        id="help-toggle"
        onClick={onToggleHelp}
        aria-pressed={helpOpen}
        className={[
          'flex h-[22px] cursor-pointer items-center gap-1.5 rounded-md border border-neutral-700 px-2 transition-colors',
          helpOpen ? 'bg-neutral-600' : 'bg-neutral-800 hover:bg-neutral-700',
        ].join(' ')}
      >
        <BookOpen className="size-3.5" />
        {t('使用说明')}
      </button>

      {/* 右：进行中 / 排队。
          🔴 两条规则**同时成立**，别把其中一条删掉：
            ① **列表已就绪**时，0 也照常显示——"0 个构建进行中"是有信息量的，
               整块消失会让人不确定是没构建还是这一格坏了；
            ② **列表还没就绪**（`countsReady === false`）时**整句隐藏**——
               这时显示"0 个构建进行中"是一句我们并不知道真假的断言
              （daemon 拉不到时它会一直挂着）。
          ⇒ 判据是"计数可不可信"，不是"计数是不是 0"。 */}
      {countsReady ? (
        <span id="topbar-counts" className="ml-auto text-neutral-400 tabular-nums">
          {locale === 'zh-CN' ? `${running} 个构建进行中 · ${queued} 个排队` : `${running} builds in progress · ${queued} queued`}
        </span>
      ) : (
        // 隐藏时**保留右侧占位**：否则"使用说明"按钮会跳到最右，未就绪前后布局抖一下。
        <span className="ml-auto" aria-hidden="true" />
      )}
    </div>
  )
}
