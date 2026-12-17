// manager/web/src/lib/safe-internal-path.test.ts
//
// 🔴 判据是**三条**，各自独立、缺一不可（第三轮更正，2026-09-10 reviewer 终审）：
// 1. 去掉前缀要求（`startsWith('/')`）⇒「同源但语义是垃圾」的那批输入
//    （`https:evil.com` / `evil.com` / `not-a-path` / `..` / `.` / 纯空白）必须变红。
// 2. 去掉同源要求（`parsed.origin === origin`）⇒ `/\evil.com`、`//evil.com` 这类
//    "以 `/` 开头、解析后却跨源"的开放重定向绕过必须变红（这是本文件最初要修的洞）。
// 3. 去掉"返回值不以 `//` 开头"这条 ⇒ `/..\/evil.com` 这类"同源、但返回值是协议相对
//    写法"的输入必须变红——这条挡的不是"跨源"（`origin` 检查确实通过了），是"这个返回
//    字符串换个消费方会被重新解释成跨源"（reviewer 端到端证实：裸 `<a href>` 会被带飞）。
// 三次 mutation 各自的原始输出见汇报，不写进这个文件（避免测试文件自带一份"错误实现"
// 污染静态分析/覆盖率）。

import { describe, expect, test } from 'vitest'
import { resolveSameOriginPath } from './safe-internal-path.ts'

const ORIGIN = 'https://forge.example.com'
const FALLBACK = '/jobs'

describe('resolveSameOriginPath', () => {
  test('正常相对路径原样放行（含 query）', () => {
    expect(resolveSameOriginPath('/jobs?status=failed&page=2', ORIGIN, FALLBACK)).toBe('/jobs?status=failed&page=2')
  })

  test('🔴 反证：朴素 startsWith 实现会放过 //evil.com——本函数必须挡住', () => {
    // 这条本身也是原实现"看起来对"的那一半：`.startsWith('/')` 为真，
    // 但朴素实现里第二个条件 `!startsWith('//')` 会挡住它——它没被 reviewer 点名绕过，
    // 放在这里当基线对照，证明本函数至少不比朴素实现差。
    expect(resolveSameOriginPath('//evil.com', ORIGIN, FALLBACK)).toBe(FALLBACK)
  })

  test('🔴 核心绕过：/\\evil.com（字面反斜杠）——朴素 startsWith 实现会放行，本函数必须挡住', () => {
    // .startsWith('/') === true, .startsWith('//') === false（第二个字符是 \ 不是 /）
    // ⇒ 朴素实现的两个条件都满足，判定"合法"。WHATWG URL 解析器把 \ 当 / 处理，
    // 实际会跳到 https://evil.com。
    expect(resolveSameOriginPath('/\\evil.com', ORIGIN, FALLBACK)).toBe(FALLBACK)
  })

  test('双反斜杠变体 /\\\\evil.com 同样必须挡住', () => {
    expect(resolveSameOriginPath('/\\\\evil.com', ORIGIN, FALLBACK)).toBe(FALLBACK)
  })

  test('完整跨源 URL（https://evil.com）必须挡住', () => {
    expect(resolveSameOriginPath('https://evil.com', ORIGIN, FALLBACK)).toBe(FALLBACK)
  })

  test('协议相对但换成 http（http://evil.com）必须挡住', () => {
    expect(resolveSameOriginPath('http://evil.com', ORIGIN, FALLBACK)).toBe(FALLBACK)
  })

  test('javascript: 伪协议必须挡住（不能拿去执行脚本）', () => {
    expect(resolveSameOriginPath('javascript:alert(1)', ORIGIN, FALLBACK)).toBe(FALLBACK)
  })

  test('data: 伪协议必须挡住', () => {
    expect(resolveSameOriginPath('data:text/html,<script>alert(1)</script>', ORIGIN, FALLBACK)).toBe(FALLBACK)
  })

  test('带 tab/换行的路径：WHATWG 解析器会剥掉这些字符，剥完仍同源则放行（剥完後就是普通相对路径）', () => {
    // \t \n \r 是 WHATWG URL 规范里明确要剥掉的"C0 control or space"里的一类（ASCII tab/newline）；
    // 剥完之后 `/jobs\t` 变成 `/jobs`，同源，应该放行——这条钉住的是"剥完之后还要再判一次同源"，
    // 不是"含控制字符就无条件拒绝"。
    expect(resolveSameOriginPath('/jobs\t', ORIGIN, FALLBACK)).toBe('/jobs')
  })

  test('🔴 带 tab 的跨源绕过——这是 reviewer 四轮真 Chromium 对照后确认的真正端到端载体', () => {
    // 反斜杠（/\evil.com）在到达 pushState 之前会被 react-router 自己的
    // `removeDoubleSlashes`（joinPaths 内部）压成 /evil.com，**没有真的打穿**；
    // tab/newline 不在那个正则的字符类里，原样穿过 react-router，到浏览器 WHATWG 解析层
    // 才被剥掉、等价于 //evil.com——端到端实测 `page.url()` 真的变成 evil.com、
    // evil.com 收到 1 条真实请求。见 safe-internal-path.ts 模块头的完整机制说明。
    expect(resolveSameOriginPath('/\t/evil.com', ORIGIN, FALLBACK)).toBe(FALLBACK)
  })

  test('带换行的跨源绕过——reviewer 复测确认与 tab 同样打穿，不是偶然', () => {
    expect(resolveSameOriginPath('/\n/evil.com', ORIGIN, FALLBACK)).toBe(FALLBACK)
  })

  test('URL 编码的 //（%2F%2Fevil.com）不会被解码成协议相对——本身就还是相对路径，放行', () => {
    // %2F 是路径分量里的普通字符，不会被 URL 解析器当成 path separator 解码，所以这条不是
    // 绕过——顺带钉住"编码不会被这个函数意外解码执行"这件事本身也不出错。
    expect(resolveSameOriginPath('/%2F%2Fevil.com', ORIGIN, FALLBACK)).toBe('/%2F%2Fevil.com')
  })

  test('非字符串（数字/对象/数组）一律 fallback', () => {
    expect(resolveSameOriginPath(42, ORIGIN, FALLBACK)).toBe(FALLBACK)
    expect(resolveSameOriginPath({ from: '/jobs' }, ORIGIN, FALLBACK)).toBe(FALLBACK)
    expect(resolveSameOriginPath(['/jobs'], ORIGIN, FALLBACK)).toBe(FALLBACK)
  })

  test('undefined / null 一律 fallback', () => {
    expect(resolveSameOriginPath(undefined, ORIGIN, FALLBACK)).toBe(FALLBACK)
    expect(resolveSameOriginPath(null, ORIGIN, FALLBACK)).toBe(FALLBACK)
  })

  test('空字符串 fallback（不是把 "" 解析成当前页）', () => {
    expect(resolveSameOriginPath('', ORIGIN, FALLBACK)).toBe(FALLBACK)
  })

  test('相对路径带 hash 一并保留', () => {
    expect(resolveSameOriginPath('/jobs?status=failed#top', ORIGIN, FALLBACK)).toBe('/jobs?status=failed#top')
  })

  test('🔴 组合判据②：同源的完整绝对 URL 现在也被拒（不以 / 开头）——这是有意的行为收紧，理由见模块头', () => {
    // 上一版这里是"放行、返回路径部分"；team-lead 补前缀要求之后，任何不以 `/` 开头的
    // 输入（含合法的同源绝对 URL）一律 fallback。生产里唯一的调用方（jobs.tsx）永远只塞
    // `location.pathname + location.search`，本来就以 `/` 开头，这条收紧不影响它。
    expect(resolveSameOriginPath('https://forge.example.com/jobs?status=failed', ORIGIN, FALLBACK)).toBe(FALLBACK)
  })

  test('🔴 userinfo 钓鱼变体（以 / 开头的协议相对形式）：//forge.example.com@evil.com/ 必须挡住', () => {
    // 用协议相对形式（以 / 开头）而不是完整 scheme，这样它能先通过前缀检查，真正靠**同源
    // 检查**这一层拦住——这才是在验证"同源判断本身识破了 userinfo 陷阱"，而不是被前缀
    // 检查顺带挡掉（那样测不出同源检查这一半是否还在起作用）。
    // 视觉上字符串里先出现我们自己的域名，但 `@` 之前是 userinfo（用户名），真实 host 是
    // `@` 之后的 `evil.com`——`new URL().origin` 取的正是真实 host，不会被这个视觉陷阱骗到。
    expect(resolveSameOriginPath('//forge.example.com@evil.com/', ORIGIN, FALLBACK)).toBe(FALLBACK)
  })

  test('反向确认：userinfo 在前但 host 确实是我们自己时放行（不能矫枉过正到把合法 userinfo 也拒了）', () => {
    expect(resolveSameOriginPath('//evil.com@forge.example.com/jobs', ORIGIN, FALLBACK)).toBe('/jobs')
  })

  // ── 🔴 组合判据①：同源但语义是垃圾的一批输入（reviewer 34 条语料实测，node 复现）───
  // 这批输入**不含 `/` 也不含 `\`**，`new URL()` 会把它们当**相对路径的一个 path segment**
  // 解析，天然同源——所以"只做同源检查"挡不住它们；必须靠前缀要求单独拒。
  describe('组合判据①：前缀要求拒掉"同源但语义是垃圾"的输入', () => {
    test.each([
      ['scheme 花招（省略 //）：https:evil.com', 'https:evil.com'],
      ['裸域名：evil.com', 'evil.com'],
      ['裸词：not-a-path', 'not-a-path'],
      ['父目录：..', '..'],
      ['当前目录：.', '.'],
      ['纯空白：三个空格', '   '],
    ])('%s ⇒ fallback', (_label, input) => {
      expect(resolveSameOriginPath(input, ORIGIN, FALLBACK)).toBe(FALLBACK)
    })
  })

  // ── 🔴 组合判据③：同源、但返回值是协议相对写法的输入（reviewer 终审挖出）─────────
  // 这批输入**同源检查会通过**（`new URL()` 把它们解析在 origin 内），但解析出的
  // `pathname` 以 `//` 开头——先用 node 跑过 `new URL()` 确认了每一条确实产出这个形状，
  // 不是凭猜写的用例（下面每条注释都留了那条确认命令的结论）。
  describe('组合判据③：拒掉"同源但返回值以 // 开头"的输入（协议相对写法）', () => {
    test.each([
      // node 确认：new URL('/..\\/evil.com', origin+'/jobs/123').pathname === '//evil.com'
      // ——reviewer 终审点名的那个：/.. 后紧跟 \/（反斜杠+正斜杠）。
      ['reviewer 点名：/..\\/evil.com', '/..\\/evil.com'],
      // node 确认：pathname === '//evil.com'——.. 换成 ./，同样触发。
      ['变体：/../\\evil.com', '/../\\evil.com'],
      // node 确认：pathname === '//evil.com'——单独一个 ./\ 也够。
      ['变体：/./\\evil.com', '/./\\evil.com'],
    ])('%s ⇒ fallback（不是 //evil.com）', (_label, input) => {
      const result = resolveSameOriginPath(input, ORIGIN, FALLBACK)
      expect(result).toBe(FALLBACK)
      expect(result.startsWith('//')).toBe(false)
    })
  })

  test('反向确认：/x\\/..\\/evil.com（// 出现在中间、不在开头）不受这条判据影响，仍按同源放行', () => {
    // node 确认：new URL('/x\\/..\\/evil.com', origin).pathname === '/x//evil.com'——
    // 中间的 // 不会让浏览器把它当协议相对（协议相对判定只看字符串**开头**），
    // 这条钉住"第三条判据只挡开头，不是见 // 就拒"，避免矫枉过正。
    // ⚠️ 这条曾经写错过一次：最初用的输入是 `/x/..\/evil.com`（`x` 后面直接是 `/..`，
    // 没有紧跟反斜杠），node 实测它其实会整体收缩成 `//evil.com`（开头），根本测不出
    // "中间 // 不受影响"这件事——必须在 `x` 后面也放一个反斜杠才会留下 `/x//evil.com`
    // 这个形状，已用 node 重新确认。
    expect(resolveSameOriginPath('/x\\/..\\/evil.com', ORIGIN, FALLBACK)).toBe('/x//evil.com')
  })
})

// ── mutation 自检（§107）：把本函数换成 team-lead 点名的朴素实现，上面「核心绕过」那条
// 必须变红。这段本身不是测试，是给人复核用的可执行片段说明——实际 mutation 由改
// `safe-internal-path.ts` 源码手工验证并在汇报里贴原始输出，不在这里跑（避免测试文件
// 自己内嵌一份"错误实现"污染覆盖率/静态分析）。
