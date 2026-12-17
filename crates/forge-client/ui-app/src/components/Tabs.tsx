import { Tabs as TabsPrimitive } from 'radix-ui'
import { TabsList, TabsTrigger } from '@/components/ui/tabs'
import { useI18n } from '@/i18n-react'

/** 三个标签页：概览 / 日志 / 诊断。 */
export type TabKey = 'overview' | 'log' | 'diag'

const TABS: Array<{ key: TabKey; label: string }> = [
  { key: 'overview', label: '概览' },
  { key: 'log', label: '日志' },
  { key: 'diag', label: '诊断' },
]

/**
 * 标签栏（shadcn Tabs 的 `TabsList` + `TabsTrigger`）。
 *
 * 🔴 **刻意只用 radix 的 Tabs 做"受控的标签栏"，不用 `TabsContent`**：
 * 本页三个面板必须**始终挂载**——日志面板的 DOM 是 effect **增量 append** 维护的
 * （见 LogPane 头注释），诊断页有虚拟滚动的 scrollTop 状态；用 `TabsContent` 会在切页时
 * 卸载/重挂，那两处状态全丢。所以：Tabs 只管 value/onValueChange，面板由 App 自己在
 * Tabs 之外渲染（CSS 控制显示）。
 */
export function Tabs({ active, onChange }: { active: TabKey; onChange: (t: TabKey) => void }) {
  const { raw: translate } = useI18n()
  return (
    <TabsPrimitive.Root value={active} onValueChange={(v) => onChange(v as TabKey)} className="shrink-0 border-b border-border bg-background px-3 py-1.5">
      <TabsList className="bg-muted p-1">
        {TABS.map((tab) => (
          <TabsTrigger key={tab.key} value={tab.key} data-tab={tab.key} className="data-[state=active]:bg-background data-[state=active]:font-semibold data-[state=active]:shadow-sm">
            {translate(tab.label)}
          </TabsTrigger>
        ))}
      </TabsList>
    </TabsPrimitive.Root>
  )
}
