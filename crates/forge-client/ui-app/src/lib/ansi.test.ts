import { describe, expect, it } from 'vitest'
import { ansiToHtml, highlightAnsiHtml, newSgrState } from './ansi'

/**
 * ANSI(SGR) 解析。
 *
 * 三条不变量都有回归现场：
 * ① 跨帧状态延续（帧边界即状态边界曾是一次真实回归）；
 * ② 不认识的转义必须整个跳过（否则渲染成 `[2J` / `]8;;url` 这种可见垃圾）；
 * ③ 高亮只改文本节点、不重解析 ANSI、不跨 span 改样式。
 */
describe('ansiToHtml', () => {
  it('基础颜色映射', () => {
    // ⚠️ 样式串里**没有**结尾分号（`color:#ef4444`）——这是旧实现的形态，逐字保留。
    expect(ansiToHtml('\x1b[31mred\x1b[0m')).toBe('<span style="color:#ef4444">red</span>')
    expect(ansiToHtml('plain')).toBe('plain')
  })

  it('粗体 + 颜色 + 重置', () => {
    expect(ansiToHtml('\x1b[1;32mgreen bold\x1b[22m')).toBe('<span style="font-weight:600;color:#22c55e">green bold</span>')
  })

  it('🔴 跨帧状态延续（传 st 时终态写回）', () => {
    const st = newSgrState()
    // 第一行以「开红色」结尾、没有重置
    expect(ansiToHtml('\x1b[31mfirst', st)).toBe('<span style="color:#ef4444">first</span>')
    // 第二行没有颜色前缀，必须**仍然是红的**
    expect(ansiToHtml('second', st)).toBe('<span style="color:#ef4444">second</span>')
    // 不传 st 的独立渲染点（如概览尾部）不受任何持久状态影响
    expect(ansiToHtml('third')).toBe('third')
  })

  it('🔴 不认识的 CSI 序列整个跳过（不落成可见垃圾）', () => {
    expect(ansiToHtml('\x1b[2Jcleared')).toBe('cleared')
    expect(ansiToHtml('a\x1b[?25lb')).toBe('ab')
  })

  it('OSC 超链接序列整个跳过（BEL 与 ST 两种结束符）', () => {
    // 🔴 这条是本次迁移**有意偏离旧实现**的唯一一处：旧写法会吃掉 OSC 之后的第一个字符
    // （`\x1b]8;;url\x07text` → `ext`）。修法与理由见 ansi.ts 里 `i = j - 1` 那段注释。
    expect(ansiToHtml('\x1b]8;;http://x\x07text')).toBe('text')
    expect(ansiToHtml('\x1b]8;;http://x\x1b\\text')).toBe('text')
    // 没有终止符的截断 OSC：丢弃剩余，不落垃圾、也不越界。
    expect(ansiToHtml('a\x1b]8;;http://x')).toBe('a')
  })

  it('截断在流尾部的转义序列：丢弃剩余，不落垃圾', () => {
    expect(ansiToHtml('ok\x1b[3')).toBe('ok')
  })

  it('其它转义（ESC + 单字符）整体跳过', () => {
    expect(ansiToHtml('\x1b(Btext')).toBe('text')
  })

  it('HTML 转义（日志内容来自构建输出，绝不能当 HTML 注入）', () => {
    expect(ansiToHtml('<img src=x onerror=alert(1)>')).toBe('&lt;img src=x onerror=alert(1)&gt;')
  })

  it('计数只为 ?selftest=render 存在——每次调用 +1', async () => {
    const { ansiStats } = await import('./ansi')
    const before = ansiStats.calls
    ansiToHtml('x')
    expect(ansiStats.calls).toBe(before + 1)
  })
})

describe('highlightAnsiHtml', () => {
  it('空过滤词原样返回（不解析 DOM）', () => {
    const html = '<span style="color:#ef4444;">red</span>'
    expect(highlightAnsiHtml(html, '')).toBe(html)
  })

  it('命中包 <mark>，且不破坏原有 span', () => {
    const html = '<span style="color:#ef4444;">error happened</span>'
    const out = highlightAnsiHtml(html, 'error')
    expect(out).toContain('<mark>error</mark>')
    expect(out).toContain('color:#ef4444;')
  })

  it('大小写不敏感', () => {
    expect(highlightAnsiHtml('ERROR', 'error')).toContain('<mark>ERROR</mark>')
  })

  it('多次命中全部标记', () => {
    const out = highlightAnsiHtml('a b a b a', 'a')
    expect(out.match(/<mark>/g)?.length).toBe(3)
  })

  it('无命中 → 内容不变', () => {
    expect(highlightAnsiHtml('hello', 'zzz')).toBe('hello')
  })
})
