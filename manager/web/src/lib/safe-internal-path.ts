// manager/web/src/lib/safe-internal-path.ts
//
// 【为什么存在】`job-detail.tsx` 的"回来路"（`navigate(-1)` 的替代，见该文件文档）拿的是
// `location.state.from`——理论上不该被外部污染，但 2026-09-10 reviewer 端到端证实了一个
// 朴素实现里的开放重定向绕过，值得把判定单独抽出来、上单测钉死，而不是继续散落在组件里
// 手写字符串前缀判断。
//
// 🔴 **严重性要写准，别当成"生产上正在被利用的开放重定向"（2026-09-10 team-lead 更正自己）：**
// ```
// 生产唯一生产者   jobs.tsx:286  navigate(`/jobs/${id}`, { state: { from: location.pathname + location.search } })
// 生产唯一消费者   job-detail.tsx:65  (location.state as {from?: unknown})?.from
// ⇒ `from` 恒等于 `/jobs` + 攻击者可控的 query ⇒ 【恒以 /jobs 开头】
// ⇒ `location.state` 是 react-router 的内存态/History entry，【URL 里设不进去】
// ⇒ 攻击者要注入恶意 from，需要同源 XSS 或能调 history.pushState —— 那时已有更大的问题
// ```
// ⇒ **这是 defense-in-depth，不是一个可通过构造链接触发的活漏洞。**
// reviewer 那次真 Chromium 端到端确实跳到了 `http://evil.com/`，但它是**直接构造了
// `state.from`**——证明的是"这个值被控制时代码路径会被打穿"，不是"攻击者能控制这个值"。
// ⚠️ **两个方向都别读错**：① 不要因此删掉这三条判据——上面那个"恒以 /jobs 开头"是**当前
// 唯一生产者的性质**，任何新增的 `navigate(..., { state })` 调用点都可能打破它，而打破时
// 不会有任何东西报错；② 也不要拿它当"我们修了一个生产漏洞"去论证发布紧迫性
// （2026-09-10 我就是这么跟发布方说的，事后核实是过度定性）。
//
// 🔴 **真正攻击者可控的那个面在别处，而且还没做**：登录回跳的 `?returnTo=`
// （`docs/design/31` §246、批次 0）——**那是 URL 查询参数**，攻击者构造链接就能设。
// 做批次 0 时**必须复用本函数**，不要再手写一遍前缀判断。
//
// 🔴 **被推翻的朴素实现**：
// ```ts
// rawFrom.startsWith('/') && !rawFrom.startsWith('//')
// ```
// 判据是"是否用了同一套解析器去判断，而不是手写前缀匹配去追赶一个有历史包袱的规范"——
// 这类恶意输入的共同点是"看起来是相对路径、实际会被解析成跨源"，写法可以有很多种，
// 手写字符串前缀判断永远可能漏想一种；用 `new URL()` 本身去解析，就不存在这个问题空间。
//
// 🔴 **端到端载体的更正史（2026-09-10 reviewer 四轮真 Chromium 对照，字节级追到底）**：
// **反斜杠（`/\evil.com`）不是真正打穿这条链路的载体，控制字符（tab/newline）才是。**
// react-router `navigate()` 的调用链是 `resolveTo → resolvePath → joinPaths`，其中
// `joinPaths` 会跑一遍 `removeDoubleSlashes = (path) => path.replace(/[\\/]{2,}/g, "/")`
// （`node_modules/react-router/dist/development/chunk-*.js`）——`/\evil.com` 里 `/` 后紧跟
// `\`，命中这个正则，**在到达 `pushState` 之前就已经被 react-router 自己压成了
// `/evil.com`**（同源、安全）。而 `\t`/`\n` 不在 `[\\/]` 字符类里，这个正则完全不动它们，
// `/\t/evil.com` 原样穿过 react-router，到浏览器 WHATWG 解析层才被剥掉、等价于
// `//evil.com`——`pushState` 对跨源 URL 抛 `SecurityError`，**但 `navigate()` 的 catch 分支
// 吞掉这个错误并回退到 `window.location.assign(url)`**，端到端实测 `page.url()` 真的变成
// `http://evil.com/`，evil.com 收到 1 条真实请求（反斜杠那版是 0 请求）。
//
// ⚠️ **`removeDoubleSlashes` 这层"意外的保护"不能被依赖**——它是
// `react-router-dom@^7.18.2` 的实现细节，不是文档化契约，升级后可能消失或变化。看到
// "反斜杠反正打不穿"不能据此认为这条防线可以退回去依赖 react-router 自己的行为；
// `resolveSameOriginPath` 必须独立挡住反斜杠、控制字符、以及任何未来出现的新变体，
// 不管 react-router 内部会不会顺手帮一把。**连"哪个字符是危险载体"这件事本身都会随
// 依赖版本变化，这恰恰加强了本文件的核心论点**：判据只能是"用同一套解析器"，不能是
// "列全黑名单"——黑名单连"该列哪个字符"都靠不住。
//
// 🔴 **第二轮更正（2026-09-10，reviewer 34 条语料 + node 实测复现）**：上一版只做了
// `parsed.origin === origin` 这一条判断，把旧朴素实现里本来就有的 `startsWith('/')` 前缀
// 要求**顺手去掉了**——这不是安全回退（不含 `/`/`\` 的输入解析器只会当相对路径处理，
// 逃不出本站），但是**正确性回退**：`evil.com`、`https:evil.com`、`not-a-path`、`..`、`.`、
// 纯空白这批输入，旧代码全部 REJECT（因为不以 `/` 开头），新版因为"同源"就全部放行，
// `backTo` 会变成 `/evil.com`、`/not-a-path` 这类莫名其妙的路径——**同源但语义是垃圾**。
//
// ⇒ **两条判据必须叠加，不能二选一**（本仓库 §㊾：两条看起来重复的防线可能覆盖相反的
// 错误类，方向相反时砍掉任何一条都留下完整盲区）：
// - **前缀要求**（`startsWith('/')`）拒掉"同源但语义是垃圾"的那一类（裸词/裸域名/
//   `.`/`..`/空白），顺带让 `https:evil.com` 这类 scheme 花招连后面的同源判断都不用跑；
//   **去掉它** ⇒ 上面那批"同源垃圾"会被放行。
// - **同源要求**（`parsed.origin === origin`）拒掉 `/\t/evil.com`（真正端到端打穿过，见上）、
//   `//evil.com`、`/\evil.com` 这类"以 `/` 开头、但解析后跨源"的输入；**去掉它** ⇒
//   开放重定向绕过重新出现（本文件最初要修的那个洞）。
//
// 🔴 **第三轮更正（2026-09-10，reviewer 终审又挖出一条模块自己跟自己矛盾）**：上面那两条
// 判据挡住的是"`origin` 不同源"，但没挡住一类**同源、却是协议相对路径的返回值**：
// `resolveSameOriginPath('/..\\/evil.com', origin, fallback)` 返回的是 `//evil.com`——
// `origin` 检查确实通过了（`new URL()` 把它解析在同源），但这个**返回字符串本身**如果被
// 换一个消费方（裸 `<a href="//evil.com">`、`location.href = backTo`，或这个函数将来被
// 复用到不经过 react-router 路径拼接的地方），浏览器会把它当协议相对 URL 重新解析，
// 跳到 `http://evil.com/`。它在 `navigate()` 这条链路上"恰好"安全，只是因为
// `removeDoubleSlashes` 又把 `//` 压回了 `/`——**而模块头上面这段话已经明写"这层保护
// 不能被依赖"**。同一个文件里，警告和实现互相拆台，这正是本仓库反复在修的那类缺陷
// （注释说的和代码做的不一致，而注释更显眼）。
//
// ⇒ **第三条判据（返回前再收一次）**：`parsed.pathname` 以 `//` 开头 ⇒ 直接 fallback，
// 不再指望下游消费方帮忙。生产唯一调用方 `jobs.tsx` 塞的 `location.pathname + …`，
// 按 URL 规范分层路径分量结构上不可能以 `//` 开头（平台契约，不是"目前恰好"）——
// 这条收紧对生产零影响。三条判据各自的反证见同目录 `safe-internal-path.test.ts` 的
// mutation 说明。

/**
 * 判定 `raw` 是否是一个**看起来就该是相对路径、解析后也确实落在 `origin` 同源、且返回值
 * 本身不是协议相对写法**的字符串，是则返回**解析后的路径**（pathname+search+hash，而不是
 * 原始字符串——这一步顺带把 `\` 归一化成 `/`、把 tab/换行等 WHATWG 会剥掉的字符剥掉），
 * 否则返回 `fallback`。
 *
 * ⚠️ **返回值保证的是"这次判定用的是同源"，不保证"这个字符串能被任意方式直接消费"**
 * ——它是给 `navigate()`/`useSearchParams` 这类走 URL 解析语义的调用方用的普通路径
 * 字符串；如果拿它去拼 `<a href>`、`location.href` 之类会重新按 URL 语法解析的位置，
 * 请先确认那条消费路径本身不会把 `//` 开头的字符串当协议相对 URL（本函数已经把这类
 * 输入拒在返回之前，所以正常使用不会遇到，但别把这条边界读成"输出永远绝对安全"）。
 *
 * 非字符串、空串、不以 `/` 开头、解析失败（例如 `javascript:` 这类没有层级结构的
 * scheme）、解析后跨源、解析后路径以 `//` 开头（协议相对写法，见模块头第三轮更正），
 * 都归到 fallback。
 *
 * `origin` 显式传入而不是读全局 `location.origin`——保持纯函数、不依赖 DOM，可以直接
 * vitest 跑（`vitest.config.ts` 的 include 只收 `web/src/lib/**`，这是唯一能上单测的地方）。
 */
export function resolveSameOriginPath(raw: unknown, origin: string, fallback: string): string {
  // 前缀要求：拒掉"同源但语义是垃圾"的一类（见模块头）。放在同源检查之前，还能顺带让
  // `https:evil.com` 这类不以 `/` 开头的 scheme 花招连 `new URL()` 都不用跑。
  if (typeof raw !== 'string' || !raw.startsWith('/')) return fallback
  let parsed: URL
  try {
    parsed = new URL(raw, origin)
  } catch {
    // 极少数输入连"带 base 解析"都失败——fallback，不是我们要冒险猜的场景。
    return fallback
  }
  // 同源要求：拒掉 /\t/evil.com（真正端到端打穿过，见模块头）、//evil.com、/\evil.com
  // 这类"以 / 开头、解析后却跨源"的输入。
  if (parsed.origin !== origin) return fallback
  // 🔴 第三条判据（模块头"第三轮更正"）：即使同源，返回值本身也不能以 `//` 开头——
  // 那是协议相对写法，换一个不经过 react-router 路径拼接的消费方（裸 <a href>、
  // location.href）就会被当成跨源跳转。**不依赖下游帮忙压掉它，这里直接拒**。
  if (parsed.pathname.startsWith('//')) return fallback
  return parsed.pathname + parsed.search + parsed.hash
}
