import { describe, expect, it } from 'vitest'
import { ansiToHtml } from './ansi'
import { decorateLogLine, firstErrorLineIndex, isErrorLine, isSuccessLine, warningWord, LOG_COLORS } from './log-color'

/**
 * 按行着色的单测。规则表来自 13 号「日志着色规则」，**两条反例是硬要求**：
 * ① 有 ANSI 的行不被覆盖；② 警告行只有那个词变色。
 */

describe('🔴 反例① 有 ANSI 颜色的行不被覆盖', () => {
  it('原始行自带转义 ⇒ kind=ansi、不加任何内联样式', () => {
    const d = decorateLogLine('\x1b[31mFAILURE: 红字是工具给的\x1b[0m')
    expect(d.kind).toBe('ansi')
    expect(d.style).toBe('')
    expect(d.paint).toBeNull()
  })

  it('🔴 这一行自己没有转义、但颜色是从上一行延续下来的（SGR 跨行携带）⇒ 同样不覆盖', () => {
    // 只看原始行判断不出来：`ansiToHtml` 的 SGR 状态跨行携带，渲染结果里才有 `style="color:`。
    // 这正是不覆盖判据要同时看 raw 与 renderedHtml 的原因。
    const raw = 'BUILD FAILED' // 命中我们的错误规则，但工具已经给它上了色
    expect(decorateLogLine(raw, 'BUILD FAILED').kind).toBe('error')
    expect(decorateLogLine(raw, '<span style="color:#ef4444">BUILD FAILED</span>').kind).toBe('ansi')
  })

  it('只有加粗（没有 color:）的渲染结果**不算**有颜色，着色照常生效', () => {
    const d = decorateLogLine('BUILD FAILED', '<span style="font-weight:600;">BUILD FAILED</span>')
    expect(d.kind).toBe('error')
  })

  it('🔴 正文里**字面出现** `color:` 不算「这行有颜色」（D3-F3：判据是 `style="color:`）', () => {
    // 日志正文里出现 "color:" 太正常了（grep 输出、配置片段、报错原文）。若判据写成裸的
    // `color:`，这种普通行会被误判成"工具已经上过色" ⇒ **整行不着色**，而且什么都不响。
    //
    // 🔴🔴 **第二个参数必须传真实的渲染结果**（reviewer 抓到的：初版只传了一个参数，
    // 缺省成空串，而空串在任何实现下都不含 `color:` ⇒ 断言恒为真、**零判别力**——
    // 把判据改回旧的裸 `color:` 这条用例照样绿，等于没守）。
    // 用生产同一条路 `ansiToHtml(raw)`：普通行渲染出来就是**转义过的纯文本**，
    // 里面**有**字面的 `color:`、但**没有** `style="color:` ——正是这条用例要区分的两种情况。
    const raw = 'BUILD FAILED — see color: red in the config'
    const rendered = ansiToHtml(raw)
    expect(rendered, '自证：渲染结果里确实含字面 color:（否则这条用例又是空的）').toContain('color:')
    expect(rendered, '自证：渲染结果里**不含** style="color:').not.toContain('style="color:')
    expect(decorateLogLine(raw, rendered).kind, '它就该按错误行着色').toBe('error')
    // 同样带渲染结果的第二例：不是错误行、只是正文里有 "color:"
    const plain = 'gradle -Dcolor: blue'
    expect(decorateLogLine(plain, ansiToHtml(plain)).kind).toBe('plain')
    // ⚠️ 这里**刻意不重复断**"渲染结果里带 `style="color:` 时仍认作 ansi"——那是
    // 上面「跨行延续」那条用例的 target，加在这里只是把同一件事测两遍（§㊸），
    // 而且会让那一条 mutation 从"恰好红 1 条"变成红 2 条，把判别力搞模糊。
  })
})

describe('🔴 反例② 警告行只把词染黄、整行不上色', () => {
  it('`w: ` 行首 ⇒ 整行样式为空、只交出 `w:` 这个词', () => {
    const d = decorateLogLine('w: HomeViewModel.kt:88 unused variable')
    expect(d.kind).toBe('warning')
    expect(d.style, '整行不许上色（806 行警告会把 6 行错误淹没）').toBe('')
    expect(d.paint).toBe('w:')
  })

  it('`: warning:` ⇒ 只交出 `warning:` 这个词', () => {
    const d = decorateLogLine('main.swift:12: warning: unused variable')
    expect(d.kind).toBe('warning')
    expect(d.style).toBe('')
    expect(d.paint).toBe('warning:')
  })

  it('反例的对照：同样命中的错误行是**整行**上色（证明"不上色"不是没生效）', () => {
    const d = decorateLogLine('main.swift:12: error: cannot find in scope')
    expect(d.kind).toBe('error')
    expect(d.style).toBe(`color:${LOG_COLORS.error};background:${LOG_COLORS.errorBg};border-radius:2px`)
  })

  it('`warnings:` 这种词不算警告行（`: warning:` 需要冒号加空格这个形状）', () => {
    expect(warningWord('Compiled with warnings: 3')).toBeNull()
    expect(decorateLogLine('Compiled with warnings: 3').kind).toBe('plain')
  })
})

describe('规则表逐条', () => {
  it('`[forge]` 行整行蓝', () => {
    const d = decorateLogLine('[forge] sync: mode=incremental bytes=1.6 MB')
    expect(d.kind).toBe('forge')
    expect(d.style).toBe(`color:${LOG_COLORS.forge}`)
  })

  it('错误行的六种形态都命中整行红 + 浅红底', () => {
    const cases = [
      'e: unresolved reference: BadgeRepository',
      'HomeViewModel.kt:88: error: unresolved reference',
      'FAILURE: Build failed with an exception.',
      'BUILD FAILED in 3s',
      '** BUILD FAILED **',
      '** ARCHIVE FAILED **',
    ]
    for (const raw of cases) {
      const d = decorateLogLine(raw)
      expect(d.kind, raw).toBe('error')
      expect(d.style, raw).toContain(LOG_COLORS.error)
      expect(d.style, raw).toContain(LOG_COLORS.errorBg)
    }
  })

  it('成功行的三种形态都命中整行绿', () => {
    for (const raw of ['BUILD SUCCESSFUL in 12s', '** BUILD SUCCEEDED **', '** ARCHIVE SUCCEEDED **']) {
      const d = decorateLogLine(raw)
      expect(d.kind, raw).toBe('success')
      expect(d.style).toBe(`color:${LOG_COLORS.success}`)
    }
  })

  it('普通行不加任何样式（用 .log 自己的 --log-fg）', () => {
    const d = decorateLogLine('    at java.base/java.lang.Thread.run(Thread.java:840)')
    expect(d.kind).toBe('plain')
    expect(d.style).toBe('')
    expect(d.paint).toBeNull()
  })

  it('判据函数可直接单测（`跳到错误行` 用的是同一个 isErrorLine）', () => {
    expect(isErrorLine('e: x')).toBe(true)
    expect(isErrorLine('BUILD SUCCESSFUL')).toBe(false)
    expect(isSuccessLine('BUILD SUCCESSFUL')).toBe(true)
    expect(isSuccessLine('BUILD FAILED')).toBe(false)
  })

  it('🔴 Q3：`[stdout] error:` / `[stdout] warning:` 也要被认（宿主 runner 的转发前缀）', () => {
    // 13 号规则原文只写了 `: error:`，而 runner 转发容器输出时会加 `[stdout]` 前缀 ⇒
    // `[stdout] error: Unable to load…` 这类真错误行**一行都不上色**（visual-qa 实证）。
    // team-lead 2026-09-12 裁定 Q3：扩规则覆盖它。
    const err = decorateLogLine('[stdout] error: Unable to load contents of file list')
    expect(err.kind, '宿主转发的错误行必须整行红').toBe('error')

    const warn = decorateLogLine('[stdout] warning: Run script build phase will be run during every build')
    expect(warn.kind).toBe('warning')
    expect(warn.paint, '只染 `warning:` 这个词').toBe('warning:')
    expect(warn.style, '整行不上色').toBe('')
  })

  it('⚠️ `e: ` 的判据是**行首**：带缩进的 `e:` 不算错误行（照规则表原文）', () => {
    expect(isErrorLine('   e: foo')).toBe(false)
    expect(decorateLogLine('   e: foo').kind).toBe('plain')
  })

  it('🔴 Q3 第二次：宿主前缀换成 `[HH:MM:SS] ` 之后，错误/警告行仍必须被认', () => {
    // 2026-09-15 runner 按用户要求**去掉了 `[stdout]` 标签、改打本地时间戳**
    // （crates/forge-runner/src/exec/logs.rs::format_timestamp_prefix）。于是上面那条
    // `[stdout] error:` 字面量规则对新日志**一行都不命中**——同一形状的缺陷（真错误行整批
    // 不上色），只换了个前缀的样子。修法不再是往里补第二条字面量，而是先剥前缀令牌、再判
    // 正文（见 log-color.ts 的 stripLogPrefix）。
    const err = decorateLogLine('[14:32:08] error: Unable to load contents of file list')
    expect(err.kind, '新格式下的错误行必须整行红').toBe('error')

    const warn = decorateLogLine('[14:32:08] warning: Run script build phase will be run during every build')
    expect(warn.kind).toBe('warning')
    expect(warn.paint, '只染 `warning:` 这个词').toBe('warning:')
    expect(warn.style, '整行不上色').toBe('')

    // 旧格式（09-15 之前落盘的历史日志）必须仍然被认 —— 剥前缀那条路对两种前缀都成立。
    expect(decorateLogLine('[stdout] error: x').kind).toBe('error')
    expect(decorateLogLine('[stderr] warning: y').kind).toBe('warning')

    // 不带任何前缀的行首 `error:` / `warning:`：剥前缀是空操作，规则同样命中。这一档在
    // 时间戳出现之前**没有过**（09-12 只补了 `[stdout] error:` 字面量），是本次顺带覆盖的
    // 真实缺口：`error: …` 打头的行本来就不该看是谁加的宿主前缀才决定要不要染红。
    expect(decorateLogLine('error: something went wrong').kind).toBe('error')
    expect(warningWord('warning: deprecated API')).toBe('warning:')
  })

  it('剥前缀只作用于**行首令牌**，不吃正文里的同形文本', () => {
    // 反证：如果剥前缀写成 `raw.replace(/\[.*?\] /, '')` 之类不锚定的形式，
    // `[forge] [12:00:00] x` 与普通行都会被改写，判据跟着漂。这里钉住"只剥行首那一个"。
    expect(isErrorLine('[14:32:08] [stdout] error: nested')).toBe(true)
    // 行中间的 `[HH:MM:SS] ` 不是前缀 ⇒ 正文行首仍是 `[`，不因它变成错误行。
    expect(isErrorLine('foo [14:32:08] error: bar')).toBe(false)
    expect(isErrorLine('[14:32:08]error: no-space-after-bracket')).toBe(false)
  })

  it('🔴 行首判据（`e: ` / `w: `）也必须判正文——这是最容易被漏掉的一半', () => {
    // `e: ` / `w: ` 是 **Kotlin 编译器的错误/警告行格式**，只按**行首**匹配（不是 `includes`）。
    // 它们跟容器 stdout 出来必然带时间戳前缀 ⇒ 判 `raw` 的话，**每条 Kotlin 编译错误/警告都会
    // 静默失去颜色**；而 `: error:` 那类是 `includes`、不受影响，所以自测时"大部分规则还好好的"
    // 会让人以为没问题（2026-09-16 复查时点出的漏改）。
    expect(isErrorLine('[14:32:08] e: /app/src/Main.kt:12:5 Unresolved reference: foo')).toBe(true)
    expect(decorateLogLine('[14:32:08] e: Unresolved reference: foo').kind).toBe('error')

    expect(warningWord('[14:32:08] w: /app/src/Main.kt:3:9 Parameter never used')).toBe('w:')
    const warn = decorateLogLine('[14:32:08] w: Parameter never used')
    expect(warn.kind).toBe('warning')
    expect(warn.paint, '只染 `w:` 这个词').toBe('w:')

    // 反例（判据本身没被放松）：缩进的 `e: ` 仍不算错误行、`e:` 后缺空格也不算。
    expect(isErrorLine('[14:32:08]    e: foo')).toBe(false)
    expect(isErrorLine('[14:32:08] e:foo')).toBe(false)
  })

  it('`[forge]` 行：带不带时间戳都要认', () => {
    // 无前缀那条对着**旧**日志（2026-09-15 前落盘）；带前缀那条是**今天**的形态——
    // 时间戳加在 runner 的唯一写入口 `JobLog::append` 上，`[forge]` 行不例外（2026-09-16 起）。
    expect(decorateLogLine('[forge] 计划全部 8 步成功，开始收集产物').kind).toBe('forge')
    expect(decorateLogLine('[14:32:08] [forge] 计划全部 8 步成功').kind).toBe('forge')
  })
})

describe('优先级：ANSI > [forge] > 错误 > 警告 > 成功', () => {
  it('同一行同时像错误和警告 ⇒ 取错误（更严重的那条）', () => {
    const d = decorateLogLine('w: something: error: boom')
    expect(d.kind).toBe('error')
  })

  it('`[forge]` 行里含 BUILD FAILED ⇒ 仍按 forge 行处理（runner 的提示不当构建错误）', () => {
    const d = decorateLogLine('[forge] BUILD FAILED in previous step')
    expect(d.kind).toBe('forge')
  })

  it('同时含 BUILD SUCCEEDED 与 `: error:` ⇒ 错误优先', () => {
    expect(decorateLogLine('BUILD SUCCEEDED but main.swift:1: error: x').kind).toBe('error')
  })
})

describe('firstErrorLineIndex（跳到错误行）', () => {
  it('返回第一条错误行的下标', () => {
    const lines = ['w: warning', 'plain', 'main.swift:1: error: nope', 'e: another']
    expect(firstErrorLineIndex(lines)).toBe(2)
  })

  it('没有错误行 ⇒ null（调用方要给提示与路径，不能退化成跳到第 0 行）', () => {
    expect(firstErrorLineIndex(['w: a', 'BUILD SUCCESSFUL'])).toBeNull()
    expect(firstErrorLineIndex([])).toBeNull()
  })
})
