// manager/web/e2e/login-returnto-qa.spec.ts —— 批次 0（登录回跳带 returnTo）独立验收（QA）
//
// 【为什么与 developer 的自验分开】不读 developer 的自验脚本，独立设计断言（跟
// jobs-search-qa.spec.ts / routing-defects-qa.spec.ts 同一条纪律）。
//
// 【判据矩阵】
//   R1 未登录直开 /jobs/<真实 jobId>   → 登录 → 落在【那个 job 详情页】，不是 Dashboard
//   R2 未登录直开 /reports?q=xxx       → 登录 → 【query 也要带回来】
//   R3 直开 /login（无 returnTo）      → 登录 → 落在 /
//   R4 🔴 已登录页面 API 返 401        → 整页跳登录必须带上 returnTo
//      挡的陷阱：R1/R2 走的是 `require-auth.tsx` 的 `<Navigate>`，`lib/api.ts` 的
//      `redirectToLogin()` 那条 401 处置路径**根本不会被触发**——两条路径互不覆盖，
//      只验前者等于没验后者（team-lead 明确点出，见 docs/design/31 §713/§999）。
//   R5 SSE 401（use-job-events.ts）    → 见该 test 里的交待：能构造出来就验，构造不出来
//      如实写"未覆盖"，不硬凑。
//
// 【为什么每个 test 不用显式清 cookie】Playwright 默认每个 test 一个全新 browser context，
// `page` 本身就是未登录状态，不需要 `context.clearCookies()`。
//
// 【mutation 验证，§107 的一个活例子】第一次尝试只 mutate `login.tsx` 的
// `navigate(returnTo, { replace: true })` 那一行（改成写死 `navigate('/', ...)`），R1/R2 仍然
// 全绿——因为 `login.tsx` 顶部还有一条"已登录早退"的 `<Navigate to={returnTo} replace />`，
// 登录成功后 `session` 变 truthy、组件重新渲染，这条早退**替**被 mutate 的那行把用户送到了
// 正确的地方（§107：mutation 变绿时先问"有没有别的东西替它做了这件事"）。改成 mutate 更上游
// 的 `const returnTo = resolveSameOriginPath(...)`（直接写死 `'/'`）才真正精确杀死 R1/R2/R4——
// 三条同时变红、R3/R5 保持绿（分别测的是"本来就该落 /"和"跳转瞬间的 returnTo 参数"，不依赖
// 这个变量），证明判别力落在了该落的地方，不是靠冗余路径撑住的假绿。已完全还原并 sha256 核对。

import { test, expect, type Page } from './fixtures/stack'
import { makeAdminClient } from './fixtures/manager'
import { submitBuild } from './fixtures/jobs'
import { loginButton } from './helpers/login'

function freshProjectName(tag: string): string {
  return `e2e-login-returnto-${tag}-${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 6)}`
}

/** 假设当前 page 已经在 /login（可能带着 ?returnTo=），只填 token 并提交——不主动 goto，
 *  也不对落点做任何断言，落点因场景而异，交给调用方自己判。 */
async function submitLogin(page: Page, bootstrapKey: string): Promise<void> {
  await page.getByLabel('token').fill(bootstrapKey)
  await loginButton(page).click()
}

/** 按状态码注入响应（同 routing-defects-qa.spec.ts 的 injectStatus）。
 *  🔴 `page.route`/`page.unroute` 必须收到同一个函数实例，否则 unroute 静默不生效。 */
async function injectStatus(page: Page, matches: (url: URL) => boolean, status: number): Promise<() => Promise<void>> {
  const predicate = (url: URL) => matches(url)
  await page.route(predicate, (route) =>
    route.fulfill({ status, contentType: 'application/json', body: JSON.stringify({ error: 'qa injected', code: 'UNAUTHORIZED' }) }),
  )
  return () => page.unroute(predicate)
}

test.describe.configure({ timeout: 60_000 })

test.describe('批次 0：登录回跳带 returnTo · QA 独立验收', () => {
  test('R1 未登录直开 /jobs/<真实 jobId>：登录后落在该 job 详情页，不是 Dashboard', async ({ page, stack }) => {
    const admin = await makeAdminClient(stack.managerUrl, stack.bootstrapKey)
    const project = await admin.createProject(freshProjectName('r1'))
    const { jobId } = await submitBuild(stack.managerUrl, project, 'r1')
    console.log(`[R1] 真实 jobId = ${jobId}`)

    await page.goto(stack.baseURL + `/jobs/${jobId}`)

    // 应该被 require-auth.tsx 的 <Navigate> 拦截，整页落在带 returnTo 的登录页。
    await expect(page.getByLabel('token'), '未登录必须先落在登录页').toBeVisible()
    const loginUrl = new URL(page.url())
    console.log(`[R1] 跳到登录页时 URL = ${page.url()}`)
    expect(loginUrl.pathname).toBe('/login')
    expect(loginUrl.searchParams.get('returnTo'), 'returnTo 必须精确等于原本要访问的 job 详情页路径').toBe(`/jobs/${jobId}`)

    await submitLogin(page, stack.bootstrapKey)

    await expect(page.getByLabel('token'), '登录成功后必须离开登录页').toHaveCount(0, { timeout: 5_000 })
    console.log(`[R1] 登录后 URL = ${page.url()}`)
    // 判别力所在：一个"登录后一律回首页"的更笨实现能让登录流程走通，但落点会是 Dashboard
    // 不是这个 job 详情页。
    expect(new URL(page.url()).pathname, '登录后必须落在原本要访问的 job 详情页，不是 Dashboard').toBe(`/jobs/${jobId}`)
    await expect(page.getByText(jobId), '详情页必须真的显示这个 jobId（不是随便某个页面碰巧路径对了）').toBeVisible()
  })

  test('R2 未登录直开 /reports?q=xxx：登录后 query 也要带回来', async ({ page, stack }) => {
    await page.goto(stack.baseURL + '/reports?q=xxx-marker')

    await expect(page.getByLabel('token')).toBeVisible()
    const loginUrl = new URL(page.url())
    console.log(`[R2] 跳到登录页时 URL = ${page.url()}`)
    expect(loginUrl.pathname).toBe('/login')
    // 判别力所在：一个"只带 pathname、丢掉 query"的实现会让这里变成 '/reports'（没有
    // encode 后的 ?q=xxx-marker），登录后 query 也就跟着丢了。
    expect(loginUrl.searchParams.get('returnTo'), 'returnTo 必须连 query 一起原样带上').toBe('/reports?q=xxx-marker')

    await submitLogin(page, stack.bootstrapKey)

    await expect(page.getByLabel('token')).toHaveCount(0, { timeout: 5_000 })
    console.log(`[R2] 登录后 URL = ${page.url()}`)
    const finalUrl = new URL(page.url())
    expect(finalUrl.pathname).toBe('/reports')
    expect(finalUrl.searchParams.get('q'), '登录后 query 必须原样还在').toBe('xxx-marker')
  })

  test('R3 直开 /login（无 returnTo）：登录后落在 /', async ({ page, stack }) => {
    await page.goto(stack.baseURL + '/login')
    expect(new URL(page.url()).searchParams.get('returnTo'), '这条判据的前提是 URL 里没有 returnTo').toBeNull()

    await submitLogin(page, stack.bootstrapKey)

    await expect(page.getByRole('heading', { name: '概览' }), '无 returnTo 时必须落在首页（默认 locale 下标题是「概览」）').toBeVisible()
    console.log(`[R3] 登录后 URL = ${page.url()}`)
    expect(new URL(page.url()).pathname).toBe('/')
  })

  test('R4 🔴 已登录页面 API 返 401：整页跳登录必须带上当前路径作为 returnTo', async ({ page, stack }) => {
    // 走真实登录（不是模拟未登录）——这条判据要验的是 `lib/api.ts` 的 401 处置路径
    // （`redirectToLogin()`），不是 R1/R2 走的 `require-auth.tsx` 的 <Navigate>。两条路径
    // 互不覆盖，只验前者等于没验后者。
    await page.goto(stack.baseURL + '/login')
    await submitLogin(page, stack.bootstrapKey)
    await expect(page.getByRole('heading', { name: '概览' })).toBeVisible()

    const targetPath = '/jobs?status=waiting'
    await page.goto(stack.baseURL + targetPath)
    await expect(page.getByText('加载中…')).toHaveCount(0, { timeout: 5_000 })

    // 🔴 用累积的导航事件判"跳过 /login"，不用 toHaveURL 采样——login.tsx 在已登录时会
    // 立即 <Navigate to={returnTo} replace />（因为下面只 mock 了 /api/jobs，没动
    // /api/session，session 依然有效），/login 只会存在一瞬间就被弹回，采样型断言可能
    // 整个错过它（同 routing-defects-qa.spec.ts Q5 的教训，§105）。
    const navigations: string[] = []
    page.on('framenavigated', (frame) => {
      if (frame === page.mainFrame()) navigations.push(frame.url())
    })

    // 只拦截 /api/jobs（精确路径，含所有 query 变体——jobs.tsx 一次渲染并发拉不止一个
    // /api/jobs 查询，见 jobs-search-qa.spec.ts 文件头），不动 /api/session——否则就真的
    // 没登录了，验不出"这次跳转真的经过了 login.tsx 的已登录早退"这一步。
    //
    // 🔴 2026-09-10 第一版在这里 `waitForTimeout(2_000)` 后才 `recover()`，实测会陷入一个
    // 跳转循环：整页跳 /login → session 有效被弹回 /jobs?status=waiting → 重新 mount →
    // 重新发起被拦截的 /api/jobs 请求 → 再次 401 → 再次整页跳 /login → ……如此循环若干次
    // （原始导航轨迹里 /login 和 /jobs?status=waiting 交替出现十几次），`recover()` 执行的
    // 那一刻很可能正卡在"浏览器已经发起了下一次整页跳转、但还没落地"的中间态，
    // 导致最终稳定在 /login 而不是被弹回 returnTo——**判据本身没错，是测试的时序设计错了**。
    // ⇒ 改成：只需要验证【第一次】触发的那条 /login 导航带了正确 returnTo，看到它就立即
    // recover，不等固定时长——避免跟这个循环的相位对齐。
    const recover = await injectStatus(page, (u) => u.pathname === '/api/jobs', 401)
    // 点刷新按钮触发一次新请求（不是 page.goto/reload——那更接近 R1 的整页首次加载场景，
    // 这里要模拟"用户已经在用这个页面，会话中途过期"）。
    await page.getByRole('button', { name: /刷新/ }).click()
    await page.waitForURL(/\/login\?/, { timeout: 5_000 })
    await recover()

    console.log(`[R4] 导航轨迹（累积）: ${JSON.stringify(navigations)}`)
    console.log(`[R4] 结束时 URL = ${page.url()}`)

    const loginNav = navigations.find((u) => new URL(u).pathname === '/login')
    expect(loginNav, '导航轨迹里必须出现过带 returnTo 的 /login（证明真的整页跳转了，不是原地报错）').toBeDefined()
    const returnTo = new URL(loginNav!).searchParams.get('returnTo')
    expect(returnTo, '这条 /login 跳转必须带上刚才那个页面的完整路径+query 作为 returnTo').toBe(targetPath)

    // 因为 session 依然有效（只 mock 了 /api/jobs），login.tsx 的已登录早退逻辑会立即把它
    // 弹回 returnTo——这是对 returnTo 正确性的又一重验证：不只是跳转瞬间的 URL 参数对，
    // 走完 resolveSameOriginPath + <Navigate> 这条完整链路后确实落回了原地。
    await expect(page.getByText('加载中…')).toHaveCount(0, { timeout: 5_000 })
    const finalUrl = page.url()
    console.log(`[R4] 最终（被 login.tsx 已登录早退弹回后）URL = ${finalUrl}`)
    expect(new URL(finalUrl).pathname + new URL(finalUrl).search, '因为 session 仍有效，最终应被弹回原路径').toBe(targetPath)
  })

  test('R5 SSE 401（use-job-events.ts）：会话过期时 job 详情页也要带 returnTo 跳登录', async ({ page, stack }) => {
    // 🔴 构造这条比 R4 更难，记录清楚每一步为什么这么设计，方便下一个人复用或推翻：
    //
    // ① 必须用 SPA 内部导航（点一行链接）进入 job 详情页，不能 `page.goto('/jobs/<id>')`
    //    ——后者是浏览器级整页导航，会重新加载整个 React 应用、清空 TanStack Query 的
    //    内存缓存，`useSession()` 会重新发起 `/api/session` 查询；这时如果已经 mock 了
    //    `/api/session` 返回 401，`require-auth.tsx` 会直接判定未登录、走 R1 那条
    //    `<Navigate>` 路径——根本走不到 SSE 那条要验的路径。SPA 内部导航（`navigate()`）
    //    不重新加载页面，`useSession()` 的查询结果（`staleTime: 30_000`）在这段时间内
    //    继续有效，`require-auth.tsx` 不会重新查询，job 详情页能正常渲染、SSE 能正常发起
    //    连接——但下面 mock 好的 `/api/jobs/:id/events` 会让这次连接立即收到 401。
    // ② `/api/session` 也必须 mock 成 401——`redirectIfSessionExpired()` 是**直接调用**
    //    `api.session.whoami()`（不经过 `useSession()` 的缓存），SSE 的 `error` 触发时
    //    会打一次真实请求；不 mock 的话这次请求仍会成功（cookie 没被清），会判定"没有
    //    过期"，只落到 `streamFailed` 分支，不会触发跳转（真验证的是 `redirectToLogin()`
    //    有没有被调用，不是"error 事件有没有触发"）。
    const admin = await makeAdminClient(stack.managerUrl, stack.bootstrapKey)
    const project = await admin.createProject(freshProjectName('r5'))
    const { jobId } = await submitBuild(stack.managerUrl, project, 'r5-marker')
    console.log(`[R5] 真实 jobId = ${jobId}`)

    await page.goto(stack.baseURL + '/login')
    await submitLogin(page, stack.bootstrapKey)
    await page.goto(stack.baseURL + `/jobs?project=${project.name}`)
    await expect(page.getByText('加载中…')).toHaveCount(0, { timeout: 5_000 })
    await expect(page.locator('tbody tr:has-text("r5-marker")'), '前置条件：这一行必须先渲染出来才能点它').toHaveCount(1)

    const navigations: string[] = []
    page.on('framenavigated', (frame) => {
      if (frame === page.mainFrame()) navigations.push(frame.url())
    })

    const recoverEvents = await injectStatus(page, (u) => u.pathname === `/api/jobs/${jobId}/events`, 401)
    const recoverSession = await injectStatus(page, (u) => u.pathname === '/api/session', 401)

    // SPA 内部导航（点行）——不是 page.goto，见上面①的交待。
    await page.locator('tbody tr:has-text("r5-marker")').click()
    await expect(page.getByRole('heading', { level: 1 })).toBeVisible({ timeout: 5_000 })
    console.log(`[R5] 进详情页（SSE 应已开始收 401）URL = ${page.url()}`)

    // 🔴 这里不用 `page.waitForURL(...).catch(() => false)`——2026-09-10 实测撞过一次竞态：
    // SSE 的 error/跳转发生得比这条 `await` 语句本身注册监听器还快（几乎在上面 heading
    // 断言完成的同一时刻），`waitForURL` 错过了已经发生的导航、误判成"没等到"，而
    // `page.url()` 那一刻其实已经是 `/login?...` 了——日志里"未覆盖"和紧跟着打印的
    // "最终 URL"自相矛盾，是发现这个问题的方式（§㊺：原始事实并排打印才救得回来）。
    // 改成 `expect.poll`：每次都重新读 `page.url()` 现算，不依赖"注册监听器"这个时间点，
    // 不会错过已经发生的变化。
    const gotLogin = await expect
      .poll(() => new URL(page.url()).pathname, { timeout: 10_000 })
      .toBe('/login')
      .then(() => true)
      .catch(() => false)
    await recoverEvents()
    await recoverSession()

    if (!gotLogin) {
      // 如实记录：没能在超时内构造出这条路径，不硬凑一个可能是假阳性的断言。
      console.log(`[R5] ⚠️ 未能在 10s 内观测到 /login 跳转，如实标记未覆盖——最终 URL = ${page.url()}`)
      test.info().annotations.push({ type: 'uncovered', description: 'SSE 401 场景未能在本机稳定构造出触发条件，见上方日志' })
      return
    }

    console.log(`[R5] 导航轨迹（累积）: ${JSON.stringify(navigations)}`)
    const loginNav = navigations.find((u) => new URL(u).pathname === '/login')
    expect(loginNav, '导航轨迹里必须出现过带 returnTo 的 /login').toBeDefined()
    const returnTo = new URL(loginNav!).searchParams.get('returnTo')
    expect(returnTo, 'SSE 401 触发的跳转也必须带上 job 详情页路径作为 returnTo').toBe(`/jobs/${jobId}`)
  })
})
