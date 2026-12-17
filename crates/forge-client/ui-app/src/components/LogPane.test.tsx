import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, describe, expect, it } from 'vitest'
import { LogPane } from './LogPane'
import { LogBuffer } from '@/lib/log-buffer'
import type { JobDetail as JobDetailData } from '@/lib/types'

/**
 * `LogPane` 的组件级断言。目前只放一类东西：**两个渲染效果的叠加**。
 *
 * 🔴 这一格为什么必须单独测：着色（`lib/log-color.ts`）与过滤高亮（`lib/ansi.ts`）
 * **各自都有充分的单测**，但它们的**先后顺序**是 `LogPane.wrapLine` 里的一句实现细节——
 * 纯函数测试结构性看不到它。D3-F1 就是这么漏的：过滤词恰好是警告词时，先套高亮会把
 * 替换目标拆成 `<mark>warning</mark>:`，按 `warning:` 的字符串替换就再也找不到目标，
 * 两个效果互相拆散，而两边各自的单测全绿。
 */

;(globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT: boolean }).IS_REACT_ACT_ENVIRONMENT = true

const DETAIL: JobDetailData = {
  meta: { id: 'job_a', status: 'succeeded' },
  artifacts: [],
  eventsCount: 0,
  buildLogBytes: 0,
  buildLogPath: '/ws/build.log',
  lastEventAt: null,
}

function makeLog(lines: string[]) {
  const buffer = new LogBuffer()
  for (const l of lines) {
    buffer.enqueue(l)
    buffer.flush()
  }
  return {
    buffer,
    version: 1,
    offset: 0,
    enqueue: (l: string) => {
      buffer.enqueue(l)
      buffer.flush()
    },
  }
}

let container: HTMLDivElement | null = null
let root: Root | null = null

afterEach(() => {
  act(() => root?.unmount())
  container?.remove()
  root = null
  container = null
})

function render(log: ReturnType<typeof makeLog>) {
  container = document.createElement('div')
  document.body.appendChild(container)
  root = createRoot(container)
  act(() => {
    root?.render(
      <LogPane
        buffer={log.buffer}
        version={log.version}
        detail={DETAIL}
        envelopes={[]}
        visible
        maximized={false}
        onToggleMaximize={() => {}}
        enqueue={log.enqueue}
        selftest={null}
        toast={() => {}}
      />,
    )
  })
}

/** 与 `render` 同，但能指定 `detail`（Q5/m1 这两条要控制 buildLogBytes / status）。 */
function renderWith(log: ReturnType<typeof makeLog>, detail: JobDetailData): void {
  container = document.createElement('div')
  document.body.appendChild(container)
  root = createRoot(container)
  act(() => {
    root?.render(
      <LogPane
        buffer={log.buffer}
        version={log.version}
        detail={detail}
        // ⚠️ `envelopes` 是必填：漏了它 ⇒ `jobStatusOf` 走到 `latestJobStatus(undefined)` 当场炸，
        // 而**只有 meta 不是"有结论"的记录才会走到那一步**（我第一版就漏了，测试报的是
        // "Cannot read properties of undefined (reading 'length')"）。
        envelopes={[]}
        visible
        maximized={false}
        onToggleMaximize={() => {}}
        enqueue={log.enqueue}
        selftest={null}
        toast={() => {}}
      />,
    )
  })
}

function typeFilter(value: string): void {
  const el = document.querySelector('#log-filter') as HTMLInputElement
  act(() => {
    // React 受控 input：必须走原生 setter 再派发 input 事件，直接改 .value 不会触发 onChange。
    const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!
    setter.call(el, value)
    el.dispatchEvent(new Event('input', { bubbles: true }))
  })
}

const lines = () => Array.from(document.querySelectorAll('#log-lines .log-line')) as HTMLElement[]

describe('🔴 按行着色 × 过滤高亮的叠加（D3-F1）', () => {
  it('过滤词**恰好是警告词本身**时，「词被染黄」和「<mark> 高亮」两个效果都必须还在', () => {
    render(makeLog(['main.swift:12: warning: unused variable']))
    typeFilter('warning')

    const line = lines()[0]
    expect(line, '日志行没渲染出来——后面的断言就无从谈起').toBeTruthy()
    const span = line.querySelector('span[style*="color"]')
    expect(span, '警告词该被染黄；它不见了说明高亮把字符串替换的目标拆散了').toBeTruthy()
    expect(span?.textContent, '被染的必须还是那个词').toContain('warning')
    const mark = line.querySelector('mark')
    expect(mark, '过滤高亮也要在').toBeTruthy()
    // 结构判据：mark 落在 span **里面**（先染词、后高亮就是这么长的）。
    expect(span?.querySelector('mark'), 'mark 应当在染色的 span 内部').toBeTruthy()
  })

  it('对照：过滤词与警告词无关时，两个效果同样都在（证明上一条不是"碰巧")', () => {
    render(makeLog(['main.swift:12: warning: unused variable']))
    typeFilter('unused')
    const line = lines()[0]
    expect(line.querySelector('span[style*="color"]')).toBeTruthy()
    const mark = line.querySelector('mark')
    expect(mark).toBeTruthy()
    expect(mark?.textContent).toBe('unused')
  })

  it('错误行（整行红 + 浅红底）与过滤高亮也能叠加', () => {
    render(makeLog(['HomeViewModel.kt:88: error: unresolved reference']))
    typeFilter('error')
    const line = lines()[0]
    expect(line.getAttribute('style'), '整行红底红字由 log-line 自身的内联样式承载').toContain('color:#f87171')
    expect(line.querySelector('mark')?.textContent).toBe('error')
  })

  it('🔴 截断提示条用 warn token（与排队卡/中断卡同色，不用内置 amber）', () => {
    container = document.createElement('div')
    document.body.appendChild(container)
    root = createRoot(container)
    const log = makeLog(['one line'])
    act(() => {
      root?.render(
        <LogPane
          buffer={log.buffer}
          version={log.version}
          detail={{ ...DETAIL, meta: { id: 'job_a', status: 'succeeded', truncated: true } }}
          envelopes={[]}
          visible
          maximized={false}
          onToggleMaximize={() => {}}
          enqueue={log.enqueue}
          selftest={null}
          toast={() => {}}
        />,
      )
    })
    const bar = document.querySelector('#log-truncation') as HTMLElement
    expect(bar, 'meta.truncated 时提示条必须渲染（本条的前置条件）').toBeTruthy()
    expect(bar.className).toContain('bg-warn-bg')
    expect(bar.className).toContain('border-warn-bd')
    expect(bar.className, '不许再用内置 amber').not.toContain('amber-')
  })

  it('🔴 Q5：尾部 64KB 提示条用 warn 系（不是中性灰）', () => {
    // > 64KB ⇒ 首连起点不是 0 ⇒ 这条提示该出现
    renderWith(makeLog(['one line']), { ...DETAIL, buildLogBytes: 200_000 })
    const bar = document.querySelector('#log-tail-only') as HTMLElement
    expect(bar, '超过一个尾部窗口时提示条必须渲染（本条的前置条件）').toBeTruthy()
    expect(bar.className).toContain('bg-warn-bg')
    expect(bar.className).toContain('border-warn-bd')
    expect(bar.className).toContain('text-warn')
  })

  it('🔴 m1：空态由 React 渲染（居中 + #71717a），不写进命令式追加区', () => {
    renderWith(makeLog([]), { ...DETAIL, meta: { id: 'job_a', status: 'queued' } })
    const empty = document.querySelector('#log-empty') as HTMLElement
    expect(empty, '空态块必须存在').toBeTruthy()
    expect(empty.textContent).toContain('还在排队')
    expect(empty.className, '居中').toContain('place-items-center')
    expect(empty.className, '设计稿的灰').toContain('#71717a')
    expect(document.querySelector('#log-lines')?.textContent, '空态不该写进追加区').toBe('')
  })

  it('对照组：不过滤时不应出现任何 mark（防"永远高亮"的退化实现）', () => {
    render(makeLog(['main.swift:12: warning: unused variable']))
    expect(lines()[0].querySelector('mark')).toBeNull()
    // 但染词照常
    expect(lines()[0].querySelector('span[style*="color"]')).toBeTruthy()
  })

  it('有 ANSI 颜色的行不被我们的规则覆盖（着色与高亮都退位）', () => {
    render(makeLog(['\x1b[31mFAILURE: 工具自己上的色\x1b[0m']))
    typeFilter('FAILURE')
    const line = lines()[0]
    // 工具的颜色来自 ansiToHtml 生成的 span；我们的错误规则**不该**再加一层整行样式。
    expect(line.getAttribute('style'), '有 ANSI 的行不该被按行着色覆盖').toBeNull()
    expect(line.querySelector('mark')?.textContent, '过滤高亮仍然生效').toBe('FAILURE')
  })
})

/**
 * M6 尾：工具栏那三处"像素级"的项。
 *
 * 🔴 三处的 `!` **不是风格问题，是这三条的唯一保命符**：`Input` 基类自带
 * `text-base md:text-sm`、`dark:bg-input/30`，`Button size="sm"` 自带 `px-2.5`，
 * 而**同一条工具类冲突时胜负由生成样式表的顺序决定，不由 class 串里的位置决定**
 * ⇒ 只写 `text-[11px]` / 只靠基类的 `bg-transparent` 会**静默失效**：
 * visual-qa 实测到 14px 的字号、深色下一块可见的填充。
 * "class 写了"与"class 生效了"在源码里长得一模一样——`!` 是唯一让它俩分开的东西
 * （同 `JobDetail.test` 里 `size-1.5!` 那条注释记的是同一族）。
 */
describe('🔴 M6 尾：工具栏的 11px / 底色 --background / 8px 左内边距', () => {
  it('过滤框 11px + 底色 `--background`（都要 `!`），两个按钮左内边距 8px', () => {
    render(makeLog(['one line']))
    const f = document.querySelector('#log-filter') as HTMLInputElement
    expect(f, '过滤框必须渲染（本条的前置条件）').toBeTruthy()
    expect(f.className, '基类有 text-base md:text-sm，没有 ! 会被静默压回 14px').toContain('text-[11px]!')
    // 🔴 底色这一格我第一版写成了 `bg-transparent!`——"透明"会让**面板自己那块色**透出来，
    // 而实测它不是 `--background`（浅 rgb(245,245,245) / 深 rgb(38,38,38)，设计要 255/10）。
    // 所以这里要的是**它自己填 `--background`**。
    expect(f.className, '设计要的是过滤框自己填 --background，不是"透明地露出身后的色"').toContain('bg-background!')
    // 两条 `!important` 同时存在时又是"顺序决定胜负" ⇒ 必须确认没有留下第二份声明。
    // ⚠️ 只能查**带 `!` 的那一份**：`f.className` 是 `cn()` 的产物（基类 + 我的），
    // 而 `Input` 基类本来就带 `bg-transparent` 与 `file:bg-transparent`
    // ⇒ 写成 `not.toContain('bg-transparent')` 会**恒为假**（我第一次就是这么写的，当场红了）。
    expect(f.className, '不许再留着我加的那份 bg-transparent!（两条 !important 又会回到顺序定胜负）').not.toContain('bg-transparent!')
    for (const sel of ['#log-path-copy', '#log-maximize']) {
      const btn = document.querySelector(sel)
      expect(btn, `${sel} 必须渲染（本条的前置条件）`).toBeTruthy()
      expect((btn as HTMLElement).className, `${sel} 左内边距 8px（size=sm 给的是 10px）`).toContain('pl-2!')
    }
  })
})
