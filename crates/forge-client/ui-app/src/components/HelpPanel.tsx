import { X } from 'lucide-react'
import { useI18n } from '@/i18n-react'

/**
 * 「使用说明」面板（设计稿的右侧 `aside`，13 号计划 D2）。
 *
 * 🔴 内容一律**面向使用者**：说"你会看到什么、该怎么做"，不说"它是怎么实现的"。
 * 判断一句话该不该在这里：**它在防的事，用户自己能做点什么吗？**
 * 说不出"你能做什么"的就不要写（例如"日志走 SSE 增量渲染"——用户既看不见也用不上）。
 *
 * 每一条都对着一处**容易被误解成故障的既有行为**：
 * 日志自己停了、Esc 关不掉、取消没反应、清理后记录还在、构建卡住不动。
 * 这些都不是缺陷，但用户不知道就会当缺陷报。
 */

/** 分节。抽成数据而不是写死一堆 JSX：加一条说明只改这里，不用碰布局。 */
const SECTIONS: Array<{ title: string; items: string[] }> = [
  {
    title: '看日志',
    items: [
      '日志默认跟着最新输出走。往上翻超过一点点就会自动暂停跟随（免得你正在看的时候被顶走），翻回底部又会自动恢复。',
      '全屏看日志后，按 Esc 退出全屏；如果当时有对话框开着，Esc 先关对话框，再按一次才退出全屏。',
    ],
  },
  {
    title: '构建像是卡住了',
    items: [
      '超过 10 分钟没有任何新事件，这条构建会被标成「疑似中断」——多半是构建进程被强杀了（这种情况连错误事件都发不出来，所以界面不会给你报错）。',
      '这种情况不用担心记录丢了：在终端里对同一个目录跑 forge attach，就能重新接上它，继续看后续输出。',
    ],
  },
  {
    title: '取消与清理',
    items: [
      '点了取消之后，徽标不会立刻变——要等 manager 确认。中间不会先显示成「已取消」再改回去。',
      '清理只删 build.log 的正文（占地方的是它），构建记录仍然留在左栏，随时可以点开看。',
    ],
  },
]

export function HelpPanel({ open, onClose }: { open: boolean; onClose: () => void }) {
  const { t, raw } = useI18n()
  if (!open) return null
  return (
    <aside
      id="help-panel"
      className="scroll-thin w-[340px] shrink-0 overflow-auto border-l border-border bg-background px-4 py-3.5 text-xs leading-[1.55]"
    >
      <div className="flex items-center text-[13px] font-semibold">
        {t('使用说明')}
        <button
          type="button"
          id="help-close"
          onClick={onClose}
          title={t('收起使用说明')}
          aria-label={t('收起使用说明')}
          className="ml-auto cursor-pointer text-muted-foreground transition-colors hover:text-foreground"
        >
          <X className="size-3.5" />
        </button>
      </div>
      {SECTIONS.map((s) => (
        <div key={s.title}>
          <div className="mt-3.5 font-semibold text-foreground">{raw(s.title)}</div>
          {s.items.map((i) => (
            <div key={i} className="mt-1 flex gap-1.5 text-muted-foreground">
              <span className="shrink-0 text-foreground">·</span>
              <span>{raw(i)}</span>
            </div>
          ))}
        </div>
      ))}
    </aside>
  )
}
