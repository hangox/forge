// manager/web/src/lib/auth-redirect.test.ts
//
// 401 跳转现在只有一处实现，这条测试钉住它的行为——反证：把 `redirectToLogin()` 改成空函数
// （或改成跳别处），这里立刻红。
//
// 🔴 **§㊱ 留痕：下面两条 `redirectToLogin` 用例改了测试语义。**
// 批次 0 之前这两条钉的是"当前不带 returnTo"（那是那一版刻意的最小实现，注释原话见 git
// 历史）；批次 0 落地后 `redirectToLogin()` 应该带 returnTo 了，如果保留原断言，这两条会
// 变成"钉着一个我们刚刚故意改掉的行为"——continuous 地拦住新功能，而不是保护什么。
// ⇒ 改成断言"带且只带一个同源 returnTo，且值等于跳转前的 location"：仍然是负断言 +
// 正断言各一条（不是只删掉红灯），对"忘记编码"“'把 returnTo 写死成别的路径"“'漏传
// query 部分"这类新退化同样有判别力——不是弱化，是换了个更新的基线。
// 反证见下方 mutation 说明。

import { afterEach, describe, expect, test, vi } from 'vitest'
import { badOriginMessage, buildLoginUrl, redirectToLogin, resolveReturnTo } from './auth-redirect.ts'

const ORIGIN = 'https://forge.example.com'

/**
 * 测试环境是 node，没有 DOM 的 `location`；装一个最小 stub，用完还原。
 * `redirectToLogin()` 现在要读 `location.pathname` + `location.search`（不只是写 `href`），
 * 所以 stub 从"只有 href 的盒子"升级成"pathname/search 可预设、href 可回读"。
 */
function withLocationStub(initial: { pathname: string; search: string }, run: (href: { value: string }) => void): void {
  const box = { value: initial.pathname + initial.search }
  const original = Object.getOwnPropertyDescriptor(globalThis, 'location')
  Object.defineProperty(globalThis, 'location', {
    configurable: true,
    writable: true,
    value: {
      pathname: initial.pathname,
      search: initial.search,
      get href() {
        return box.value
      },
      set href(next: string) {
        box.value = next
      },
    },
  })
  try {
    run(box)
  } finally {
    if (original) Object.defineProperty(globalThis, 'location', original)
    else Reflect.deleteProperty(globalThis, 'location')
  }
}

describe('buildLoginUrl', () => {
  test('当前路径是 / ⇒ 不带 returnTo（登录后本来就该落在首页）', () => {
    expect(buildLoginUrl('/')).toBe('/login')
  })

  test('当前路径是空串 ⇒ 同上，不带 returnTo', () => {
    expect(buildLoginUrl('')).toBe('/login')
  })

  test('普通路径 ⇒ 编码后拼进 returnTo', () => {
    expect(buildLoginUrl('/jobs/job_abc123')).toBe('/login?returnTo=%2Fjobs%2Fjob_abc123')
  })

  test('🔴 带查询串的路径必须整体编码——不编码会污染外层 query（& 被当成外层分隔符）', () => {
    // 不编码的话 `/login?returnTo=/reports?q=xxx&page=2` 里的第二个 `&` 会被外层
    // URLSearchParams 解析成一个独立的 page=2，而不是 returnTo 值的一部分。
    expect(buildLoginUrl('/reports?q=xxx&page=2')).toBe('/login?returnTo=%2Freports%3Fq%3Dxxx%26page%3D2')
    // 反向确认：解码回去要能拿到原始路径，不能丢信息。
    const url = buildLoginUrl('/reports?q=xxx&page=2')
    const returnTo = new URLSearchParams(url.slice(url.indexOf('?'))).get('returnTo')
    expect(returnTo).toBe('/reports?q=xxx&page=2')
  })
})

// ── resolveReturnTo：reviewer §㊱ 复核挖出的缺口（2026-09-10 同批追加）─────────────
// `resolveSameOriginPath` 本身的判据（同源/前缀/`//`）已经在 safe-internal-path.test.ts
// 的 29 条里钉死；这里只测"login.tsx 有没有把 URLSearchParams 正确接到它上面"这一件事——
// 参数名、fallback 值、参数顺序、有没有偷懒跳过校验，任何一条接线错误都必须让下面的用例
// 变红。每条测试上方注明它对应团队负责人点名的哪个编号。
describe('resolveReturnTo', () => {
  // ⑤ 正向：没有 returnTo ⇒ '/'
  test('没有 returnTo ⇒ 回退到 /', () => {
    expect(resolveReturnTo(new URLSearchParams(''), ORIGIN)).toBe('/')
  })

  // ⑤ 正向：有合法同源值 ⇒ 原样带 query（不丢信息）
  test('合法同源值原样带 query', () => {
    const params = new URLSearchParams({ returnTo: '/jobs/job_abc123?status=failed' })
    expect(resolveReturnTo(params, ORIGIN)).toBe('/jobs/job_abc123?status=failed')
  })

  // ① 参数名写错（读 'return_to' / 'returnUrl' 而不是 'returnTo'）
  test('🔴 参数名必须逐字是 returnTo——写成别的 key 读不到值，钉住这条接线（MUT1 反证）', () => {
    // params 里故意只放错误 key，不放 'returnTo'——如果实现读错了 key（比如
    // `params.get('return_to')`），它反而会"读到"其中一个，这条测试测的正是"读不到才对"。
    const params = new URLSearchParams({ return_to: '/jobs/abc', returnUrl: '/jobs/abc' })
    expect(resolveReturnTo(params, ORIGIN)).toBe('/')
  })

  // ② fallback 写成别的（'' 或 '/jobs' 而不是 '/'）
  test('🔴 fallback 必须是 /——不是空串、也不是 /jobs（MUT2 反证）', () => {
    const result = resolveReturnTo(new URLSearchParams(''), ORIGIN)
    expect(result).toBe('/')
    expect(result).not.toBe('')
    expect(result).not.toBe('/jobs')
  })

  // ④ 完全不校验（直接返回 params.get('returnTo')，跳过 resolveSameOriginPath）
  test('🔴 跨源值必须被拒——不能绕过 resolveSameOriginPath 直接把原始值透传出去（MUT3 反证）', () => {
    const params = new URLSearchParams({ returnTo: 'https://evil.com' })
    expect(resolveReturnTo(params, ORIGIN)).toBe('/')
  })

  // ③ 参数顺序颠倒（把 origin 当 raw 传给 resolveSameOriginPath）
  test('🔴 参数顺序不能颠倒——颠倒后连合法值都会被前缀判据拒掉（MUT4 反证）', () => {
    // 'https://forge.example.com'（origin）不以 '/' 开头；如果实现把 origin 和
    // params.get('returnTo') 的位置传反了，这条合法输入也会被误判成非法，落 fallback。
    const params = new URLSearchParams({ returnTo: '/relays' })
    expect(resolveReturnTo(params, ORIGIN)).toBe('/relays')
  })
})

// ── badOriginMessage：判定逻辑 + 消息内容的纯函数测试（团队复核后再追加，2026-09-10）──
// team-lead + reviewer 复核指出：resolveReturnTo 原来把"origin 合不合格"和"throw 还是
// console.error"糅在一个 if 里，而后者那半在当前 vitest 配置下能不能被单测覆盖两人本地复测
// 不一致（未有定论，见 auth-redirect.ts 模块头）。⇒ 不等分歧有结论，先把判定逻辑与消息内容
// 整体搬进这个纯函数，让"不可测的那层"（resolveReturnTo 里剩下的 throw/console.error 二选一）
// 不再含任何值得测的东西。
describe('badOriginMessage', () => {
  test('纯 origin ⇒ null（合格）', () => {
    expect(badOriginMessage(ORIGIN)).toBeNull()
  })

  test('🔴 href 形态（带路径/query）⇒ 非 null，且消息里带上收到的原始值（MUT-guard 反证）', () => {
    const hrefLikeOrigin = 'https://forge.example.com/login?returnTo=%2Fjobs%2Fjob_abc123'
    const message = badOriginMessage(hrefLikeOrigin)
    expect(message).not.toBeNull()
    // 排障时必须能看出"传进来的到底是什么"，不能只说"不合格"三个字。
    expect(message).toContain(JSON.stringify(hrefLikeOrigin))
  })

  test('🔴 带尾斜杠 ⇒ 同样非 null（刻意收紧：window.location.origin 规范上从不带尾斜杠）', () => {
    // node 实测：new URL('https://forge.example.com/').origin === 'https://forge.example.com'
    // （不含尾斜杠）≠ 输入串本身 ⇒ 判非纯 origin。接受带尾斜杠的输入等于放宽判据，
    // 放宽的方向正是这次要堵的洞（"看起来对就放过"）。
    expect(badOriginMessage(`${ORIGIN}/`)).not.toBeNull()
  })
})

// ── resolveReturnTo 的 origin 守卫：reviewer 用 mutation 证出的缝（2026-09-10 再追加）──
// "什么算不合格"已经在上面 badOriginMessage 那组钉死；这里只测"守卫真的接进
// resolveReturnTo 了"——throw/console.error 的消息内容直接复用 badOriginMessage(...) 的
// 产出去断言，不在这里重复拼一遍字符串（避免两处各写一份、悄悄漂移）。
//
// vitest 里 `import.meta.env.DEV` 默认是 `true`（已用一次性探针脚本实测确认，MODE='test'
// 时 DEV=true）——跟 CI 里 e2e 用的 `vite` dev server 同一个值，所以下面"开发环境"那组
// 用例不需要额外 stub 就是在测 CI 实际会走的那条分支；"生产环境"那组显式
// `vi.stubEnv('DEV', false)` 来测另一条分支——**本地复测过它确实生效**（stub 前后各打印
// 一次 import.meta.env.DEV，见汇报里的原始输出），但既然这一点本身有过分歧，判定逻辑已经
// 不依赖这半是否被覆盖（见上面 badOriginMessage 那组），这里的 stub 测试是锦上添花，不是
// 唯一防线。
describe('resolveReturnTo 的 origin 守卫', () => {
  afterEach(() => {
    vi.unstubAllEnvs()
    vi.restoreAllMocks()
  })

  const hrefLikeOrigin = 'https://forge.example.com/login?returnTo=%2Fjobs%2Fjob_abc123'

  describe('开发环境（import.meta.env.DEV=true，跟 CI 的 e2e/auth.spec.ts 同一条分支）', () => {
    // ① 传 href 形态（带路径/query）⇒ 必须 throw——这正是 reviewer 实测出的那个 bug 本身。
    test('🔴 ① origin 传成完整 href（带路径）⇒ throw（MUT-guard 反证）', () => {
      const params = new URLSearchParams({ returnTo: '/jobs/job_abc123' })
      expect(() => resolveReturnTo(params, hrefLikeOrigin)).toThrow(badOriginMessage(hrefLikeOrigin)!)
    })

    // ② 传纯 origin ⇒ 正常工作，不受这道新守卫影响（正向，别只测抛错）。
    test('② 传纯 origin ⇒ 照常工作', () => {
      const params = new URLSearchParams({ returnTo: '/jobs/job_abc123' })
      expect(resolveReturnTo(params, ORIGIN)).toBe('/jobs/job_abc123')
    })
  })

  describe('生产环境（import.meta.env.DEV=false）：不 throw，console.error + 安全降级到 /', () => {
    test('传错 origin 时不抛错，返回 /（不让登录页白屏），且 console.error 的内容与 badOriginMessage 一致', () => {
      vi.stubEnv('DEV', false)
      const errorSpy = vi.spyOn(console, 'error').mockImplementation(() => {})
      const params = new URLSearchParams({ returnTo: '/jobs/job_abc123' })
      expect(() => resolveReturnTo(params, hrefLikeOrigin)).not.toThrow()
      expect(resolveReturnTo(params, hrefLikeOrigin)).toBe('/')
      expect(errorSpy).toHaveBeenCalledWith(badOriginMessage(hrefLikeOrigin))
    })

    test('降级路径不会把跨源值放行——不是"跳过校验"，是"换一种失败方式"', () => {
      vi.stubEnv('DEV', false)
      vi.spyOn(console, 'error').mockImplementation(() => {})
      // 即使 returnTo 本身是恶意值，origin 传错时也只会落到 '/'，不会把这个恶意值透传出去。
      const params = new URLSearchParams({ returnTo: 'https://evil.com' })
      expect(resolveReturnTo(params, 'https://forge.example.com/login')).toBe('/')
    })
  })
})

describe('redirectToLogin', () => {
  test('带上当前位置作为 returnTo', () => {
    withLocationStub({ pathname: '/jobs/job_abc123', search: '' }, (href) => {
      redirectToLogin()
      expect(href.value).toBe('/login?returnTo=%2Fjobs%2Fjob_abc123')
    })
  })

  test('当前位置是 / 时不带 returnTo', () => {
    withLocationStub({ pathname: '/', search: '' }, (href) => {
      redirectToLogin()
      expect(href.value).toBe('/login')
    })
  })

  test('当前位置带 query 时一并带上', () => {
    withLocationStub({ pathname: '/reports', search: '?q=xxx' }, (href) => {
      redirectToLogin()
      expect(href.value).toBe('/login?returnTo=%2Freports%3Fq%3Dxxx')
    })
  })
})
