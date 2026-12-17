// manager/web/e2e/routing-defects-qa.spec.ts —— 批次 0.5 前置缺陷的**独立**验收（QA，2026-09-10）
//
// 【为什么与实现者自证分开】team-lead 2026-09-10：`e2e/routing-defects.spec.ts` 归 developer，
// 定位是"实现者自证"；本文件是 **qa 的独立复测**。两份互不参照地写，结论撞车/分歧本身是信息量。
// ⇒ 本文件**不读**那份实现，只按设计文档 §十四 批次 0.5 的验收判据（含 reviewer 补强的
//   minor-1/2/3）独立设计。
//
// 【判据矩阵（每条都标了它挡的是哪个"更笨的实现"）】
//   Q1 404  `/jobs/<不存在>`          → "不存在"，**不是**"加载中…"、**不是**"加载失败"
//   Q2 5xx  `/jobs/<不存在>` + 500    → "加载失败"+重试，**不是**"不存在"      ← minor-1
//   Q3 5xx  `/api/jobs` + 500         → "加载失败"，**不是**"没有匹配的构建"；恢复后回到**注入前的数据态**
//   Q4 5xx  `/api/runners` + 500      → "加载失败"，**不是**"没有 runner"（先注册一台真 runner，让恢复态跑在**非空列表**上）  ← minor-2
//   Q5 401  已登录页某 API 返 401      → 真的跳到 /login（**不断言 returnTo**）  ← minor-3
//   Q6 路由 `/reports/<不存在>`        → "地址不存在"，不是白屏
//   Q7 路由 `/no-such-page`            → 同上
//   Q8 正对照 `/reports`              → 正常渲染（证明 Q6/Q7 的判据不是"整页渲染不出来"）
//   Q9 未登录 `/no-such-page`         → 落在**登录页**，且**不出现**"不存在"
//      🔴 兜底路由的位置（在 RequireAuth 之内）只有这条能钉住：Q7 是先登录再打错地址，
//      把 `<Route path="*">` 挪到父路由**外面**，Q7/Q8 照样绿，而"没登录"会被说成"地址错了"
//      （2026-09-10 mutation 实测：Q7 ✓ Q8 ✓ Q9 ✘）。
//      ⚠️ 它**不是** before/after 判别项：基线（根本没有 `path="*"`）上它也是红的，
//      但红法不同——父路由没有子路由匹配就整个不渲染 ⇒ **整页白屏**、`RequireAuth` 压根不跑
//      （实测 URL 停在 /no-such-page、body 文本为空）。⇒ 三种状态各不同：
//        基线=白屏 / 修好=登录页 / 挪出父路由=渲染"地址不存在"。
//
//   · Q1 与 Q2 是**一对**：「一律说加载失败」过 Q2 挂 Q1；「一律说不存在」过 Q1 挂 Q2。
//     **只写 404 那条，minor-1 那个更笨实现就能蒙混过去**——这是 reviewer 抓到的缺口。
//   · Q3/Q4 都配了"恢复后回到注入前的数据态"的正对照：「永远显示加载失败」会被打红。
//     🔴 **不要写死"恢复后必须是空态"**：`stack` 是 worker 作用域，同一 worker 里更早的
//     spec 会往同一个 DB 种数据，此时"回到空态"在页面行为完全正确时也会红
//     （2026-09-10 用 `--workers=1` + `cancellation-source.spec.ts` 复现：恢复后正确渲染 11 行）。
//     改成"与注入前一致"后判别力不降反升：多挡住一个「成功后渲染空白」的更笨实现。
//   · Q3 同时是 Q5 的负对照：500 **不该**跳登录（跳了 Q3 的"加载失败"就不会出现）。
//   · Q4 单独存在是因为批次 0.5 ② 改了 `jobs.tsx` **和** `runners.tsx` 两个页面，
//     只修一个也能过只测 /api/jobs 的判据（minor-2）。
//   · Q5 只断言"真的跳到 /login"。⚠️ **不断言 `?returnTo=`**：那是批次 0 的判据，
//     写进来会让批次 0 那条失去判别力（team-lead 2026-09-10 明确要求）。
//
// 【③ 纯函数与"真的接上了"是两件事】`lib/query-state.ts` 是纯函数、有单测，但"抽出来了"
// 与"页面真的在用它"之间是静默的（同 minor-3 的形状）。本文件的 Q2/Q3/Q4 全部走**真实
// 浏览器 + 真实 manager**，测的就是"组件里真的渲染出错误态了"，不是纯函数返回值。

import { test, expect, type Page } from './fixtures/stack'
import { apiReq, assertOk } from './fixtures/jobs'
import { loginButton } from './helpers/login'
import { expectApplicationShell } from './helpers/assertions'

/** 一定不存在的 job id（schema 允许的字符集内）。 */
const NOPE_JOB = 'job_qa_definitely_missing'
/** 一定不存在的 report id。 */
const NOPE_REPORT = 'rpt_qa_definitely_missing'

async function login(page: Page, stack: { baseURL: string; bootstrapKey: string }): Promise<void> {
  await page.goto(stack.baseURL + '/login')
  await page.getByLabel('token').fill(stack.bootstrapKey)
  await loginButton(page).click()
  await expectApplicationShell(page)
}

/** 记录 `/api/*` 的**原始响应状态**——判据要靠它，不能只靠页面文案（§㊺）。 */
function recordApi(page: Page, sink: string[]): void {
  page.on('response', (res) => {
    const u = new URL(res.url())
    if (u.pathname.startsWith('/api/')) sink.push(`${res.status()} ${u.pathname}${u.search}`)
  })
}

/** 页面可见文本（压掉空白，便于在日志里逐字看）。 */
async function bodyText(page: Page): Promise<string> {
  return (await page.locator('body').innerText()).replace(/\s+/g, ' ').trim()
}

/**
 * `/jobs` 页右上角的「N 条」计数器（`jobs.tsx:172` 的 `{total} 条`）。
 *
 * 🔴 用它当"数据态"信号而**不是**"没有匹配的构建"：`stack` 是 **worker 作用域**，同一个
 * worker 里更早的 spec（如 `cancellation-source.spec.ts`）会往同一个 DB 里种数据 ⇒
 * 恢复后页面会正确地渲染出 N 行。此时"必须回到空态"这条断言**在页面行为完全正确的情况下
 * 也会红**（2026-09-10 用 `--workers=1` + cancellation-source 复现，见文件头）。
 * 计数器与库状态无关，且"成功渲染才会出现"，正好当数据态判据。
 */
async function jobsCount(page: Page): Promise<number> {
  const text = await page.getByText(/^\d+ 条$/).first().innerText()
  return Number(text.replace(/\D/g, ''))
}

/**
 * 注册一台真实 runner（形态取自 `e2e/runners-tags-edit.spec.ts` 的同名辅助，走真端点、
 * 不塞 DB）。Q4 用它把"恢复后回到注入前数据态"的正对照**跑在非空列表上**——
 * 空列表那一支在整个套件里已被别的用例覆盖，而"有数据时恢复"才是更容易出错的一支。
 *
 * ⚠️ 2026-09-18（docs/design/39 阶段 1）：body 里的 `tags: []` 现在**是惰性的**——注册
 * 路径已改成"收下但不落库"（字段保留只为旧 runner 二进制不被 zod 400 掉），tags 的唯一
 * 写入点是 `PATCH /api/runners/:id`。本用例不依赖 tags 的值，所以留着一个不影响结果；
 * **但别照它抄**——要真正设 tags 得走 PATCH，见 `runners-tags-edit.spec.ts` 的 `setTags`。
 */
async function registerRunner(base: string, bootstrapKey: string, name: string): Promise<string> {
  const r = await apiReq(base, 'POST', '/v1/runners/register', {
    token: bootstrapKey,
    body: { name, hostname: name, httpUrl: 'http://127.0.0.1:1', labels: [], maxConcurrent: 1, workspaceRoot: '/srv/forge', tags: [] },
  })
  assertOk(r, `注册 runner ${name}`)
  return r.json!.runnerId as string
}

/** `/runners` 的卡片数——`runners.tsx` 里唯一的 `<h2>` 就是卡片标题（实测 grep 计数=1）。 */
function runnerCardCount(page: Page): Promise<number> {
  return page.locator('h2').count()
}

/**
 * 按状态码注入响应。
 *
 * 🔴 `page.route` 与 `page.unroute` 必须收到**同一个函数实例**——Playwright 对函数形式的
 * matcher 按引用比对，各传一个新箭头函数的话 `unroute` 会静默不生效、注入一直留着
 * （2026-09-10 实测：恢复后重试仍拿到 500，现象看起来完全像"重试按钮坏了"）。
 * 字符串 glob 形式按值比对，所以既有 spec 没这个坑——**同一个 API 两种 matcher 语义不同**。
 */
async function injectStatus(
  page: Page,
  matches: (url: URL) => boolean,
  status: number,
): Promise<() => Promise<void>> {
  const predicate = (url: URL) => matches(url)
  await page.route(predicate, (route) =>
    route.fulfill({
      status,
      contentType: 'application/json',
      body: JSON.stringify({ error: 'qa injected', code: status === 401 ? 'UNAUTHORIZED' : 'INTERNAL' }),
    }),
  )
  return () => page.unroute(predicate)
}

// 🔴 2026-09-10 更正：默认 30s 测试超时的这条历史注释原来写的是"在 CI workers=2 全量跑下
// 实测撞过"——实际是**本机** `--workers=2`（worker 数与 CI 一致，机器不是 CI）跑撞到的，
// 不是真实 CI pipeline 的记录；真实 CI trace 逐条 1.3-1.7 秒、0 次超时（见
// `jobs-search-qa.spec.ts` 同款注释的完整交待，那边是这条误署来源问题被发现的地方）。
// 本机撞到是同机同时跑 2 个完整 manager+vite 进程争抢 CPU/IO，跟本文件的判据无关。
test.describe.configure({ timeout: 60_000 })

test.describe('批次 0.5 前置缺陷 · QA 独立验收', () => {
  test('Q1 直开 /jobs/<不存在>：说"不存在"，不是"加载中…"、也不是"加载失败"', async ({ page, stack }) => {
    const api: string[] = []
    recordApi(page, api)
    await login(page, stack)
    await page.goto(stack.baseURL + `/jobs/${NOPE_JOB}`)

    // loading 必须**有限时间结束**——基线会在这里超时（永久"加载中…"）。
    await expect(page.getByText('加载中…')).toHaveCount(0, { timeout: 5_000 })

    const text = await bodyText(page)
    console.log(`[Q1] /api/* 原始响应: ${JSON.stringify(api)}`)
    console.log(`[Q1] 页面文本快照: ${text}`)

    expect(text, '404 必须明确说"不存在"（精确匹配 job-detail 的真实文案，不用宽泛的 /不存在/——那会被页面上任何"已不存在 N"这类无关文本撞上，2026-09-10 在 Q8 上实测撞过一次）').toMatch(/这个构建不存在/)
    expect(text, '404 不该说"加载失败"——那会把用户引向"重试"而不是"查 id"').not.toMatch(/加载失败/)
  })

  test('Q2 minor-1：同一个 id 但 API 返 500 → 说"加载失败"+重试，不是"不存在"', async ({ page, stack }) => {
    const api: string[] = []
    recordApi(page, api)
    await login(page, stack)
    const recover = await injectStatus(page, (u) => u.pathname === `/api/jobs/${NOPE_JOB}`, 500)
    await page.goto(stack.baseURL + `/jobs/${NOPE_JOB}`)

    await expect(page.getByText('加载中…')).toHaveCount(0, { timeout: 5_000 })
    const text = await bodyText(page)
    console.log(`[Q2] /api/* 原始响应: ${JSON.stringify(api)}`)
    console.log(`[Q2] 页面文本快照: ${text}`)

    expect(text, '5xx 必须说"加载失败"').toMatch(/加载失败/)
    expect(text, '5xx 必须给"重试"动作').toMatch(/重试/)
    // 🔴 minor-1 的全部意义就在这一条：把 5xx 也一律说成"不存在"，用户会去查一个
    // 并不存在的 id，而真相是服务端 500——**原因说错，下一步动作也跟着错**（§㉞）。
    expect(text, '5xx 绝不能断言成"不存在"（精确匹配，理由同上）').not.toMatch(/这个构建不存在/)
    await recover()
  })

  test('Q3 minor-2(jobs)：/api/jobs 500 → "加载失败"+重试，不是"没有匹配的构建"；恢复后回到注入前的数据态', async ({ page, stack }) => {
    const api: string[] = []
    recordApi(page, api)
    await login(page, stack)

    // 先取一次"注入前"的数据态——库可能已被同一 worker 里更早的 spec 种过数据。
    await page.goto(stack.baseURL + '/jobs')
    await expect(page.getByText('加载中…')).toHaveCount(0, { timeout: 5_000 })
    const beforeCount = await jobsCount(page)
    console.log(`[Q3] 注入前数据态: 计数器=${beforeCount} 表格行数=${await page.locator('tbody tr').count()}`)

    const recover = await injectStatus(page, (u) => u.pathname === '/api/jobs', 500)
    await page.goto(stack.baseURL + '/jobs')

    await expect(page.getByText('加载中…')).toHaveCount(0, { timeout: 5_000 })
    const failing = await bodyText(page)
    console.log(`[Q3] 注入 500 时 /api/* 原始响应: ${JSON.stringify(api)}`)
    console.log(`[Q3] 失败态页面文本快照: ${failing}`)

    expect(failing, '500 必须说"加载失败"').toMatch(/加载失败/)
    expect(failing, '500 必须给"重试"动作').toMatch(/重试/)
    expect(failing, '500 绝不能渲染成"没有匹配的构建"').not.toMatch(/没有匹配的构建/)
    // Q5 的负对照：500 **不该**跳登录（跳了这里就看不到"加载失败"）。
    expect(new URL(page.url()).pathname, '500 不该跳登录页').not.toBe('/login')

    // 正对照：恢复 200 后必须回到**与注入前一致的数据态**。
    // 🔴 这里刻意**不**断言"回到『没有匹配的构建』"——那在非空库下必然红（见文件头与
    // `jobsCount` 的注释）。改成"与注入前比"之后：
    //   · 「永远显示加载失败」这个更笨实现 ⇒ 上面两条 `toHaveCount(0)` 直接打红；
    //   · 「成功后渲染空白」这个更笨实现 ⇒ 下面"行数=计数器"打红（n>0 时）。
    // 判别力没有被削掉，只是从"必须是空态"换成了"必须与注入前一致"。
    await recover()
    await page.getByRole('button', { name: /重试/ }).first().click()
    await expect(page.getByText(/加载失败/)).toHaveCount(0)
    await expect(page.getByRole('button', { name: /重试/ })).toHaveCount(0)
    const afterCount = await jobsCount(page)
    console.log(`[Q3] 恢复后 /api/* 原始响应: ${JSON.stringify(api)}`)
    console.log(`[Q3] 恢复后页面文本快照: ${await bodyText(page)}`)
    expect(afterCount, '恢复后的条数必须与注入前一致').toBe(beforeCount)
    if (afterCount === 0) {
      await expect(page.getByText(/没有匹配的构建/)).toBeVisible()
    } else {
      await expect(page.getByText(/没有匹配的构建/)).toHaveCount(0)
      // 🔴 2026-09-10 实测踩过一次真 bug（不是环境噪音）：`{total} 条` 计数器统计的是**全部
      // 匹配项**，但表格只渲染**当前这一页**（PAGE_SIZE=20，`pages/jobs.tsx:29`）。之前这条
      // 断言写成"表格行数必须等于 afterCount"，在共享 worker 的 DB 恰好 ≤20 条时凑巧一直是对
      // 的，直到本批（J1/J6/J7）往同一个 DB 里灌了 70+ 条才第一次真正跑到 `total>PAGE_SIZE`
      // 的分支，实测 `afterCount=80` 但 `tbody tr` 只有 20 行——断言本身没考虑分页。
      // 正确判据是"当前页行数 = min(总数, 一页的上限)"，且行数必须非零。
      const rowCount = await page.locator('tbody tr').count()
      expect(rowCount, '有数据时表格不能是空的').toBeGreaterThan(0)
      expect(rowCount, '当前页行数应是 min(总数, 20)——总数超过一页时表格只渲染第 1 页').toBe(Math.min(afterCount, 20))
    }
  })

  test('Q4 minor-2(runners)：/api/runners 500 → "加载失败"，不是"没有 runner"', async ({ page, stack }) => {
    const api: string[] = []
    recordApi(page, api)
    await login(page, stack)

    // 注册一台真实 runner，把"恢复后回到注入前数据态"跑在**非空列表**上。
    // 名字带时间戳：同一 worker 里重复跑不会撞名。
    const runnerName = `qa-q4-runner-${Date.now().toString(36)}`
    const runnerId = await registerRunner(stack.managerUrl, stack.bootstrapKey, runnerName)
    console.log(`[Q4] 已注册 runner ${runnerName} (${runnerId})`)

    // 同 Q3：先取"注入前"的数据态（库可能已被同一 worker 里更早的 spec 种过）。
    await page.goto(stack.baseURL + '/runners')
    await expect(page.getByText('加载中…')).toHaveCount(0, { timeout: 5_000 })
    const beforeCards = await runnerCardCount(page)
    console.log(`[Q4] 注入前卡片数=${beforeCards}`)

    const recover = await injectStatus(page, (u) => u.pathname === '/api/runners', 500)
    await page.goto(stack.baseURL + '/runners')

    await expect(page.getByText('加载中…')).toHaveCount(0, { timeout: 5_000 })
    const failing = await bodyText(page)
    console.log(`[Q4] 注入 500 时 /api/* 原始响应: ${JSON.stringify(api)}`)
    console.log(`[Q4] 失败态页面文本快照: ${failing}`)

    expect(failing, '500 必须说"加载失败"').toMatch(/加载失败/)
    expect(failing, '500 必须给"重试"动作').toMatch(/重试/)
    // 基线把请求失败渲染成"一张卡都没有"，与"真的一台 runner 都没有"同形（§㉟）。
    expect(failing, '500 绝不能渲染成"没有 runner"').not.toMatch(/没有 runner/)

    // 正对照：恢复后必须回到与注入前一致的数据态（同 Q3 的理由，不写死"必须是空态"）。
    await recover()
    await page.getByRole('button', { name: /重试/ }).first().click()
    await expect(page.getByText(/加载失败/)).toHaveCount(0)
    await expect(page.getByRole('button', { name: /重试/ })).toHaveCount(0)
    const afterCards = await runnerCardCount(page)
    console.log(`[Q4] 恢复后页面文本快照: ${await bodyText(page)}`)
    expect(afterCards, '恢复后的卡片数必须与注入前一致').toBe(beforeCards)
    expect(beforeCards, '本用例注册了一台 runner，注入前就该至少有一张卡（否则这一支没被验到）').toBeGreaterThan(0)
    await expect(page.getByText(/没有 runner/)).toHaveCount(0)
    await expect(page.getByText(runnerName), '恢复后那台 runner 必须真的渲染出来').toBeVisible()
  })

  test('Q5 minor-3：已登录页某 API 返 401 → 真的跳到 /login', async ({ page, stack }) => {
    const api: string[] = []
    recordApi(page, api)
    await login(page, stack)

    // 🔴 用**累积的导航事件**判"跳过 /login"，不用 `toHaveURL` 采样。
    // 原因：`redirectToLogin()` 是 `location.href='/login'`（整页跳），而 `login.tsx:24`
    // 在**已登录**时是 `<Navigate to="/" replace />` ⇒ /login 只会存在一瞬就被弹回 `/`。
    // 采样型断言可能整个错过它（§105：轮询采样证明不了"从未出现"，这里连"出现过"都可能漏）。
    const navigations: string[] = []
    page.on('framenavigated', (frame) => {
      if (frame === page.mainFrame()) navigations.push(new URL(frame.url()).pathname)
    })

    // 只注入 /api/jobs（精确路径），**不动** /api/session——否则"没登录"和"401 跳转"就分不开了。
    const recover = await injectStatus(page, (u) => u.pathname === '/api/jobs', 401)
    await page.goto(stack.baseURL + '/jobs')

    // 等 401 真的到达并完成跳转（给整页跳 + 回弹留时间）。
    await page.waitForTimeout(2_000)
    console.log(`[Q5] 导航轨迹（累积）: ${JSON.stringify(navigations)}`)
    console.log(`[Q5] /api/* 原始响应: ${JSON.stringify(api)}`)
    console.log(`[Q5] 结束时的 URL = ${page.url()}`)

    // 判据只有一条：导航轨迹里**出现过** /login。
    // ⚠️ 刻意**不断言 `?returnTo=`**（team-lead 2026-09-10）：那是批次 0 的判据，
    // 写在这里会让批次 0 那条失去判别力。
    // ⚠️ 也刻意**不断言"登录表单可见"**：已登录时 login.tsx 会立刻弹回 `/`，
    // 那条断言是**设计上就假**的（我第一版写了它，在基线/修复后各翻一次车——见文件头）。
    expect(navigations, `导航轨迹里必须出现过 /login（实际：${JSON.stringify(navigations)}）`).toContain('/login')
    await recover()
  })

  test('Q6 手敲 /reports/<不存在>：说"地址不存在"，不是白屏', async ({ page, stack }) => {
    await login(page, stack)
    const docResponses: string[] = []
    page.on('response', (res) => {
      if (res.url().includes('/reports/')) docResponses.push(`${res.status()} ${res.url()}`)
    })
    await page.goto(stack.baseURL + `/reports/${NOPE_REPORT}`)
    await page.waitForTimeout(500) // SPA 异步挂载

    const text = await bodyText(page)
    const html = await page.locator('#root').innerHTML()
    console.log(`[Q6] 文档响应: ${JSON.stringify(docResponses)}`)
    console.log(`[Q6] body 文本长度=${text.length} 内容=${JSON.stringify(text)}`)
    console.log(`[Q6] #root innerHTML 长度=${html.length}`)

    expect(text, '未匹配的路由必须给出"地址不存在"这类明确说明（精确匹配 NotFound 页真实文案）').toMatch(/这个地址不存在/)
    expect(html.length, '#root 不能是空的（白屏）').toBeGreaterThan(0)
  })

  test('Q7 未知顶层路径 /no-such-page：同样要有"不存在"，不是白屏', async ({ page, stack }) => {
    await login(page, stack)
    await page.goto(stack.baseURL + '/no-such-page')
    await page.waitForTimeout(500)
    const text = await bodyText(page)
    const html = await page.locator('#root').innerHTML()
    console.log(`[Q7] body 文本长度=${text.length} 内容=${JSON.stringify(text)}`)
    console.log(`[Q7] #root innerHTML 长度=${html.length}`)
    expect(text, '未匹配的路由必须给出明确说明（精确匹配 NotFound 页真实文案）').toMatch(/这个地址不存在/)
    expect(html.length, '#root 不能是空的（白屏）').toBeGreaterThan(0)
  })

  test('Q8 正对照：/reports 正常渲染（证明 Q6/Q7 的判据不是"整页渲染不出来"）', async ({ page, stack }) => {
    await login(page, stack)
    await page.goto(stack.baseURL + '/reports')
    await expect(page.getByText('加载中…')).toHaveCount(0, { timeout: 5_000 })
    const text = await bodyText(page)
    console.log(`[Q8] 页面文本快照: ${text.slice(0, 400)}`)
    expect(text.length, '/reports 必须正常渲染').toBeGreaterThan(0)
    expect(text, '/reports 是真实路由，不该渲染出 NotFound 页那句"这个地址不存在"').not.toMatch(/这个地址不存在/)
  })

  test('Q9 未登录直开 /no-such-page：落在登录页，且不出现"地址不存在"', async ({ page, stack }) => {
    // ⚠️ 刻意**不调用 login()**——这条要验的正是"未登录"这条路径。
    await page.goto(stack.baseURL + '/no-such-page')
    await page.waitForTimeout(500)

    const text = await bodyText(page)
    console.log(`[Q9] URL = ${page.url()}`)
    console.log(`[Q9] 页面文本快照: ${text}`)

    // ① 真的落在登录页（不是"渲染了 NotFound 但恰好也跳走了"）。
    expect(new URL(page.url()).pathname, '未登录打错地址应落在 /login').toBe('/login')
    await expect(page.getByLabel('token')).toBeVisible()

    // ② 🔴 判别力所在：**不能把"没登录"说成"地址错了"**。
    // 只断言 ① 的话，一个"把兜底路由挪到 RequireAuth 外面"的实现照样能过
    // （它渲染 NotFound，而 NotFound 里若恰好有跳登录的按钮就更像"过了"）。
    expect(text, '未登录时不能渲染"这个地址不存在"——那会把"没登录"说成"地址错了"').not.toMatch(/这个地址不存在/)
  })
})
