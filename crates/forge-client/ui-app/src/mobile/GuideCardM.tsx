import type { GuideCardMProps } from './contracts'
import { useI18n } from '@/i18n-react'

/**
 * B3 · 「没有进行中的构建」引导卡（14 号 §5.2；设计稿 `sc-if noActive`）。
 *
 * ## 为什么它现在才存在
 * M0 的契约里只有 `active` 与 `lists` 两个字段 ⇒ 这个场景**从设计阶段就没被纳入契约**
 * （2026-09-13 视觉验收的 B3）。⇒ 契约漏字段的代价不是"某个模块偷懒"，
 * 是**十一 个模块各自照 §五 做，谁都不会去做一个契约里不存在的卡片**。
 *
 * ## 文案逐字来自设计稿（归组件，不归契约）
 * - 标题：`没有进行中的构建`
 * - 说明：`在手机终端进入项目目录后运行下面的命令，这个页面会在几秒内出现进度；` + `--open`（行内 code）
 *   + ` 会直接把浏览器拉到那条构建。`
 * - 命令块：深底 mono（`--log-bg`/`--log-fg`），`$ ` 前缀 + 命令 + 复制图标，**整块可点**。
 * 契约只给数据（`command` / `onCopy`）——文案改一次不该动 11 个模块。
 *
 * ## 两条刻意的实现选择
 * ① **整块可点**（不是只有那个图标）：设计稿把 onClick 绑在按钮上、图标只是视觉提示；
 *    手机上点一个 14px 的图标很难命中，而这一屏的下一步动作**只有这一个**。
 * ② 命令块用 `overflow-wrap: anywhere`：命令可能很长（`-Pfoo=…` 那种），
 *    手机上不该出现横向滚动条把卡片撑破（设计稿同款）。
 *
 * 稳定属性：卡片 `#m-guide`；命令块 / 复制按钮 `#m-guide-copy`。
 */
export function GuideCardM({ command, onCopy }: GuideCardMProps) {
  const { t } = useI18n()
  return (
    <div
      id="m-guide"
      data-m-guide=""
      className="flex flex-col gap-2.5 rounded-[14px] bg-card p-3.5 shadow-[0_0_0_1px_var(--ringc)]"
    >
      <div className="text-[13px] font-semibold">{t('没有进行中的构建')}</div>
      <div className="text-[12px] leading-[1.6] text-muted-foreground">
        {t('在手机终端进入项目目录后运行下面的命令，这个页面会在几秒内出现进度；')}
        <code className="rounded-sm bg-secondary px-[5px] py-px font-mono">--open</code>
        &nbsp;{t('会直接把浏览器拉到那条构建。')}
      </div>
      <button
        type="button"
        id="m-guide-copy"
        title={command}
        onClick={onCopy}
        className="flex cursor-pointer items-center gap-2 rounded-[10px] border border-border bg-[var(--log-bg)] px-3 py-2.5 text-left text-[12px] leading-[18px] text-[var(--log-fg)]"
      >
        <span className="min-w-0 flex-1 break-words font-mono">
          <span className="text-neutral-500">$ </span>
          {command}
        </span>
        {/* 复制图标（lucide 的 copy，与设计稿同形；纯装饰 ⇒ aria-hidden）。 */}
        <svg
          width="14"
          height="14"
          viewBox="0 0 24 24"
          fill="none"
          stroke="#a1a1aa"
          strokeWidth="2"
          strokeLinecap="round"
          strokeLinejoin="round"
          aria-hidden="true"
          className="shrink-0"
        >
          <rect x="9" y="9" width="13" height="13" rx="2" ry="2" />
          <path d="M5 15H4a2 2 0 0 1-2-2V4a2 2 0 0 1 2-2h9a2 2 0 0 1 2 2v1" />
        </svg>
      </button>
    </div>
  )
}
