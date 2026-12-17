import { act, type ReactNode } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, describe, expect, it } from 'vitest'
import { ToastM } from '@/mobile/ToastM'

/**
 * M10 · toast（14 号 §五 5.10）。
 *
 * 判据挑的是**这条组件唯一能错的地方**：它在两种状态下都得留在 DOM 里（淡出要元素存在），
 * 而"可见与否"必须以**语义属性**给出（`data-state`），不能只体现在 `opacity` 上
 * ——只断言透明度的判据会在改配色/改过渡时静默失去判别力（约定 ③）。
 */

;(globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT: boolean }).IS_REACT_ACT_ENVIRONMENT = true

let container: HTMLDivElement | null = null
let root: Root | null = null

function render(node: ReactNode) {
  container = document.createElement('div')
  document.body.appendChild(container)
  root = createRoot(container)
  act(() => {
    root!.render(node)
  })
}

afterEach(() => {
  if (root) act(() => root!.unmount())
  container?.remove()
  container = null
  root = null
})

const toast = (): HTMLElement => {
  const el = document.getElementById('m-toast')
  if (!el) throw new Error('找不到 #m-toast')
  return el
}

describe('ToastM', () => {
  it('文案原样渲染，且读屏能听到（role=status + aria-live）', () => {
    render(<ToastM text="已复制命令" visible />)
    const el = toast()
    expect(el.textContent).toBe('已复制命令')
    // 这两条不是装饰：toast 是**唯一的**失败/成功反馈出口（写操作的结果只从这里说），
    // 丢了它读屏用户就完全收不到反馈，而屏幕上一切正常。
    expect(el.getAttribute('role')).toBe('status')
    expect(el.getAttribute('aria-live')).toBe('polite')
  })

  it('🔴 两种状态都留在 DOM 里 —— 淡出需要元素在过渡期间存在', () => {
    render(<ToastM text="发起失败" visible={false} />)
    // 不可见时**不是卸载**（卸载就没有 opacity/translateY 过渡，只会"啪"地消失）。
    expect(document.getElementById('m-toast'), '不可见时也要在 DOM 里').toBeTruthy()
    expect(toast().getAttribute('data-state')).toBe('hidden')
    act(() => {
      root!.render(<ToastM text="发起失败" visible />)
    })
    expect(toast().getAttribute('data-state')).toBe('visible')
  })

  it('文案跟着 props 变（防"只渲染第一次"的那种实现）', () => {
    render(<ToastM text="第一条" visible />)
    expect(toast().textContent).toBe('第一条')
    act(() => {
      root!.render(<ToastM text="第二条" visible />)
    })
    expect(toast().textContent).toBe('第二条')
  })

  it('位置 = 操作栏上方 + 安全区（§5.10 逐字：`bottom: calc(72px + safe-area)`）', () => {
    render(<ToastM text="x" visible />)
    const bottom = toast().style.bottom
    expect(bottom).toContain('72px')
    // 🔴 安全区**归本组件**：外壳的 `#m-actions` 槽位不再垫一份，否则刘海屏上叠加两次
    // （普通模拟器看不出来——两份数值恰好都等于安全区高度）。这条断言就是那份归属的钉子。
    expect(bottom).toContain('safe-area-inset-bottom')
  })

  it('🔴 两态的**外表**必须不同（`opacity` + `translateY`）——只钉 `data-state` 会漏掉这一半', () => {
    // 这条是被 mutation 逼出来的：把类串写死成「永远可见」时，`data-state` 那几条**全绿**
    // （§118：换一个同样说得通的实现，测试拦不住）。而它是个真缺陷——toast 会**永远挂着**，
    // 用户每看一眼都在读一条已经过期的提示。
    // ⚠️ 这里断言 class 不违反约定 ③：§5.10 逐字给了淡出的做法（`opacity` + `translateY(6px)`），
    // 所以这对类是**设计值**而不是"表现细节"；`data-state` 另有一条管语义。
    render(<ToastM text="x" visible={false} />)
    const hidden = toast().className
    expect(hidden).toContain('opacity-0')
    expect(hidden).not.toContain('opacity-100')
    act(() => {
      root!.render(<ToastM text="x" visible />)
    })
    const shown = toast().className
    expect(shown).toContain('opacity-100')
    expect(shown).not.toContain('opacity-0')
  })

  it('🔴 是**整条**不是贴合内容的小胶囊（设计稿 `:262` 的 `left:14px;right:14px`）', () => {
    render(<ToastM text="x" visible />)
    const el = toast()
    // ⚠️ 这里断言的是**类名**（`inset-x-[14px]` ⇒ 左右各内缩 14px），不是渲染宽度：
    // jsdom 没有样式表，`style.left` 与 `getComputedStyle` 都拿不到 Tailwind 的结果
    // ——第一版我就那么写了，跑出来 `expected '' to be '14px'`。
    // **渲染宽度（期望 390-28=362）只能在真浏览器里量**，已用探针单独验过。
    expect(el.className, '左右各内缩 14px（整条）').toContain('inset-x-[14px]')
    // 反向钉：旧写法（贴合内容 + 居中）必须不再出现，否则它会悄悄回来。
    expect(el.className).not.toContain('w-fit')
    expect(el.className).not.toContain('mx-auto')
  })

  it('其余规格逐条对齐设计稿 `:262`（圆角/内边距/字号/层级/居中）', () => {
    render(<ToastM text="x" visible />)
    const cls = toast().className
    expect(cls, 'border-radius:10px').toContain('rounded-[10px]')
    expect(cls, 'padding:10px 14px').toContain('py-2.5')
    expect(cls, 'padding:10px 14px').toContain('px-3.5')
    expect(cls, 'font-size:13px').toContain('text-[13px]')
    expect(cls, 'text-align:center').toContain('text-center')
    // z-index:60 **必须高于**全屏日志(40)与两个弹层——被压住就是"提示看不见"。
    expect(cls, 'z-index:60').toContain('z-[60]')
    expect(cls, 'transition:all .15s').toContain('duration-150')
  })

  it('前景/背景反色（断言的是 token 对，不是像素值）', () => {
    render(<ToastM text="x" visible />)
    const cls = toast().className
    // 用 token 而不是写死色值：换主题时它仍然成立，而"有人改成一个写死的颜色"会红。
    expect(cls).toContain('bg-foreground')
    expect(cls).toContain('text-background')
  })
})
