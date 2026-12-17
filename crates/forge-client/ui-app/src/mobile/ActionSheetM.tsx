import { Copy, Eye, EyeOff, RotateCcw, Trash2 } from 'lucide-react'
import { cn } from 'cn'
import type { ActionSheetIcon, ActionSheetMProps } from './contracts'

/**
 * 契约里的**图标词表** → 真正的图标组件。
 *
 * 🔴 词表在 `contracts.ts`（`ActionSheetIcon`），映射在这一层。理由是**技术性的**：
 * 产出方 `useMobileModel.ts` 是纯 `.ts`（本仓库的约定：判据与数据不写 JSX，元素只在
 * `.tsx` 里），给它 `ReactNode` 就意味着要么在那个文件里写 JSX（编译不过）、
 * 要么 `createElement`（零先例）。⇒ 呈现归组件、语义归产出方。
 * ⚠️ 加新图标要同时改契约与这张表——那是**编译期**的（名字写错编译失败），
 * 比"运行时静默少一个图标"好。
 * ⚠️ `hide` / `show` 用**两只不同的眼睛**（`EyeOff` / `Eye`）而不是同一个图标：
 * "隐藏"与"恢复显示"在同一个列表里同时出现（已隐藏管理那一屏每一行都是"恢复显示"），
 * 用同一个图标会让两个语义相反的动作长得一模一样。
 */
const ICONS: Record<ActionSheetIcon, typeof Eye> = {
  hide: EyeOff,
  show: Eye,
  copy: Copy,
  delete: Trash2,
  restore: RotateCcw,
}

/**
 * M12 · 通用底部菜单 sheet（**移动端没有 DropdownMenu**，PC 侧 `HistoryMenuTrigger` 的对应物）。
 *
 * ## 为什么是一个通用组件、而不是给每个入口各写一份
 * 移动端这一轮有**五处**入口要走"点一下弹出几个可选动作"这个形状：首页目录行（隐藏此目录）、
 * 工作目录页头（隐藏此目录 / 复制路径）、详情页底部栏（复制 jobId / 复制进度链接 / 删除）、
 * 「已隐藏的项目与目录」、「回收站」。前三个是菜单，后两个是**可点行的列表**——
 * 但它们的形状完全一样（标题 + 一列可点行 + 取消），差别只在数据。
 * ⇒ 按 CLAUDE.md §67，**一个组件 + 五份数据**，不是五个长得差不多的组件
 * （五份各自漂移的后果是"某个入口的语义色/触控高度和别处不一样"，而那没人会发现）。
 *
 * ## 视觉取自 `CancelSheet.tsx`（底部 sheet 那条既有形态，§一 那张表）
 * 遮罩 `bg-black/50` + 面板 `rounded-t-2xl border-t border-border bg-background` +
 * 安全区 `calc(10px + env(safe-area-inset-bottom))`。⚠️ **没有复用 `CancelSheet` 本身**：
 * 它的文案与锚点（`#m-cancel-sheet*`、「继续等」/「取消构建」、那句「不可撤销」）是 M7 的
 * **验收基线**（`contracts.ts` 的 `CancelSheetProps` + 稳定id约定），两者语义也不同
 * ——那个是"取消构建"的专用确认，这里是通用菜单。将来若要收口，方向是让 `CancelSheet`
 * 也用一层共享外壳，**不是**把这个组件再抄一遍成 CancelSheet 的样子。
 *
 * ## 尺寸
 * 每一行 `min-h-11`（44px，§5.7 那条触控高度：手指点得到的下限）。
 * 取消行单独一档、与上面隔开——它是"关闭"，不属于那份动作清单。
 *
 * ## 稳定属性（真源 `docs/client/移动端稳定id约定.md`，按约定 ①②③）
 * `#m-action-sheet`（容器）/ `#m-action-sheet-backdrop` / `#m-action-sheet-title` /
 * `#m-action-sheet-note` / `[data-m-sheet-item]`（**同类多个 ⇒ 用 `data-*` 不用 id**，值是 `key`）/
 * `#m-action-sheet-cancel`。
 * 每行的状态进 `data-state`（`idle` / `busy`）与 `data-variant`（`normal` / `destructive`），
 * **不要靠颜色断言**（约定 ③）。
 */
export function ActionSheetM({ title, note, items, onDismiss }: ActionSheetMProps) {
  // 有任何一行在飞时，遮罩不再接受 dismiss：请求已经发出去了，把它藏起来只会让用户
  // 以为"没反应"（与 `CancelSheet` 的 `busy` 同一处置）。
  const busy = items.some((it) => it.busy)
  return (
    <div id="m-action-sheet" data-state={busy ? 'busy' : 'open'} className="absolute inset-0 z-50 flex flex-col justify-end">
      <div
        id="m-action-sheet-backdrop"
        className="absolute inset-0 bg-black/50"
        onClick={busy ? undefined : onDismiss}
      />
      <div className="relative rounded-t-2xl border-t border-border bg-background pb-[calc(10px+env(safe-area-inset-bottom))]">
        {title ? (
          <div id="m-action-sheet-title" className="px-4 pt-3 pb-1 text-[13px] font-semibold">
            {title}
          </div>
        ) : null}
        {note ? (
          <div id="m-action-sheet-note" className="px-4 pb-1 text-[11px] text-muted-foreground">
            {note}
          </div>
        ) : null}

        <div className="mt-1 flex flex-col border-t border-border">
          {items.map((it) => {
            const Icon = it.icon ? ICONS[it.icon] : null
            return (
              <button
                key={it.key}
                type="button"
                data-m-sheet-item={it.key}
                data-variant={it.destructive ? 'destructive' : 'normal'}
                data-state={it.busy ? 'busy' : 'idle'}
                // 禁用原因进 title：用户把手指/鼠标停上去（桌面调试时）能看到，
                // 同时**行内也渲染一遍**（`disabledReason`）——触屏上没有 hover，
                // 只给 title 等于不给（PC 侧 `DropdownMenuItem` 有同一个取舍）。
                title={it.disabled ? (it.disabledReason ?? undefined) : undefined}
                disabled={it.disabled || it.busy}
                onClick={it.onSelect}
                className={cn(
                  'flex min-h-11 w-full cursor-pointer items-center gap-2.5 border-0 border-b border-border bg-transparent px-4 py-2.5 text-left text-[14px] last:border-b-0',
                  it.destructive ? 'text-destructive' : 'text-foreground',
                  it.disabled || it.busy ? 'opacity-50' : '',
                )}
              >
                {Icon ? <Icon className="size-4 shrink-0" /> : null}
                <span className="min-w-0 flex-1">
                  <span className="block truncate">{it.label}</span>
                  {it.disabled && it.disabledReason ? (
                    <span className="mt-0.5 block text-[11px] text-muted-foreground">{it.disabledReason}</span>
                  ) : null}
                </span>
                {it.hint ? (
                  <span className="shrink-0 text-[11px] whitespace-nowrap text-muted-foreground">{it.hint}</span>
                ) : null}
              </button>
            )
          })}
        </div>

        <button
          id="m-action-sheet-cancel"
          type="button"
          onClick={onDismiss}
          className="mt-2 block min-h-11 w-full cursor-pointer border-0 border-t border-border bg-transparent px-4 pt-2.5 text-center text-[14px] font-medium text-muted-foreground"
        >
          取消
        </button>
      </div>
    </div>
  )
}
