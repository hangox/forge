import type { ReactNode } from 'react'
import { MoreHorizontal } from 'lucide-react'
import { DropdownMenu, DropdownMenuContent, DropdownMenuTrigger } from '@/components/ui/dropdown-menu'

/**
 * 侧栏/详情头共用的「⋯」触发按钮（项目组头 / 工作目录卡 / 记录行 / 详情头，四个入口
 * 同一套 DropdownMenu 渲染——§67：同一个动作的 N 个调用点，形态必须一致，别各写一遍）。
 *
 * 🔴 **`stopPropagation` 是这个组件存在的主要理由**：四个入口全部嵌在一个"点击本身就有
 * 意义"的容器里（记录行点击=选中、目录卡点击=展开、项目组头点击=按项目过滤）。触发器
 * 必须在自己的 `onClick`/`onPointerDown` 里挡住冒泡，否则点「⋯」会连带触发外层那个动作
 * ——这不是样式问题，是两个操作**同时**发生，用户会看到菜单一闪而过、页面已经跳走了。
 */
export function HistoryMenuTrigger({
  label,
  children,
  size = 'default',
}: {
  /** 无障碍标签 + hover title，如「管理此目录」。 */
  label: string
  children: ReactNode
  /** `row`：记录行里更小一档（18px），其余入口用 `default`（22px）。 */
  size?: 'default' | 'row'
}) {
  return (
    <DropdownMenu>
      <DropdownMenuTrigger asChild>
        <button
          type="button"
          title={label}
          aria-label={label}
          onClick={(e) => e.stopPropagation()}
          onPointerDown={(e) => e.stopPropagation()}
          className={
            size === 'row'
              ? 'inline-flex size-[18px] shrink-0 cursor-pointer items-center justify-center rounded-[4px] border-0 bg-transparent p-0 text-muted-foreground transition-colors hover:bg-secondary hover:text-foreground'
              : 'inline-flex size-[22px] shrink-0 cursor-pointer items-center justify-center rounded-md border-0 bg-transparent p-0 text-muted-foreground transition-colors hover:bg-accent hover:text-foreground'
          }
        >
          <MoreHorizontal className={size === 'row' ? 'size-3' : 'size-3.5'} />
        </button>
      </DropdownMenuTrigger>
      <DropdownMenuContent
        align="end"
        onClick={(e) => e.stopPropagation()}
        onPointerDown={(e) => e.stopPropagation()}
      >
        {children}
      </DropdownMenuContent>
    </DropdownMenu>
  )
}
