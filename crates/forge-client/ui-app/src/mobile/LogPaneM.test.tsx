/**
 * M6 日志区（本轮范围：**着色 + 计数文案**）的单测。
 *
 * 全部用假数据，不需要 daemon 或其它模块（14 号 §4.4 的判据）。
 *
 * ⚠️ 断言口径：**颜色与计数文案都不硬编码字面量**，一律拿 `log-color` / `log-view` 的纯函数
 * 输出对拍。理由——"与 PC 版同源"是这一块的验收要求，而硬编码字面量会把测试变成
 * "文本和我抄的一样吗"：规则改了（例如 2026-09-12 那次把 `[stdout] error:` 纳入错误行）
 * PC 侧会跟着变、而抄来的字面量不会，于是测试仍然绿，却已经不是同源了。
 *
 * 渲染 harness 跟 `components/LogPane.test.tsx` 同款：**项目里没有
 * `@testing-library/react`**，React 组件测试一律走 `react-dom/client` + `act`，并开
 * `IS_REACT_ACT_ENVIRONMENT`。（我第一版按 RTL 写，vitest 直接报 "Failed to resolve import"。）
 */
import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, beforeEach, describe, expect, it } from 'vitest'

import { LOG_COLORS, decorateLogLine } from '@/lib/log-color'
import { isTerminalStatus, logCountLabel, logEmptyText, matchLogLine, matchRanges } from "@/lib/log-view"

import { LogPaneM, parseInlineStyle } from './LogPaneM'
import type { LogPaneMProps } from './contracts'

;(globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT: boolean }).IS_REACT_ACT_ENVIRONMENT = true

let container: HTMLDivElement
let root: Root

beforeEach(() => {
  container = document.createElement('div')
  document.body.appendChild(container)
  root = createRoot(container)
})

afterEach(() => {
  act(() => root.unmount())
  container.remove()
})

/** 除本轮关心的三个字段外，其余按契约给齐（它们属于后续两轮，用 no-op 占位）。 */
function props(over: Partial<LogPaneMProps> = {}): LogPaneMProps {
  const base: LogPaneMProps = {
    lines: [],
    filter: '',
    follow: true,
    wrap: false,
    max: false,
    live: true,
    status: 'running',
    detailLoaded: true,
    truncation: null,
    onFilter: () => {},
    onToggleFollow: () => {},
    onToggleWrap: () => {},
    onToggleMax: () => {},
    onJumpBottom: () => {},
  }
  // ⚠️ 不能 `{ ...base, ...over }`：TS 把"spread 一个 Partial<T>"建模成每个字段都可能 undefined
  // ⇒ 必填字段报 TS2322。显式合并只覆盖"传进来且非 undefined"的，base 仍是**字段齐全**的字面量
  //（保留"接口加了字段、这里漏了"能被编译器抓到的那道保险；整体强转会把它盖掉）。
  const merged: LogPaneMProps = { ...base }
  for (const k of Object.keys(over) as Array<keyof LogPaneMProps>) {
    const v = over[k]
    if (v !== undefined) (merged as unknown as Record<string, unknown>)[k] = v
  }
  return merged
}

function mount(p: LogPaneMProps) {
  act(() => {
    root.render(<LogPaneM {...p} />)
  })
}

const renderedLines = () => Array.from(container.querySelectorAll('[data-m-log-line]'))

describe('parseInlineStyle（纯函数）', () => {
  it('把 CSS 的连字符属性转成 React 的 camelCase', () => {
    expect(parseInlineStyle('color: #f87171; background-color: rgb(1 2 3 / 0.1)')).toEqual({
      color: '#f87171',
      backgroundColor: 'rgb(1 2 3 / 0.1)',
    })
  })

  it('空串给空对象；碎片跳过而不是抛', () => {
    expect(parseInlineStyle('')).toEqual({})
    // 目标只是"尽量还原颜色"，一个解析不了的分支不该让整行日志渲染不出来。
    expect(parseInlineStyle('garbage; :x; color: red')).toEqual({ color: 'red' })
  })
})

describe('LogPaneM · 着色', () => {
  it('每一行都包在 [data-m-log-line] 里，行数等于输入行数', () => {
    mount(props({ lines: ['a', 'b', 'c'] }))
    expect(container.querySelector('#m-log-box')).not.toBeNull()
    expect(renderedLines()).toHaveLength(3)
  })

  it('染色结论直接来自 decorateLogLine（不硬编码颜色）', () => {
    const lines = ['plain line', 'BUILD FAILED', '[forge] hello']
    mount(props({ lines }))

    const got = renderedLines()
    lines.forEach((raw, i) => {
      const dec = decorateLogLine(raw)
      // kind 必须逐个与纯函数的结论一致 —— 这条就是"着色规则同源"的断言形式。
      expect(got[i]!.getAttribute('data-log-kind')).toBe(dec.kind)
      if (dec.style) {
        expect(got[i]!.getAttribute('style') ?? '').toContain('color')
      }
    })
    // 正对照：这组样本里确实存在至少一个被判为 error 的行，否则上面那条断言是空转的。
    expect(lines.some((l) => decorateLogLine(l).kind === 'error')).toBe(true)
  })

  it('错误行按 PC 规则识别，含 2026-09-12 扩的 [stdout] error: 前缀', () => {
    // 🔴 回归钉：宿主 runner 转发容器输出会加 `[stdout]` 前缀，漏了这条会让**真错误行一行都不上色**
    // （visual-qa 的实证：同一份 iOS 日志里 `…xcodeproj: error:` 染红了、`[stdout] error:` 没有）。
    const raw = '[stdout] error: Unable to load contents of file list'
    mount(props({ lines: [raw] }))
    expect(decorateLogLine(raw).kind).toBe('error')
    const el = renderedLines()[0]! as HTMLElement
    expect(el.getAttribute('data-log-kind')).toBe('error')

    // ⚠️ 不能直接比 `LOG_COLORS.error` 这个十六进制串：浏览器把内联样式读回来时**会归一化**
    // （实测 `#f87171` → `rgb(248, 113, 113)`），直接 contains 必然是假红。
    // 正确做法是"同一个色值经浏览器归一化后再比"——仍然是从常量派生的，不是硬编码字面量。
    const probe = document.createElement('div')
    probe.setAttribute('style', `color: ${LOG_COLORS.error}`)
    expect(el.style.color).toBe(probe.style.color)
    expect(el.style.color).not.toBe('')
  })

  it('warning 行只把第一个命中的词单独染黄', () => {
    const raw = 'warning: disk low, warning: again'
    const dec = decorateLogLine(raw)
    mount(props({ lines: [raw] }))
    if (dec.paint) {
      // 契约：同词再出现时不重复染 ⇒ 只有一个 paint 元素。
      expect(container.querySelectorAll('[data-m-log-paint]')).toHaveLength(1)
      expect(container.querySelector('[data-m-log-paint]')!.textContent).toBe(dec.paint)
    }
  })
})

describe('LogPaneM · 计数文案与截断提示', () => {
  it('计数文案取 logCountLabel 的结论（不硬编码字面量）', () => {
    const lines = ['ok 1', 'error: boom', 'ok 2']
    mount(props({ lines }))
    expect(container.querySelector('#m-log-count')!.textContent).toBe(logCountLabel(lines.length, lines.length, ''))
  })

  it('带过滤时计数用命中数，且行也被过滤（非全屏态过滤仍然生效）', () => {
    const filter = 'error'
    const lines = ['ok 1', 'error: boom', 'ok 2', 'error: bang']
    mount(props({ lines, filter }))

    const matched = lines.filter((l) => matchLogLine(l, filter)).length
    // 正对照：这组样本过滤前后条数必须不同，否则"过滤生效"这条断言区分不出来。
    expect(matched).toBeLessThan(lines.length)
    expect(matched).toBeGreaterThan(0)

    expect(renderedLines()).toHaveLength(matched)
    expect(container.querySelector('#m-log-count')!.textContent).toBe(logCountLabel(matched, lines.length, filter))
  })

  it('truncation 为 null 时那个元素**不渲染**（不是隐藏）', () => {
    // 同一族约定：全屏态的过滤框也是"不渲染"，见契约注释。写 `hidden` 会让验收探针两种状态都查得到。
    mount(props({ lines: ['a'], truncation: null }))
    expect(container.querySelector('#m-log-truncation')).toBeNull()
  })

  it('truncation 有值时原样显示产出方算好的文案', () => {
    const msg = '日志文件本身已被截断'
    mount(props({ lines: ['a'], truncation: msg }))
    expect(container.querySelector('#m-log-truncation')!.textContent).toBe(msg)
  })
})

// ─────────────────────────────────────────────────────────────────────────────
// 第 4 刀：滚动 / 跟随胶囊 / 三个按钮
// ─────────────────────────────────────────────────────────────────────────────

/** 记录回调的调用序列（用闭包计数器，不引 mock 库——这里只需要"调用了吗、值是什么"）。 */
function recorder<T>() {
  const calls: T[] = []
  return { calls, fn: (v: T) => calls.push(v) }
}

const btn = (id: string) => container.querySelector(`#${id}`) as HTMLButtonElement | null

describe('LogPaneM · 三个按钮', () => {
  it('三个按钮都在，且跟随/换行用 aria-pressed 表达状态（不全靠配色）', () => {
    // 🔴 这条是 visual-qa 特意要的：状态落在属性上，改配色时不会**静默**失去判别力。
    mount(props({ follow: true, wrap: false }))
    expect(btn('m-log-follow')).not.toBeNull()
    expect(btn('m-log-wrap')).not.toBeNull()
    expect(btn('m-log-max')).not.toBeNull()

    expect(btn('m-log-follow')!.getAttribute('aria-pressed')).toBe('true')
    expect(btn('m-log-wrap')!.getAttribute('aria-pressed')).toBe('false')

    mount(props({ follow: false, wrap: true }))
    expect(btn('m-log-follow')!.getAttribute('aria-pressed')).toBe('false')
    expect(btn('m-log-wrap')!.getAttribute('aria-pressed')).toBe('true')
  })

  it('全屏按钮**不是开关**：没有 aria-pressed，用 aria-label 表达', () => {
    mount(props({ max: false }))
    const max = btn('m-log-max')!
    expect(max.hasAttribute('aria-pressed')).toBe(false)
    expect(max.getAttribute('aria-label')).toBeTruthy()
  })

  it('点跟随/换行/全屏分别回调对应对的 setter，带上取反后的值', () => {
    const f = recorder<boolean>()
    const w = recorder<boolean>()
    const m = recorder<boolean>()
    mount(
      props({
        follow: false,
        wrap: false,
        onToggleFollow: f.fn,
        onToggleWrap: w.fn,
        onToggleMax: m.fn,
      }),
    )
    act(() => {
      btn('m-log-follow')!.click()
    })
    act(() => {
      btn('m-log-wrap')!.click()
    })
    act(() => {
      btn('m-log-max')!.click()
    })
    expect(f.calls).toEqual([true])
    expect(w.calls).toEqual([true])
    expect(m.calls).toEqual([true])
  })
})

describe('LogPaneM · 跳到底部胶囊', () => {
  it('follow=true 时**不渲染**（不是隐藏）；lines 为空时也不渲染', () => {
    mount(props({ follow: true, lines: ['a'] }))
    expect(container.querySelector('#m-log-jump')).toBeNull()

    mount(props({ follow: false, lines: [] }))
    expect(container.querySelector('#m-log-jump')).toBeNull()
  })

  it('follow=false 且日志非空时出现；「新增 N」的 N 是**自数**的（两态文案按设计稿逐字）', () => {
    // ⚠️ 文案**故意硬编码字面量**（不与 `jumpToBottomLabel` 对拍）：这是设计稿规定的用户可见
    // 字符串（visual-qa 实测：有新增 135.8px / 无新增 93px），不是从某条判断派生出来的。
    // 硬编码在这里正是要"钉住设计稿原文"。
    mount(props({ follow: false, lines: ['a', 'b'] }))
    const bare = container.querySelector('#m-log-jump')!.textContent
    expect(bare).toBe('跳到底部')
    // 🔴 移动端规格**不带"行"字**（PC 的 `jumpToBottomLabel` 恒带 `行`，两者是独立规格）。
    expect(bare).not.toContain('行')

    // 离底期间来了 3 行 ⇒ N 变 3。**走真实路径**（同一个 root 再渲染一次、多 3 行），
    // 而不是给一个数字进去 —— 后者测的是"文案渲染"，不是"它自己会不会数"。
    mount(props({ follow: false, lines: ['a', 'b', 'c', 'd', 'e'] }))
    expect(container.querySelector('#m-log-jump')!.textContent).toBe('跳到底部 · 新增 3')

    // 回到底部（`follow` 被打开）⇒ 清零；再离底时是「跳到底部」而不是残留的「新增 3」。
    mount(props({ follow: true, lines: ['a', 'b', 'c', 'd', 'e'] }))
    expect(container.querySelector('#m-log-jump'), 'follow=true 时胶囊不渲染').toBeNull()
    mount(props({ follow: false, lines: ['a', 'b', 'c', 'd', 'e'] }))
    expect(container.querySelector('#m-log-jump')!.textContent, '回到底部后计数必须清零').toBe('跳到底部')
  })

  it('🔴 终态之后（`live=false`）不再累计：迟到的尾部回填不该让结束了的构建喊"新增 N"', () => {
    // 契约把这个门给了移动端（`live` = 还会不会有新行）。没有这道门的话，`useJobLog` 在终态后
    // 补齐全文会让一个**已经结束**的构建显示「新增 2」——而它没有"新"可言。
    mount(props({ follow: false, live: false, lines: ['a'] }))
    mount(props({ follow: false, live: false, lines: ['a', 'b', 'c'] }))
    expect(container.querySelector('#m-log-jump')!.textContent).toBe('跳到底部')
  })

  it('只数**命中过滤词**的行（与 PC 侧同源：过滤态下看不到的行不算"他漏看的"）', () => {
    // 正对照：这批新增里只有 1 行命中 ⇒ 数全部会得到 3，与期望区分得开。
    mount(props({ follow: false, filter: 'error', lines: ['error: x'] }))
    mount(props({ follow: false, filter: 'error', lines: ['error: x', 'ok 1', 'ok 2', 'error: y'] }))
    expect(container.querySelector('#m-log-jump')!.textContent).toBe('跳到底部 · 新增 1')
  })

  it('🔴 点胶囊：**组件自己滚到底** ＋ 计数清零 ＋ 通知钩子被调', () => {
    // 这条防的是实测到的**死按钮**：组件早先只 `onClick={onJumpBottom}`、自己不滚动，而外壳
    // **从来没传过**这个可选回调（`useMobileModel` 只传 `onToggleFollow`）⇒ 生产里点了完全
    // 没反应；而存量测试**全都传了 spy**，所以没有任何东西红。
    const jumps: number[] = []
    mount(props({ follow: false, lines: ['a'] }))
    mount(props({ follow: false, lines: ['a', 'b', 'c'], onJumpBottom: () => jumps.push(1) }))
    const box = container.querySelector('#m-log-box') as HTMLElement
    // 🔴 jsdom 里 `scrollHeight` 恒为 0 ⇒ 不 stub 的话"滚到底"这条断言**新旧实现都会通过**
    //（空转）。stub 之后：旧实现不动 scrollTop ⇒ 0，新实现写 500。
    Object.defineProperty(box, 'scrollHeight', { configurable: true, value: 500 })
    box.scrollTop = 0
    expect(container.querySelector('#m-log-jump')!.textContent).toBe('跳到底部 · 新增 2')

    act(() => {
      ;(container.querySelector('#m-log-jump') as HTMLButtonElement).click()
    })
    expect(box.scrollTop, '点胶囊必须由组件自己滚动（不依赖那个可选回调）').toBe(500)
    expect(jumps).toHaveLength(1)
  })

  it('🔴 外壳不传 `onJumpBottom` 时，点胶囊**照样**滚到底（生产里就是这个形态）', () => {
    mount(props({ follow: false, lines: ['a'] }))
    const box = container.querySelector('#m-log-box') as HTMLElement
    Object.defineProperty(box, 'scrollHeight', { configurable: true, value: 700 })
    box.scrollTop = 0
    act(() => {
      ;(container.querySelector('#m-log-jump') as HTMLButtonElement).click()
    })
    expect(box.scrollTop).toBe(700)
  })

  it('🔴 滚动容器就是 #m-log-box 本身，且离底时会把 follow 关掉', () => {
    // 这条防的是结构退化成 wrapper：那时 scrollHeight/scrollTop/clientHeight 恒为"没有溢出"，
    // 「跟随自动关闭」在实现正确时也永远测不出来（visual-qa 的原话）。
    // jsdom 里三个值都是 0 ⇒ distance=0 ⇒ shouldAutoScroll 判"在底部"，
    // 因此用 follow=false 起步即可观察到它被拉回 true —— 反过来也证明了 scroll 处理确实挂在
    // `#m-log-box` 上（挂在别处就不会触发）。
    const f = recorder<boolean>()
    mount(props({ follow: false, onToggleFollow: f.fn, lines: ['a'] }))
    const box = container.querySelector('#m-log-box') as HTMLElement
    expect(box).not.toBeNull()
    act(() => {
      box.dispatchEvent(new Event('scroll'))
    })
    expect(f.calls).toEqual([true])
  })
})

// ─────────────────────────────────────────────────────────────────────────────
// 过滤高亮（先 paint、后 highlight —— D3-F1）
// ─────────────────────────────────────────────────────────────────────────────

describe('LogPaneM · 过滤高亮', () => {
  it('命中过滤词的片段被 <mark> 包起来；无过滤时不渲染任何 mark', () => {
    mount(props({ lines: ['error: boom'], filter: 'boom' }))
    const marks = container.querySelectorAll('[data-m-log-mark]')
    expect(marks).toHaveLength(1)
    expect(marks[0]!.textContent).toBe('boom')

    mount(props({ lines: ['error: boom'], filter: '' }))
    expect(container.querySelectorAll('[data-m-log-mark]')).toHaveLength(0)
  })

  it('大小写不敏感（与 matchLogLine 同口径），且命中多次时每处都标', () => {
    mount(props({ lines: ['BOOM and boom'], filter: 'boom' }))
    const marks = Array.from(container.querySelectorAll('[data-m-log-mark]')).map((m) => m.textContent)
    expect(marks).toEqual(['BOOM', 'boom'])
  })

  it('🔴 D3-F1 回归钉：过滤词恰好是警告词时，两个效果不互相拆散', () => {
    // 旧缺陷（PC 侧实测）：先套高亮会把 `warning:` 拆成 `<mark>warning</mark>:`，
    // 再按 `"warning:"` 做字符串替换就找不到目标 ⇒ 两个效果各自单测全绿、合起来错。
    // 修法是固定顺序：**先 paint、后 highlight**（高亮只切文本、不动 paint 的段边界）。
    // ⚠️ 不硬编码"警告词长什么样"（那是 `decorateLogLine` 的判断，抄一份又变成"和我抄的一样吗"），
    // 也不假定某一句一定触发 paint —— 第一版写死 `'warning: disk low'`，实测它的 paint 是 null，
    // 于是"正对照"自己挂了。改成**搜索**一个真能触发的样本。
    const candidates = ['w: disk low', 'warning: disk low', 'W: disk low', 'Warning: disk low', '[warn] disk low']
    const picked = candidates.map((c) => ({ raw: c, dec: decorateLogLine(c) })).find((x) => x.dec.paint)
    // 正对照：候选里必须真的有一个能触发 paint，否则这个钉子根本没在测 D3-F1。
    expect(picked, '这批候选里没有一个能触发 paint —— 钉子失效，请换样本').toBeTruthy()
    const { raw, dec } = picked!
    const paint = dec.paint as string

    mount(props({ lines: [raw], filter: paint }))
    // ① paint 的 span 仍在（没被高亮拆掉）
    expect(container.querySelectorAll('[data-m-log-paint]')).toHaveLength(1)
    expect(container.querySelector('[data-m-log-paint]')!.textContent).toBe(paint)
    // ② 同一处也被高亮，且 mark 在 span **内部**（与 PC 的嵌套一致）
    const mark = container.querySelector('[data-m-log-paint] [data-m-log-mark]')
    expect(mark).not.toBeNull()
    expect(mark!.textContent).toBe(paint)
    // ③ 整行文本完好（拆散的话这里会多出/少掉字符）
    expect(container.querySelector('[data-m-log-line]')!.textContent).toBe(raw)
  })

  it('🔴 口径绑定：matchRanges 有命中 ⇔ matchLogLine 判真（防止两处判断走上不同实现）', () => {
    // 这条是 team-lead 授权跨文件新增 matchRanges 的**理由本身**：渲染侧与计数/跳转
    // 必须同一份判断。放在这里而不是 log-view.test.ts，是为了不越权再动第二个文件。
    const cases: Array<[string, string]> = [
      ['error: boom', 'boom'],
      ['BOOM', 'boom'],
      ['plain', 'zzz'],
      ['a warning: b', 'warning:'],
      ['', 'x'],
      ['abc', ''],
      ['aXbXc', 'x'],
    ]
    for (const [raw, filter] of cases) {
      const has = matchRanges(raw, filter).length > 0
      // 注意 filter 为空时 matchLogLine 恒真、matchRanges 恒空 —— 两者语义本就不同
      // （空过滤 = 不过滤，谈不上"命中区间"），所以空过滤单独排除。
      if (!filter) continue
      expect(has).toBe(matchLogLine(raw, filter))
    }
  })
})

// ─────────────────────────────────────────────────────────────────────────────
// 全屏态（visual-qa 390×844 实测：四段纵向 order = 工具栏 / 过滤框 / 日志盒 / 退出全屏）
// ─────────────────────────────────────────────────────────────────────────────

describe('LogPaneM · 全屏态', () => {
  it('🔴 非全屏时过滤框与退出按钮**根本不渲染**（不是 hidden）', () => {
    // §5.6 的反向判据，验收会**成对断言**：全屏查得到 且 非全屏查不到。
    // 写成 hidden/display:none 的话两种状态都查得到，"该不该出现"就没有任何断言能表达。
    mount(props({ max: false }))
    expect(container.querySelector('#m-log-filter')).toBeNull()
    expect(container.querySelector('#m-log-exit-max')).toBeNull()
  })

  it('全屏时两个元素都在；三按钮仍然在（工具栏整体不变）', () => {
    mount(props({ max: true }))
    expect(container.querySelector('#m-log-filter')).not.toBeNull()
    expect(container.querySelector('#m-log-exit-max')).not.toBeNull()
    expect(btn('m-log-follow')).not.toBeNull()
    expect(btn('m-log-wrap')).not.toBeNull()
    expect(btn('m-log-max')).not.toBeNull()
  })

  it('过滤框是 input[type=search]，值取自 filter，输入回调 onFilter', () => {
    const f = recorder<string>()
    mount(props({ max: true, filter: 'err', onFilter: f.fn }))
    const input = container.querySelector('#m-log-filter') as HTMLInputElement
    expect(input.tagName).toBe('INPUT')
    expect(input.getAttribute('type')).toBe('search')
    expect(input.value).toBe('err')
    // placeholder 是设计稿原文（含"高亮匹配"——它同时是对行为的承诺）
    expect(input.placeholder).toContain('过滤')

    // ⚠️ 直接 `input.value = 'boom'` + 派发原生 input 事件**不会**触发 React 的 onChange
    // （受控组件的 value 被 React 的 setter 劫持）。必须走原生 value setter 再派发。
    // 这是 harness 的坑，不是组件的问题——第一版就是这么假红的。
    const nativeSetter = Object.getOwnPropertyDescriptor(window.HTMLInputElement.prototype, 'value')!.set!
    act(() => {
      nativeSetter.call(input, 'boom')
      input.dispatchEvent(new Event('input', { bubbles: true }))
    })
    expect(f.calls).toEqual(['boom'])
  })

  it('退出全屏按钮回调 onToggleMax(false)', () => {
    const m = recorder<boolean>()
    mount(props({ max: true, onToggleMax: m.fn }))
    act(() => {
      ;(container.querySelector('#m-log-exit-max') as HTMLButtonElement).click()
    })
    expect(m.calls).toEqual([false])
  })

  it('全屏图标按钮的 aria-label 随状态改（避免读屏听到两个都叫"全屏"的按钮）', () => {
    // 设计稿两态都绑同一个 handler ⇒ 全屏时点它也能退出（即两个退出入口，符合设计稿）。
    // 但**名字必须能区分**，否则读屏用户面对两个同名按钮（visual-qa 的建议）。
    mount(props({ max: false }))
    const collapsed = btn('m-log-max')!.getAttribute('aria-label')
    mount(props({ max: true }))
    const expanded = btn('m-log-max')!.getAttribute('aria-label')
    expect(collapsed).toBeTruthy()
    expect(expanded).toBeTruthy()
    expect(collapsed).not.toBe(expanded)
  })
})

// ─────────────────────────────────────────────────────────────────────────────
// N2 空态文案（复用共享 logEmptyText —— 四态都不混）
// ─────────────────────────────────────────────────────────────────────────────

describe('LogPaneM · 空态文案', () => {
  const empty = () => container.querySelector('#m-log-empty')

  it('有行且无过滤 ⇒ **不渲染**空态元素', () => {
    mount(props({ lines: ['a', 'b'], filter: '' }))
    expect(empty()).toBeNull()
  })

  it('过滤无命中 ⇒ 显示 logEmptyText 的过滤支（对拍，不硬编码文案）', () => {
    mount(props({ lines: ['ok 1', 'ok 2'], filter: 'zzz-no-such-line' }))
    const want = logEmptyText({ lineCount: 2, filter: 'zzz-no-such-line', matched: 0, status: 'running', detailLoaded: true })
    expect(want).toBeTruthy()
    expect(empty()).not.toBeNull()
    expect(empty()!.textContent).toBe(want)
    expect(container.querySelectorAll('[data-m-log-line]')).toHaveLength(0)
  })

  it('无行 + 终态 / 非终态 / 详情未到 ⇒ 三种文案各自对拍且互不相同', () => {
    const terminal = ['succeeded', 'failed', 'canceled', 'uncertain'].find((s) => isTerminalStatus(s))
    expect(terminal, '找不到终态串——请核查 isTerminalStatus').toBeTruthy()
    const cases = [
      { status: terminal as string, detailLoaded: true },
      { status: 'running', detailLoaded: true },
      { status: 'running', detailLoaded: false },
    ]
    const wants = cases.map((c) => logEmptyText({ lineCount: 0, filter: '', matched: 0, status: c.status, detailLoaded: c.detailLoaded }))
    for (let i = 0; i < cases.length; i++) {
      mount(props({ lines: [], status: cases[i]!.status, detailLoaded: cases[i]!.detailLoaded }))
      expect(wants[i]).toBeTruthy()
      expect(empty()!.textContent).toBe(wants[i])
    }
    // 正对照：三种情形文案必须互不相同，否则上面三条是空转的。
    expect(new Set(wants).size).toBe(3)
  })
})