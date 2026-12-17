/**
 * 最小 ANSI(SGR) 解析器：Gradle / xcodebuild 的输出带颜色，只处理 `\x1b[…m`。
 *
 * 逐字搬自旧页面 `ui/index.html`。两条不变量（都是被真实回归打出来的）：
 * ① **跨帧状态延续**：`ansiToHtml(s, st)` 的 `st` 是持久 SGR 终态——一行以
 *    `\x1b[31m` 结尾、下一行没颜色前缀时，第二行必须仍是红的。帧边界即状态边界
 *    曾经是一次真实回归（同一段日志裁剪前后渲染结果不同）。
 * ② **不认识的转义也必须整个跳过**（`\x1b[2J` 清屏、`\x1b]8;;url\x1b\\` 超链接），
 *    否则会渲染成 `[2J`、`]8;;url` 这种可见垃圾。
 */

import { esc } from './format'

/** SGR 前景色表（30-37 标准色 / 90-97 亮色）。 */
const SGR: Record<number, string> = {
  30: '#6b7280', 31: '#ef4444', 32: '#22c55e', 33: '#eab308', 34: '#3b82f6', 35: '#a855f7', 36: '#14b8a6', 37: '#d4d4d8',
  90: '#9ca3af', 91: '#f87171', 92: '#4ade80', 93: '#facc15', 94: '#60a5fa', 95: '#c084fc', 96: '#2dd4bf', 97: '#f4f4f5',
}

/** 跨帧携带的 SGR 终态（{bold, fg}）。 */
export interface SgrState {
  bold: boolean
  fg: string | null
}

export function newSgrState(): SgrState {
  return { bold: false, fg: null }
}

/**
 * 调用计数——**只为 `?selftest=render` 的判据存在**（判据是「解析次数必须 O(帧数)、
 * 不是 O(行数)」）。旧页面靠运行时替换函数引用来计数；模块化之后直接放在函数体内，
 * 成本是一次自增，且不会因为某条调用路径绕过 patch 而漏计（那正是计数探针会失效的方向）。
 */
export const ansiStats = { calls: 0 }

/**
 * 把一行原始日志转成带色 HTML。
 * @param st 传了就把终态写回它（持久路径）；不传则从零开始、不影响任何持久状态
 *           （概览尾部等独立渲染点用这种）。
 */
export function ansiToHtml(s: string, st?: SgrState): string {
  ansiStats.calls++
  let out = ''
  let bold = st ? st.bold : false
  let fg: string | null = st ? st.fg : null
  let cur = ''
  const flush = () => {
    if (!cur) return
    const style = (bold ? 'font-weight:600;' : '') + (fg ? `color:${fg}` : '')
    out += style ? `<span style="${style}">${esc(cur)}</span>` : esc(cur)
    cur = ''
  }
  for (let i = 0; i < s.length; i++) {
    if (s[i] === '\x1b') {
      if (s[i + 1] === '[') {
        // CSI：参数字节后必有终止字节 0x40–0x7E——不认识的序列也必须整个跳过。
        let j = i + 2
        while (j < s.length && !(s[j] >= '@' && s[j] <= '~')) j++
        if (j < s.length) {
          if (s[j] === 'm') {
            flush()
            for (const c of s.slice(i + 2, j).split(';')) {
              const n = Number(c || 0)
              if (n === 0) {
                bold = false
                fg = null
              } else if (n === 1) bold = true
              else if (n === 22) bold = false
              else if (SGR[n]) fg = SGR[n]
            }
          }
          i = j
          continue
        }
        // 截断的序列（流尾部）：丢弃剩余，不落成可见垃圾。
        break
      }
      if (s[i + 1] === ']') {
        // OSC（`\x1b]8;;url\x1b\\` 超链接等）：BEL(\x07) 或 ST(\x1b\\) 结束。
        let j = i + 2
        while (j < s.length) {
          if (s[j] === '\x07') {
            j++
            break
          }
          if (s[j] === '\x1b' && s[j + 1] === '\\') {
            j += 2
            break
          }
          j++
        }
        // 🔴 `j - 1` 而不是 `j`：与 CSI 分支不同，这里的 `j` 已经**越过**终止符，
        // 循环尾部的 `i++` 会再跳一格 ⇒ 原样（旧页面的写法）会**吃掉 OSC 后面的
        // 第一个字符**（`\x1b]8;;url\x07text` 渲染成 `ext`）。
        // 这是本次迁移**有意偏离旧实现**的唯一一处，原因是它是一处确定的缺陷而不是
        // 行为约定：迁移前把它逐字搬过来时，`ansi.test.ts` 的 OSC 用例当场红了。
        i = j - 1
        continue
      }
      // 其它转义（`\x1b(B` 字符集等）：ESC + 单字符整体跳过。
      i += 2
      continue
    }
    cur += s[i]
  }
  flush()
  // 终态写回（只在传了 st 的持久路径）——跨帧/跨裁剪的颜色状态由此延续。
  if (st) {
    st.bold = bold
    st.fg = fg
  }
  return out
}

/**
 * 在**已带 ANSI span 的 HTML** 里给匹配文本包 `<mark>`。
 *
 * 走 DOM TreeWalker 只改文本节点，不重解析 ANSI、不跨 span 改样式（manager 的 AnsiLine
 * 同一个交互原则）。只在过滤输入变化时调用（用户低频操作）。
 */
export function highlightAnsiHtml(html: string, needle: string): string {
  if (!needle) return html
  const template = document.createElement('template')
  template.innerHTML = html
  const walker = document.createTreeWalker(template.content, NodeFilter.SHOW_TEXT)
  const nodes: Text[] = []
  while (walker.nextNode()) nodes.push(walker.currentNode as Text)
  const lowerNeedle = needle.toLowerCase()
  for (const node of nodes) {
    const text = node.textContent || ''
    const lower = text.toLowerCase()
    let at = lower.indexOf(lowerNeedle)
    if (at < 0) continue
    const frag = document.createDocumentFragment()
    let from = 0
    while (at >= 0) {
      frag.append(text.slice(from, at))
      const mark = document.createElement('mark')
      mark.textContent = text.slice(at, at + needle.length)
      frag.append(mark)
      from = at + needle.length
      at = lower.indexOf(lowerNeedle, from)
    }
    frag.append(text.slice(from))
    node.replaceWith(frag)
  }
  return template.innerHTML
}
