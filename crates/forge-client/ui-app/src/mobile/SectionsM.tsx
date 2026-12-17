/**
 * M9 · 折叠段（14 号 §5.9）：耗时分段 / 同步文件 / 环境 / 事件。
 *
 * ## 这个组件是**纯呈现**的——它不取数
 *
 * 契约（`mobile/contracts.ts` 的 `SectionsMProps`）收的是**已经拼好**的 `sections[]`。
 * 数据来源（`stageTimings` / `useSyncFiles` / `useJobEvents`）在 M11 的接线层里接，
 * **不在这里调**——与 M0 把契约和实现分开是同一条理由：组件拿契约类型 + 假数据就能写完并测完，
 * 不必等 hook、更不必等 daemon（14 号 §4.4 的并行判据原文：「假设另一个模块一行都还没写，
 * 我这个模块能不能写完并测完？」）。
 *
 * ⚠️ 所以这里出现 `useState` / `useEffect` / `EventSource` 一律是走错了方向：`open` 是
 * **受控**的（谁持有状态谁负责，本组件只 `onToggle`）。
 *
 * ## 段的数量与构成由产出方决定
 *
 * 契约点名了这条：某段的摘要算不出来时应当是**少一段**，而不是渲染一个"标题下面空着"的段
 * ——后者看起来像加载失败。本组件据此还多做一步：**行数为 0 时连展开区都不渲染**
 * （`open === true` 也一样）。产出方本不该送来这种段，但真送来时，一个空框比"什么都没有"
 * 更容易被读成故障。
 *
 * ## 稳定属性（visual-qa 的判据锚点）
 *
 * 以 `docs/client/移动端稳定id约定.md` 的 M9 行为准（该文件 2026-09-13 16:52 才进仓库，
 * 此前只在 visual-qa 的会话 scratchpad 里，M0 报过"别人读不到"）：
 * - 每段 `[data-m-section]` **+** `data-section="dur|files|env|ev"` —— spec 给的**两个**属性：
 *   前者是存在性标记，后者才是取值。取值用 **key 而不是下标**——下标会随"少一段"整体前移，
 *   而 key 不会，且"查到了"与"查到的是对的那一段"在失败时长得一样。
 * - 头部按钮 `data-state="open|closed"`（spec 规则③：状态进 `data-state`，不靠 class/颜色）；
 * - 每行 `data-m-section-row` —— **spec 没给 M9 的行命名**，取同族惯例
 *   （M4 的重复行是 `[data-m-step-row]`）。行是纯文本、无状态，页面级验收不需要按行定位；
 *   真需要时按这个属性加，不用改组件。
 * - 外层 `#m-sections`（spec 未列；`m-` 前缀、整页唯一，不与其清单里任何 id 冲突）。
 *
 * ⚠️ **chevron 的旋转只由 class 表达**（`rotate-180`）——它是**派生表现**，语义锚点在按钮的
 * `data-state` 上。这是有意的分工：页面级断言查 `data-state`（改配色/改图标都不会失效），
 * 旋转本身由本文件的组件测试钉住（见 `SectionsM.test.tsx`）。
 */

import type { MobileSection, MobileSectionRow, SectionsMProps } from './contracts'
import { useI18n } from '@/i18n-react'

/**
 * 一行的三列：标签 / 主值 / 次值（设计稿 §5.9 的 `mkSec` 行形态）。
 *
 * 三列的宽度语义各不相同，这是四段能共用同一套行结构的原因：
 * - 标签 `shrink-0` + 可选固定 `minWidth`（设计稿三段各不同：色块 12px / A·M·D 12px /
 *   环境 52px / 事件 56px），**不传就按内容自适应**（契约原文）；
 * - 主值 `min-w-0 flex-1 truncate`——`min-w-0` 不能省：flex 子项默认 `min-width:auto`，
 *   省掉它长路径**不会**被截断，而是把整行撑宽（同步文件的路径是最长的那类值）；
 * - 次值 `shrink-0`（时长/大小这类定长短串，不该被压）。
 */
function SectionRow({ row }: { row: MobileSectionRow }) {
  const { raw } = useI18n()
  return (
    <div className="flex gap-2 border-b border-border py-[3px] text-[11px]" data-m-section-row>
      <span
        // 契约：「不传 ⇒ 用 muted-foreground」。默认值的判据写成 `?? ` 而不是 `||`——
        // 空串是一个**明确的取值**（有人想让它继承父级颜色时就会传空串），`||` 会把它也换成默认。
        className={`shrink-0 font-mono ${row.labelClass ?? 'text-muted-foreground'}`}
        style={row.labelWidth === undefined ? undefined : { minWidth: row.labelWidth }}
      >
        {raw(row.label)}
      </span>
      {/* `mono` 只作用于主值：路径要等宽（对得上尾部的文件名），段名/事件名不要。 */}
      <span className={`min-w-0 flex-1 truncate ${row.mono ? 'font-mono' : ''}`}>{row.value}</span>
      {/* 契约：「空 = 不显示」⇒ 空串时整格不渲染，不留一个占位 span（它的宽度会白占 8px gap）。 */}
      {row.right ? <span className="shrink-0 font-mono text-muted-foreground">{row.right}</span> : null}
    </div>
  )
}

/**
 * 一段。头部恒渲染（收起时整段就是这一行），展开区仅 `open && 有行` 时存在。
 *
 * 44px 最小高度用 `min-h-11`（=2.75rem=44px）而不是 `h-11`：设计稿写的是 `min-height`，
 * 标题或摘要在窄屏折行时应当把头部撑高而不是溢出（摘要有 `whitespace-nowrap`，
 * 但标题是构建相关的短词，真撑开时也不该被裁掉）。
 */
function Section({ section }: { section: MobileSection }) {
  const { raw } = useI18n()
  const { title, summary, rows, open, onToggle, key } = section
  return (
    <div
      className="overflow-hidden rounded-[12px] bg-card ring-1 ring-foreground/10"
      // 🔴 两个属性都按 `docs/client/移动端稳定id约定.md` 的 M9 行：
      // `[data-m-section]` 是**标记**（"这个元素是一段折叠段"），`data-section` 才是**取值**。
      // 标记用空串——它只是个存在性锚点；把 key 同时写进标记会在两处各存一份同一个事实。
      data-m-section=""
      data-section={key}
    >
      <button
        type="button"
        onClick={onToggle}
        // 语义锚点（规则③）。`aria-expanded` 与它同源，给读屏与页面级断言各一条路。
        data-state={open ? 'open' : 'closed'}
        aria-expanded={open}
        className="flex min-h-11 w-full cursor-pointer items-center gap-2 border-0 bg-transparent px-3.5 text-left text-[13px] font-semibold"
      >
        {raw(title)}
        <span className="ml-auto text-[11px] font-normal whitespace-nowrap text-muted-foreground">{summary}</span>
        <svg
          // 设计稿的 chevron 逐字照搬：14×14、`m6 9 6 6 6-6`、stroke-width 2。
          width="14"
          height="14"
          viewBox="0 0 24 24"
          fill="none"
          stroke="currentColor"
          strokeWidth="2"
          strokeLinecap="round"
          strokeLinejoin="round"
          aria-hidden="true"
          className={`shrink-0 text-muted-foreground transition-transform duration-150 ${open ? 'rotate-180' : ''}`}
        >
          <path d="m6 9 6 6 6-6" />
        </svg>
      </button>
      {open && rows.length > 0 ? (
        <div className="flex flex-col gap-1 border-t border-border px-3.5 py-2.5">
          {rows.map((row, i) => (
            // 行没有稳定标识（契约里 `MobileSectionRow` 只有文本），且列表不重排、行内无状态
            // ⇒ 下标做 key 是安全的。**不编一个** `label+value` 的合成 key：四段里出现两行
            // 同名事件/同大小文件是完全正常的（"事件"段尤其），那种 key 会直接撞车。
            <SectionRow key={i} row={row} />
          ))}
        </div>
      ) : null}
    </div>
  )
}

export function SectionsM({ sections }: SectionsMProps) {
  return (
    <div id="m-sections" className="flex flex-col gap-2">
      {/* key 用 `section.key`（`dur`/`files`/`env`/`ev`）——契约写明它是稳定 key，
          且比下标更抗"少一段"（见文件头）。 */}
      {sections.map((section) => (
        <Section key={section.key} section={section} />
      ))}
    </div>
  )
}
