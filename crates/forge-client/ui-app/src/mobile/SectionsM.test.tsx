import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { SectionsM } from './SectionsM'
import type { MobileSection, MobileSectionRow } from './contracts'
import { SEGMENT_COLOR } from '@/components/detail/StageBar'
import { syncOpVisual } from '@/components/detail/derive'
import { STAGE_ORDER, STAGE_SEGMENT_LABEL } from '@/lib/stages'

/**
 * M9 折叠段的组件测试（验收基线：14 号 §5.9）。
 *
 * ## 假数据是**按 M11 会产出的形态**造的，不是随手编的
 * 四段的行形态在设计稿里有各自的来源（`SEGMENT_COLOR` 的段配色、`syncOpVisual` 的 A/M/D
 * 配色、`STAGE_SEGMENT_LABEL` 的段名），这里**直接 import 那三张表**来拼假数据：
 * 如果哪天表的结构变了，这份假数据会跟着变（而不是变成一个"测试还绿、真机对不上"的化石）。
 *
 * ## 判别力矩阵（2026-09-13 **实测**：把 `SectionsM.tsx` 改坏，看红几条、红的**是哪几条**）
 *
 * | 把实现改坏 | 红 |
 * |---|---|
 * | 忽略 `open`，行恒渲染 | 3 条 |
 * | chevron 恒 `rotate-180` | **1 条**（唯一承重） |
 * | `mono` 恒不生效 | **1 条**（唯一承重） |
 * | 摘要拼进标题（不再是独立元素） | **1 条**（唯一承重） |
 * | 零行也渲染展开区（空框） | **1 条**（唯一承重） |
 * | `right` 为空也渲染那格 | **1 条**（唯一承重） |
 * | `labelWidth` 不落到 `minWidth` | **1 条**（唯一承重） |
 * | 默认 `labelClass` 不生效 | **1 条**（唯一承重） |
 * | 去掉 `[data-m-section]` 标记 | 3 条 |
 * | 去掉 `data-section` 取值 | 20 条 |
 * | `min-h-11` → 固定 `h-11` | **1 条**（唯一承重） |
 *
 * ⚠️ 两个锚点是**独立**被钉住的：去掉"标记"只红那 3 条断言锚点的用例（其余用例按
 * `[data-section]` 定位，照样跑），去掉"取值"才会大面积红。第一版写的是
 * `data-m-section={key}`（两个属性合一），那时任何锚点漂移都会把几乎全部用例带红——
 * 红得多不代表测得好，它只是让"到底哪个断言有判别力"看不出来了。
 *
 * ⇒ 上面标"唯一承重"的 8 条**各自只有一条测试在防**——删掉/放宽那一条不会有第二条补位。
 * 动它们之前先想清楚：那不是"少一条测试"，是**整道防线**。
 *
 * ## 🔴 一条 jsdom 的天花板，先说清楚免得被读成"验过了"
 * 「头部 ≥44px」这条判据在本文件里**只能用 class 断言**：jsdom 不加载 Tailwind 的样式表，
 * `getComputedStyle` 拿到的是空值，量不出像素。真正的 ≥44px 属于**页面级/视觉**验收
 * （visual-qa 在真实浏览器里量）。这里钉的是"那条 class 还在、没被 h-* 顶掉"，
 * 以及**旋转与展开状态的联动**（那条是纯行为，jsdom 能验真）。
 */

/** 与 M11 同源地造一行。 */
const durRows = (): MobileSectionRow[] =>
  STAGE_ORDER.map((key) => ({
    label: '■',
    labelClass: SEGMENT_COLOR[key],
    labelWidth: 12,
    value: STAGE_SEGMENT_LABEL[key],
    right: '12.3s',
  }))

const fileRows = (): MobileSectionRow[] =>
  (['A', 'M', 'D'] as const).map((op, i) => ({
    label: op,
    labelClass: syncOpVisual(op).className,
    labelWidth: 12,
    value: `app/src/main/java/com/example-org/File${i}.kt`,
    right: `${i + 1} KB`,
    mono: true,
  }))

const envRows = (): MobileSectionRow[] => [
  { label: 'runner', labelWidth: 52, value: 'runner-mac-2 · macos-native', right: '' },
  { label: '网络', labelWidth: 52, value: 'iroh · direct', right: '' },
  { label: '记录', labelWidth: 52, value: '~/.forge/history/job_x1', right: '', mono: true },
]

const evRows = (): MobileSectionRow[] => [
  { label: '00:03', labelWidth: 56, value: 'job.assigned' },
  { label: '00:07', labelWidth: 56, value: 'sync.completed', right: '· 4.2s' },
]

function sec(key: string, title: string, summary: string, rows: MobileSectionRow[], open = false): MobileSection {
  return { key, title, summary, rows, open, onToggle: () => {} }
}

const FOUR = (): MobileSection[] => [
  sec('dur', '耗时分段', '1 分 02 秒', durRows()),
  sec('files', '同步文件', '128 文件 · 4.8 MB', fileRows()),
  sec('env', '环境', 'runner-mac-2', envRows()),
  sec('ev', '事件', '2 条', evRows()),
]

let container: HTMLDivElement | null = null
let root: Root | null = null

afterEach(() => {
  act(() => root?.unmount())
  container?.remove()
  root = null
  container = null
})

function render(sections: MobileSection[]): void {
  container = document.createElement('div')
  document.body.appendChild(container)
  root = createRoot(container)
  act(() => {
    root?.render(<SectionsM sections={sections} />)
  })
}

const sectionEl = (key: string) => document.querySelector(`[data-section="${key}"]`) as HTMLElement | null
const headerOf = (key: string) => sectionEl(key)?.querySelector('button[data-state]') as HTMLButtonElement | null
const chevronOf = (key: string) => sectionEl(key)?.querySelector('svg') as SVGElement | null
const rowsOf = (key: string) => Array.from(sectionEl(key)?.querySelectorAll('[data-m-section-row]') ?? [])

// 本文件共 22 条用例；判别力矩阵与"唯一承重"标注见文件头。
describe('M9 折叠段 · 结构与摘要', () => {
  it('四段各渲染成一张卡，key 进 data-m-section（不用下标做锚点）', () => {
    render(FOUR())
    expect(sectionEl('dur')).toBeTruthy()
    expect(sectionEl('files')).toBeTruthy()
    expect(sectionEl('env')).toBeTruthy()
    expect(sectionEl('ev')).toBeTruthy()
    expect(document.querySelectorAll('[data-m-section]')).toHaveLength(4)
  })

  it('🔴 spec 的两个锚点都在：`[data-m-section]` 标记 + `data-section` 取值', () => {
    // `docs/client/移动端稳定id约定.md` 的 M9 行要求**两个**属性。少任何一个的后果不同：
    // 少标记 ⇒ visual-qa 的 `[data-m-section]` 一条都查不到（"没渲染"与"选择器写错"同形）；
    // 少取值 ⇒ 只能靠文案（"耗时分段"）定位，而文案一改判据就失效——正是那份 spec 开头
    // 举 v2 踩过的例子（`#last-event` → `#conn-state`）。
    render(FOUR())
    const el = sectionEl('dur')!
    expect(el.hasAttribute('data-m-section'), '缺 [data-m-section] 标记').toBe(true)
    expect(el.getAttribute('data-section')).toBe('dur')
    // 四段的取值就是 spec 列的那四个，逐字。
    expect(Array.from(document.querySelectorAll('[data-m-section]')).map((e) => e.getAttribute('data-section'))).toEqual([
      'dur',
      'files',
      'env',
      'ev',
    ])
  })

  it('🔴 用 key 而不是下标做锚点——少一段时后面的段不会整体前移', () => {
    // 「摘要算不出来就少一段」是契约点名的行为。若锚点用下标，少掉第一段之后
    // `[data-m-section="1"]` 会指向**另一段**，而"查到了"与"查到的是对的那一段"输出一样。
    render([sec('files', '同步文件', '1 文件 · 2 KB', fileRows().slice(0, 1))])
    expect(sectionEl('files')).toBeTruthy()
    expect(sectionEl('dur')).toBeNull()
    expect(document.querySelectorAll('[data-m-section]')).toHaveLength(1)
  })

  // 🔴 唯一承重（实测）：摘要被拼进标题（M4）只有这一条能拦——拼进去之后文案一个字都不差，只有"它是不是独立元素"能区分。
  it('摘要渲染在头部、在标题之外的独立元素里（不是拼进标题）', () => {
    render(FOUR())
    const header = headerOf('files')!
    expect(header.textContent).toContain('同步文件')
    expect(header.textContent).toContain('128 文件 · 4.8 MB')
    // 摘要必须是**自己的**一个元素：拼进标题里的话，页面级断言「摘要=总时长」就无法与标题区分，
    // 而那正是 §5.9 四段判据里唯一描述摘要的地方。
    const spans = Array.from(header.querySelectorAll('span'))
    expect(spans.some((s) => s.textContent === '128 文件 · 4.8 MB')).toBe(true)
  })

  // 🔴 唯一承重（实测）：min-h-11 被换成固定高度（M10）只有这一条能拦。
  it('头部带 min-h-11（=44px）且没有被 h-* 顶掉', () => {
    render(FOUR())
    // ⚠️ 按 **class token** 判，不用 `\bh-11\b`：连字符在正则里也是词边界，`\bh-11\b`
    // 会被 `min-h-11` 命中（`-` 与 `h` 之间就是边界）⇒ 那条"不许有固定高度"的断言会把
    // **正确实现**判红。第一版就是这么写的，实测红了才发现——负向断言写错时方向是"假红"，
    // 比假绿容易发现，但同样说明它不是一条可用的判据。
    const tokens = headerOf('dur')!.className.split(/\s+/)
    expect(tokens, '§5.9 要求头部 ≥44px').toContain('min-h-11')
    expect(
      tokens.filter((c) => /^h-/.test(c)),
      '固定高度（h-*）会在标题折行时裁掉内容；设计稿写的是 min-height',
    ).toEqual([])
  })

  it('可点击的是头部按钮，且带 aria-expanded（与 data-state 同源）', () => {
    render([sec('env', '环境', 'runner-mac-2', envRows(), true)])
    const header = headerOf('env')!
    expect(header.tagName).toBe('BUTTON')
    expect(header.getAttribute('aria-expanded')).toBe('true')
  })
})

describe('M9 折叠段 · 展开/收起（纯行为，jsdom 能验真）', () => {
  it('open=false ⇒ 行**不在 DOM 里**（不是隐藏）', () => {
    render([sec('dur', '耗时分段', '1 分 02 秒', durRows(), false)])
    expect(rowsOf('dur')).toHaveLength(0)
  })

  it('open=true ⇒ 行都在，且条数与数据一致', () => {
    render([sec('dur', '耗时分段', '1 分 02 秒', durRows(), true)])
    expect(rowsOf('dur')).toHaveLength(STAGE_ORDER.length)
  })

  it('data-state 与 open 一致', () => {
    render([sec('dur', '耗时分段', '1 分 02 秒', durRows(), true), sec('ev', '事件', '2 条', evRows(), false)])
    expect(headerOf('dur')!.getAttribute('data-state')).toBe('open')
    expect(headerOf('ev')!.getAttribute('data-state')).toBe('closed')
  })

  // 🔴 唯一承重（实测）：chevron 恒转（M2）只有这一条能拦。
  it('🔴 chevron：展开才 rotate-180；两种状态都在过渡里（§5.9 的 .15s）', () => {
    render([sec('dur', '耗时分段', '1 分 02 秒', durRows(), true), sec('ev', '事件', '2 条', evRows(), false)])
    const open = chevronOf('dur')!
    const closed = chevronOf('ev')!
    expect(open.classList.contains('rotate-180'), '展开时箭头应转 180°').toBe(true)
    expect(closed.classList.contains('rotate-180'), '收起时箭头不应转').toBe(false)
    for (const [name, svg] of [
      ['展开', open],
      ['收起', closed],
    ] as const) {
      expect(svg.classList.contains('transition-transform'), `${name}态缺 transition-transform`).toBe(true)
      expect(svg.classList.contains('duration-150'), `${name}态缺 duration-150（设计稿 .15s）`).toBe(true)
    }
  })

  it('点某一段的头部只触发**那一段**的 onToggle（且只触发一次）', () => {
    // 判别力：这条挡的是"所有段的 onToggle 都指向同一段"（用下标闭包写错时的形态）——
    // 那种实现下四段点哪儿都只动一段，而"展开了"这个观察本身完全正常。
    const calls: string[] = []
    const sections = FOUR().map((s) => ({ ...s, onToggle: () => calls.push(s.key) }))
    render(sections)
    act(() => {
      headerOf('env')!.click()
    })
    expect(calls).toEqual(['env'])
  })

  it('点 chevron 也算点头部（它在按钮内部，不该需要单独的处理）', () => {
    const onToggle = vi.fn()
    render([{ ...sec('dur', '耗时分段', '1 分 02 秒', durRows(), false), onToggle }])
    act(() => {
      chevronOf('dur')!.dispatchEvent(new MouseEvent('click', { bubbles: true }))
    })
    expect(onToggle).toHaveBeenCalledTimes(1)
  })
})

describe('M9 折叠段 · 行形态（四段共用一套行结构）', () => {
  it('行带 data-m-row，三列齐（标签 / 主值 / 次值）', () => {
    render([sec('files', '同步文件', '128 文件 · 4.8 MB', fileRows(), true)])
    const first = rowsOf('files')[0]!
    expect(first.hasAttribute('data-m-section-row'), '行锚点应与 M4 的 [data-m-step-row] 同族').toBe(true)
    const spans = Array.from(first.querySelectorAll('span'))
    expect(spans).toHaveLength(3)
    expect(spans[0]!.textContent).toBe('A')
    expect(spans[1]!.textContent).toBe('app/src/main/java/com/example-org/File0.kt')
    expect(spans[2]!.textContent).toBe('1 KB')
  })

  // 🔴 唯一承重（实测）：默认配色失效（M8）只有这一条能拦。
  it('labelClass 生效；不传时落到 muted-foreground（契约的默认值）', () => {
    render([sec('files', '同步文件', 's', fileRows(), true), sec('env', '环境', 'e', envRows(), true)])
    const a = rowsOf('files')[0]!.querySelector('span')!
    expect(a.className).toContain(syncOpVisual('A').className)
    // 环境段的三行都不传 labelClass ⇒ 必须拿到默认色，而不是"没有颜色"（那会继承正文色，
    // 与主值同色 ⇒ 三列分不开）。
    for (const row of rowsOf('env')) {
      expect(row.querySelector('span')!.className).toContain('text-muted-foreground')
    }
  })

  // 🔴 唯一承重（实测）：labelWidth 丢失（M7）只有这一条能拦。
  it('labelWidth 落到 minWidth；不传则不写内联宽度', () => {
    render([sec('files', '同步文件', 's', fileRows(), true), sec('ev', '事件', '2 条', evRows().slice(0, 1), true)])
    expect(rowsOf('files')[0]!.querySelector('span')!.getAttribute('style')).toContain('min-width: 12px')
    expect(rowsOf('ev')[0]!.querySelector('span')!.getAttribute('style')).toContain('min-width: 56px')
  })

  // 🔴 唯一承重（实测）：mono 失效（M3）只有这一条能拦：标签与次值本来就是等宽，所以"看起来都对"。
  it('🔴 mono 只作用主值：路径等宽、标签与次值本来就等宽', () => {
    render([
      sec('files', '同步文件', 's', [{ label: 'M', value: 'a/b.kt', right: '2 KB', mono: true }], true),
      sec('ev', '事件', '1 条', [{ label: '00:03', value: 'job.assigned', right: '' }], true),
    ])
    const fileSpans = Array.from(rowsOf('files')[0]!.querySelectorAll('span'))
    expect(fileSpans[1]!.className, 'mono=true 的主值应等宽').toContain('font-mono')
    const evSpans = Array.from(rowsOf('ev')[0]!.querySelectorAll('span'))
    expect(evSpans[1]!.className, 'mono 未传时主值不该等宽（段名/事件名不是代码）').not.toContain('font-mono')
  })

  // 🔴 唯一承重（实测）：空 right 也渲染那格（M6）只有这一条能拦。
  it('right 为空 ⇒ 那格不渲染（不留占位）', () => {
    // 对照行用的是 evRows()[1]——它**确实带** `right: '· 4.2s'`。（第一版这里误用了不带 right
    // 的那一行，于是"三格"必然失败；更值得记的是：那种写法下**对照行与非对照行是同一个形态**，
    // 即使它碰巧通过，也证明不了任何事。）
    render([sec('env', '环境', 'e', envRows(), true), sec('ev', '事件', '2 条', [evRows()[1]!], true)])
    expect(rowsOf('env')[0]!.querySelectorAll('span')).toHaveLength(2)
    expect(rowsOf('ev')[0]!.querySelectorAll('span'), '带 right 的行必须是三格').toHaveLength(3)
    expect(rowsOf('ev')[0]!.querySelectorAll('span')[2]!.textContent).toBe('· 4.2s')
  })

  it('主值列带 min-w-0 + truncate（长路径要截断而不是把整行撑宽）', () => {
    render([sec('files', '同步文件', 's', fileRows(), true)])
    const value = rowsOf('files')[0]!.querySelectorAll('span')[1]!
    expect(value.className).toContain('min-w-0')
    expect(value.className).toContain('truncate')
    expect(value.className).toContain('flex-1')
  })

  it('四段的行形态与设计稿一致：段名/路径/环境串/事件名各就各位', () => {
    render(FOUR().map((s) => ({ ...s, open: true })))
    // 耗时分段：色块 + 段名 + 时长（段名来自 STAGE_SEGMENT_LABEL，两张表逐字一致）
    expect(rowsOf('dur').map((r) => r.querySelectorAll('span')[1]!.textContent)).toEqual(
      STAGE_ORDER.map((k) => STAGE_SEGMENT_LABEL[k]),
    )
    // 同步文件：A/M/D + 路径 + 大小
    expect(rowsOf('files').map((r) => r.querySelectorAll('span')[0]!.textContent)).toEqual(['A', 'M', 'D'])
    // 环境：三行固定是 runner / 网络 / 记录
    expect(rowsOf('env').map((r) => r.querySelectorAll('span')[0]!.textContent)).toEqual(['runner', '网络', '记录'])
    // 事件：时刻 + 事件名
    expect(rowsOf('ev').map((r) => r.querySelectorAll('span')[0]!.textContent)).toEqual(['00:03', '00:07'])
  })
})

describe('M9 折叠段 · 契约里的两处边界', () => {
  it('sections 为空 ⇒ 容器还在、零段（不是整块消失）', () => {
    render([])
    expect(document.getElementById('m-sections')).toBeTruthy()
    expect(document.querySelectorAll('[data-m-section]')).toHaveLength(0)
  })

  // 🔴 唯一承重（实测）：零行还画空框（M5）只有这一条能拦。
  it('🔴 有段但零行 ⇒ 连展开区都不渲染（open=true 也一样）', () => {
    // 契约点名的行为：某段算不出来时应当是**少一段**。产出方本不该送来这种段，
    // 但真送来时，画一个"标题下面空着"的框会被读成加载失败——那比不画更糟。
    render([sec('dur', '耗时分段', '—', [], true)])
    expect(sectionEl('dur')).toBeTruthy()
    expect(rowsOf('dur')).toHaveLength(0)
    // 卡片自身就是那个 div，`querySelectorAll('div')` 只搜后代 ⇒ 用 children 数：
    // 收起/零行时应当**只有头部那一个按钮**，没有任何展开区。
    expect(sectionEl('dur')!.children).toHaveLength(1)
    expect(sectionEl('dur')!.children[0]!.tagName).toBe('BUTTON')
  })

  it('收起态不渲染展开区 ⇒ 卡片里只有一个子元素（头部按钮）', () => {
    render([sec('dur', '耗时分段', '1 分 02 秒', durRows(), false)])
    expect(sectionEl('dur')!.children).toHaveLength(1)
  })
})
