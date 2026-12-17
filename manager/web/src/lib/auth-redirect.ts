// manager/web/src/lib/auth-redirect.ts
//
// 【为什么单独一个模块】401 的处置全仓只有一个：整页跳 `/login`。`lib/api.ts` 的
// `request()` 里写了一份，`lib/use-job-events.ts`（SSE，不走 fetch 封装）现在也要一份
// ——两份必然漂移。§67 的做法是"同一个动作有 N 个调用点时，抽成一份、照已经做对的那一处"。
//
// 🔴 **批次 0（`docs/design/31` §713/§999）：现在带 returnTo 了。** 之前一版故意不带，
// 是为了不让"跳转"与"跳转 + 回跳"这两件事被同一条验收判据糊在一起验；批次 0 落地后
// 那条区分已经不需要了——`buildLoginUrl` 才是这条判据真正要验的东西。
//
// `buildLoginUrl` 是纯函数（可单测，vitest 只收 `web/src/lib/**` 下的纯函数）；
// `redirectToLogin` 是它唯一的 DOM 封装：读当前 `location`、整页跳转，这一层往上不能再有
// 任何判断逻辑——有的话就该拆回 `buildLoginUrl`。
//
// 🔴 **reviewer §㊱ 复核挖出的缺口（同一批次追加，2026-09-10）**：`pages/login.tsx` 原来
// 自己内联了一行 `resolveSameOriginPath(searchParams.get('returnTo'), window.location.origin,
// '/')`——`resolveSameOriginPath` 本身有 29 条单测，但"login.tsx 真的把 `searchParams`
// 正确接到它上面了"这件事没有任何测试能抓，因为 `vitest.config.ts` 的 include 只收
// `web/src/lib/**/*.test.ts`（`manager/vitest.config.ts:11`），`pages/*.tsx` 结构上跑不了
// `.test.ts`。参数顺序错、fallback 值错、读错 query key 这类接线错误，全靠读代码，没有任何
// 东西会响。⇒ 把"读取 + 校验"这一步整个挪进这里，`login.tsx` 只剩一行薄调用。
//
// 🔴 **reviewer 用 mutation 证出这道抽取仍然留了一道缝（2026-09-10 同批再追加）**：把调用点
// `login.tsx` 的 `window.location.origin` 抄成 `window.location.href`——两者同为 `string`，
// `tsc -b` 与全部单测都看不出来。后果：`resolveSameOriginPath` 内部 `parsed.origin !== origin`
// 恒为真（`origin` 变成带路径的完整 href，永远不可能等于任何 `parsed.origin`），
// **returnTo 功能被静默整体废掉**，登录后永远落回 `/`——没有编译错误、没有测试失败、
// 没有任何东西响。⇒ 加一道运行时守卫：`origin` 必须是`new URL(origin).origin === origin`
// 意义上的"纯 origin"，不满足就不能悄悄当正常输入处理下去（见下方 `resolveReturnTo`）。
//
// 🔴 **团队复核又追一层（2026-09-10 同批再追加）：那道守卫的 dev/prod 分支本身在这套
// vitest 配置下"结构上测不到生产那半"这件事，两人本地复测结果不一致（一方称
// `vi.stubEnv('DEV', false)` 无效、另一方复测确认有效，原始输出见汇报，未最终定论）。**
// ⇒ 不等这个分歧有结论，先把判定逻辑与消息内容整体挪进 `badOriginMessage`（纯函数，
// 两种结果都能测，不碰 `import.meta.env`）；`resolveReturnTo` 里剩下的 `if (import.meta
// .env.DEV) throw … else console.error …` 只是"throw 还是 console.error 外加一个写死的
// 字面量 `'/'`"这个二选一，不含任何会被写错的逻辑——不管这道分支未来能不能被单测覆盖，
// 它已经没有值得覆盖的东西了。

import { resolveSameOriginPath } from './safe-internal-path'

/**
 * 判定一个字符串是不是"纯 origin"（`scheme://host[:port]`，不带路径/query/hash/尾斜杠）。
 * 判据是 `new URL(candidate).origin === candidate`——node 实测过这几种形态：
 * ```
 * 'http://a.com'                    → origin 'http://a.com'       相等 ⇒ true
 * 'http://a.com/'                   → origin 'http://a.com'       不等 ⇒ false（多一个尾斜杠）
 * 'http://a.com/login?returnTo=x'   → origin 'http://a.com'       不等 ⇒ false（href 形态，
 *                                                                            就是这次要挡的 bug）
 * 'https://a.com:8443'              → origin 'https://a.com:8443' 相等 ⇒ true（端口保留）
 * 'not-a-url' / ''                  → new URL() 直接抛错          ⇒ false
 * ```
 * ⚠️ **带尾斜杠的 origin 会被判 false，这是刻意的，不是遗漏**：`window.location.origin`
 * 规范上从不带尾斜杠，生产唯一调用点永远传的是它，不受影响；这道判据宁可对"看起来像
 * origin 但多一个字符"的输入偏严格，也不去猜"调用方是不是想要一个更宽松的形态"——宽松
 * 判据正是这次要堵的洞的同一种病（"看起来对就放过"）。
 */
function isBareOrigin(candidate: string): boolean {
  try {
    return new URL(candidate).origin === candidate
  } catch {
    return false
  }
}

/**
 * 校验 `origin` 是否合格（`isBareOrigin`）；不合格返回一条**带诊断线索**的错误消息
 * （原样包含收到的值，排障时能看出调用点到底传了什么），合格返回 `null`。
 *
 * 纯函数，不碰 `import.meta.env`——判定"什么算不合格"和"消息里说不说得清楚"这两件事都在
 * 这里，可以直接单测；`resolveReturnTo` 只决定拿到非 `null` 之后是 `throw` 还是
 * `console.error`，那一层不放任何判断逻辑（见该函数注释）。
 */
export function badOriginMessage(origin: string): string | null {
  if (isBareOrigin(origin)) return null
  return `resolveReturnTo: origin 必须是纯 origin（scheme://host[:port]，不带路径/query/hash），收到 ${JSON.stringify(origin)}——多半是调用点把 window.location.href 之类的完整 URL 误传成了 window.location.origin`
}

/**
 * 拼出带 `returnTo` 的登录页地址。`currentPath` 是"当前完整路径 + query"（不含 origin），
 * 调用方负责传对（`location.pathname + location.search` 或 react-router 的
 * `useLocation()` 拼出的等价形式）。
 *
 * - `currentPath` 是 `/`（或空串）时不带 `returnTo`——登录后本来就该落在首页，没必要生成
 *   一个 `?returnTo=%2F` 这种毫无信息量、还得在 `login.tsx` 里再判一次"其实等于没有"的 query。
 * - 否则整体做一次 `encodeURIComponent`：`currentPath` 自身可能带着 `?status=failed` 这类
 *   查询串，必须编码后才能安全塞进外层 `/login?returnTo=...` 的 query 位置，否则两层
 *   query 会互相污染（`&` 被当成外层分隔符）。
 *
 * ⚠️ **这里只负责"拼字符串"，不做同源校验**——`returnTo` 是攻击者可控的查询参数（不像
 * `job-detail.tsx` 的 `state.from` 那样只能来自内存态），真正的校验在消费方 `login.tsx`
 * 把它当跳转目标使用之前，调用 `resolveSameOriginPath`（`lib/safe-internal-path.ts`）。
 * 这个函数本身接受任意字符串、原样编码——它只是把"我从哪来"带到登录页，那时候它还没
 * 被当成跳转目标使用，不校验不构成漏洞；漏洞发生在"读出来直接跳"的那一刻。
 */
export function buildLoginUrl(currentPath: string): string {
  if (currentPath === '' || currentPath === '/') return '/login'
  return `/login?returnTo=${encodeURIComponent(currentPath)}`
}

/**
 * 从 `login.tsx` 的查询串里解出**可信**的回跳目标。`params` 直接传 `useSearchParams()`
 * 拿到的 `URLSearchParams`，`origin` 传 `window.location.origin`。
 *
 * 校验一律走 `resolveSameOriginPath`（`lib/safe-internal-path.ts`，已有 29 条单测 + 三条
 * 独立判据：前缀要求 / 同源要求 / 返回值不许以 `//` 开头）——**本函数不自己判前缀**，那正是
 * 这条防线最初要根治的问题。fallback 固定是 `'/'`：没有 `returnTo` 或 `returnTo` 未通过
 * 校验，两种情况对用户呈现的结果相同，不需要区分。
 *
 * 参数名写死 `'returnTo'`（不是 `return_to` / `returnUrl` 这类变体）——`buildLoginUrl` 拼的
 * 就是这个 key，两边必须逐字对上，任何一边拼错都会让整条回跳静默失效（读不到值 ⇒ 落 `/`，
 * 不会报错）。
 *
 * 🔴 **`origin` 必须让 `badOriginMessage` 返回 `null`**——见本文件头「reviewer 用 mutation
 * 证出这道抽取仍然留了一道缝」。不满足时的处置**开发/生产分两种**，这是权衡过的：
 *
 * - **开发环境（`import.meta.env.DEV`）：当场 `throw`。** `login.tsx` 是全仓唯一调用点，
 *   而 `e2e/auth.spec.ts` 的登录用例在 CI 里跑的正是 `vite` dev server（`stack.ts` 直接
 *   `spawn('vite', …)`，不是生产构建），`import.meta.env.DEV` 在那条链路上是 `true`
 *   ⇒ 这个 throw 会在 `test-web-e2e`（阻塞门禁，`.gitlab-ci.yml:302`）里当场炸出来，
 *   不需要等到生产。**已用真实 chromium 复现过这个 bug 场景**：把调用点改成
 *   `window.location.href`，`e2e` 真的会卡死在登录页、`token` 输入框永远不出现，不是
 *   推测的失败形态。
 * - **生产环境：不 throw，`console.error` 一次后安全降级成 `fallback` 分支。** 权衡过的
 *   反方向风险：`login.tsx` 是应用**唯一的登录入口**，且本仓库目前没有任何
 *   `ErrorBoundary`（全仓 grep 0 命中）——渲染期间无条件 `throw` 会被 React 一路冒泡到
 *   `createRoot(...).render(...)`，没有边界接住，整页白屏，**没人能登录**，比"能登录、
 *   只是 returnTo 功能悄悄失效"更糟。而这道守卫本来就只用来防"调用点传错变量"这一种
 *   开发期错误，不是运行时会自然出现的用户输入状态——正常场景下它永远不会在生产触发；
 *   一旦触发，八成是已经绕过了 CI 门禁的紧急路径，这时"登录还能用"比"立刻炸"更重要。
 *   `console.error` 在没有接入客户端错误上报的现状下不是强信号，但强于彻底沉默，且不
 *   排斥以后接入错误上报后自动变强。
 *
 * ⚠️ **这个 `if`/`else` 本身刻意不放任何判断逻辑**——判定"什么算不合格"、"消息里线索给不
 * 给得清楚"全部收在 `badOriginMessage`（纯函数，两种结果都能单测）。这里只剩"throw 还是
 * console.error 外加一个写死的字面量 `'/'`"这一个二选一，没有会被抄错的东西。
 */
export function resolveReturnTo(params: URLSearchParams, origin: string): string {
  const bad = badOriginMessage(origin)
  if (bad) {
    if (import.meta.env.DEV) throw new Error(bad)
    console.error(bad)
    return '/'
  }
  return resolveSameOriginPath(params.get('returnTo'), origin, '/')
}

/**
 * 会话失效（401）时的统一跳转，带上当前位置作为 `returnTo`。**全仓唯一的 401 跳转点**
 * ——新增 401 处置（含 SSE）请调用它，不要再写一份 `location.href = '/login'`。
 *
 * 用整页跳转而不是 `navigate()` 是刻意的：401 意味着会话已经失效，整页刷新会把
 * TanStack Query 缓存、SSE 连接、组件状态全部丢掉——这正是我们想要的。
 */
export function redirectToLogin(): void {
  location.href = buildLoginUrl(location.pathname + location.search)
}
