// manager/web/e2e/entity-deeplinks-qa.spec.ts —— 批次 2（实体深链接）独立验收（QA）
//
// 【为什么与 developer 的自验分开】不读 developer 的自验脚本，独立设计断言（同 jobs-search-qa
// / routing-defects-qa / login-returnto-qa 三个文件的纪律）。
//
// 【三个实体，语义不同，不能用同一套断言糊过去】
//   runner ：①直开显卡片 ②不存在→"这个地址不对——没有这台 runner。" ②b 已退役→"已于 X 退役"
//            （文案与②不同，且不渲染任何状态变更操作） ③返回列表 ④500→加载失败 ⑤readonly→
//            "需要 admin 权限才能启用/禁用这台 runner"
//   project：① ② ③ ④ ⑤ 同构，无 ②b（归档是可逆状态，永远落 ready，不走 retired 分支）
//   relay  ：① ③ ④ ⑤ 同构，无 ②b；② 的文案【必须不同于 runner】——relay 的移除在
//            GET /api/relays 里结构性不可见，文案必须诚实承认"不存在"和"已被移除"分不开
//            （"这个地址不对，或者对应的 relay 已被移除。"），不能像 runner 那样自信断言。
//
// 【判据①的"刷新不 404"这一半——结构性不可验，如实记录，不绕过去凑】
// `playwright.config.ts` 的 chromium 项目跑在 Vite dev server 上，Vite dev 自带 SPA 回落，
// 不管生产 `manager/web-server/server.mjs` 怎么写，chromium 项目里"刷新深链接页面"都会通过
// ——这条测不出真实生产行为，`docs/design/31` 批次 2 判据①原文已经点明这一点。`packaging`
// project 的 `testMatch: /packaging\.spec\.ts/` 指向一个不存在的文件（`--project=packaging`
// → `No tests found`），developer 已经在汇报里如实写"手工验"而不是"已验证"，这里同样处理：
//
// 【2026-09-10 手工验证，原始命令与输出】构建生产前端产物后，真实起一次 `server.mjs`
// （`STATIC_ROOT` 指向刚 build 出的 `dist/`），直接 curl 三条新深链接路径：
//   $ npm run build   （tsc -b && vite build，产出 manager/web/dist/）
//   $ PORT=18099 STATIC_ROOT=<dist> BACKEND_HOST=127.0.0.1 BACKEND_PORT=1 node server.mjs &
//   $ curl -s -o /tmp/r1.html -w "HTTP=%{http_code}\n" http://127.0.0.1:18099/runners/some-fake-id-abc123
//     → HTTP=200；diff /tmp/r1.html <(curl .../index.html) → 完全相同（真的回落到了 index.html，
//       不是凑巧也返回 200 的别的东西）
//   $ curl .../projects/xxx → HTTP=200   $ curl .../relays/xxx → HTTP=200
//   正对照：curl .../install.sh → HTTP=200，但内容是真实 shell 脚本、不等于 index.html
//     （证明 `NO_SPA_FALLBACK_PATHS` 精确路径白名单机制没有被这次改动误伤，深链接回落
//     只对没在白名单里的路径生效，符合 `resolveStaticPath` 的设计）。
// ⇒ 生产 `server.mjs` 对三条新路由的 SPA 回落行为已手工核实为真，**但这不是自动化断言**，
// CI 跑这份文件不会重跑这个验证——如果 `server.mjs` 未来被改动，需要重新手工验一次或者
// 补 `e2e/packaging.spec.ts`（后者是这条判据结构性缺口的真正修法，不在本次任务范围）。

import { test, expect, type Page } from './fixtures/stack'
import { makeAdminClient } from './fixtures/manager'
import { apiReq, assertOk, adminCookie } from './fixtures/jobs'
import { loginButton } from './helpers/login'
import { expectApplicationShell } from './helpers/assertions'

function freshName(tag: string): string {
  return `e2e-entity-${tag}-${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 6)}`
}

async function login(page: Page, stack: { baseURL: string; bootstrapKey: string }): Promise<void> {
  await page.goto(stack.baseURL + '/login')
  await page.getByLabel('token').fill(stack.bootstrapKey)
  await loginButton(page).click()
  await expectApplicationShell(page)
}

async function loginWithToken(page: Page, stack: { baseURL: string }, token: string): Promise<void> {
  await page.goto(stack.baseURL + '/login')
  await page.getByLabel('token').fill(token)
  await loginButton(page).click()
  await expectApplicationShell(page)
}

/** `apiReq`（fixtures/jobs.ts）的方法枚举没有 PATCH——本文件需要 PATCH 来禁用 runner /
 *  归档 project，不改共享 fixture（避免影响其它 spec），本地补一个同构的最小实现。 */
async function apiPatch(base: string, path: string, cookie: string, body: unknown): Promise<{ status: number; text: string }> {
  const res = await fetch(base + path, {
    method: 'PATCH',
    headers: { 'Content-Type': 'application/json', Cookie: cookie },
    body: JSON.stringify(body),
  })
  return { status: res.status, text: await res.text() }
}

async function registerRunner(base: string, bootstrapKey: string, name: string): Promise<string> {
  const r = await apiReq(base, 'POST', '/v1/runners/register', {
    token: bootstrapKey,
    body: { name, hostname: name, httpUrl: 'http://127.0.0.1:1', labels: [], maxConcurrent: 1, workspaceRoot: '/srv/forge', tags: [] },
  })
  assertOk(r, `注册 runner ${name}`)
  return r.json!.runnerId as string
}

/** 真实退役一台 runner：`lib/runner-removal-policy.ts` 要求移除前**必须先禁用**
 *  （state !== 'disabled' 直接 400 WRONG_STATE），所以是 PATCH disabled → DELETE 两步，
 *  不是单次调用。`confirmFreshHeartbeat=true`：刚注册的 runner 从未真实发送过心跳，
 *  `lastHeartbeatAt` 是 null，理论上不会撞心跳新鲜检查，但显式带上更稳妥、不依赖这个假设。 */
async function retireRunner(base: string, cookie: string, runnerId: string): Promise<void> {
  const patchRes = await apiPatch(base, `/api/runners/${runnerId}`, cookie, { state: 'disabled' })
  if (patchRes.status !== 200) throw new Error(`禁用 runner ${runnerId} 失败: HTTP ${patchRes.status} ${patchRes.text}`)
  const delRes = await apiReq(base, 'DELETE', `/api/runners/${runnerId}?confirmFreshHeartbeat=true`, { cookie })
  if (delRes.status !== 204) throw new Error(`退役 runner ${runnerId} 失败: HTTP ${delRes.status} ${delRes.text}`)
}

/** 真实创建一条 relay（POST /api/relays，admin-only）。用 https 前缀避开
 *  `FORGE_ALLOW_HTTP_RELAY` 环境开关（测试栈默认不设它，http URL 会被 `assertRelayUrlAllowed`
 *  拒绝）——不依赖环境变量配置，更稳。 */
async function createRelay(base: string, cookie: string, url: string): Promise<{ id: string; url: string }> {
  const res = await apiReq(base, 'POST', '/api/relays', { cookie, body: { url } })
  assertOk(res, `创建 relay ${url}`)
  return { id: res.json!.id as string, url: res.json!.url as string }
}

async function createProject(base: string, bootstrapKey: string, name: string): Promise<{ id: string; name: string; token: string }> {
  const admin = await makeAdminClient(base, bootstrapKey)
  const project = await admin.createProject(name)
  return project
}

/** 按状态码注入响应（同 routing-defects-qa.spec.ts 的 injectStatus）。
 *  🔴 `page.route`/`page.unroute` 必须收到同一个函数实例，否则 unroute 静默不生效。 */
async function injectStatus(page: Page, matches: (url: URL) => boolean, status: number): Promise<() => Promise<void>> {
  const predicate = (url: URL) => matches(url)
  await page.route(predicate, (route) =>
    route.fulfill({ status, contentType: 'application/json', body: JSON.stringify({ error: 'qa injected', code: 'INTERNAL' }) }),
  )
  return () => page.unroute(predicate)
}

function bodyText(page: Page): Promise<string> {
  return page.locator('body').innerText()
}

test.describe.configure({ timeout: 60_000 })

test.describe('批次 2：实体深链接 · QA 独立验收', () => {
  test.describe('runner', () => {
    test('Runner-① 直开真实 id：显示这台 runner 的卡片', async ({ page, stack }) => {
      const name = freshName('r1')
      const runnerId = await registerRunner(stack.managerUrl, stack.bootstrapKey, name)
      await login(page, stack)
      await page.goto(stack.baseURL + `/runners/${runnerId}`)
      await expect(page.getByText('加载中…')).toHaveCount(0, { timeout: 5_000 })
      console.log(`[Runner-①] URL = ${page.url()}`)
      await expect(page.getByRole('heading', { name }), '必须真的显示这台 runner 的名字').toBeVisible()
      // 反向：判别力所在——一个"重定向到 /runners 并滚动到那张卡"的更笨实现会让这条通过，
      // 但真的通过还得靠下面 ② 打不过它才算数（design/31 原文的"更笨的实现"提示）。
      const text = await bodyText(page)
      expect(text, '正常显示时不该同时出现"不对"/"退役"这类异常文案').not.toMatch(/这个地址不对|已于.*退役/)
    })

    test('Runner-② 不存在 id：显式"这个地址不对——没有这台 runner"，不是空白/静默跳转', async ({ page, stack }) => {
      await login(page, stack)
      await page.goto(stack.baseURL + '/runners/run_definitely_missing_xyz')
      await expect(page.getByText('加载中…')).toHaveCount(0, { timeout: 5_000 })
      const text = await bodyText(page)
      console.log(`[Runner-②] 页面文本快照: ${text}`)
      expect(text, '必须精确匹配 runner 的 not-found 文案').toMatch(/这个地址不对——没有这台 runner/)
      // 判别力所在（②b 的反向对照）：不存在与已退役必须是两句不同的话，这里不该提到"退役"。
      expect(text, '不存在不能提到"退役"——那是 ②b 才该出现的文案').not.toMatch(/退役/)
      // 🔴 not-found 态下页面同时有两个"回 Runners 列表"链接（顶部常驻的 "← 回 Runners 列表"
      // + NotFoundPanel 里的按钮），正则不带 exact 会撞两个都匹配——用 exact 精确点
      // NotFoundPanel 里那个（它是判据②明确要求的"回列表链接"本体）。
      await page.getByRole('link', { name: '回 Runners 列表', exact: true }).click()
      await expect(page).toHaveURL(stack.baseURL + '/runners')
    })

    test('Runner-②b 已退役 id：文案与②不同（"已于 X 退役"），且不渲染任何状态变更操作', async ({ page, stack }) => {
      const cookie = await adminCookie(stack.managerUrl, stack.bootstrapKey)
      const name = freshName('r2b')
      const runnerId = await registerRunner(stack.managerUrl, stack.bootstrapKey, name)
      await retireRunner(stack.managerUrl, cookie, runnerId)
      console.log(`[Runner-②b] 已退役 runnerId = ${runnerId}`)

      await login(page, stack)
      await page.goto(stack.baseURL + `/runners/${runnerId}`)
      await expect(page.getByText('加载中…')).toHaveCount(0, { timeout: 5_000 })
      const text = await bodyText(page)
      console.log(`[Runner-②b] 页面文本快照: ${text}`)
      // 判别力核心：退役必须说"已于 X 退役"，不能被一个"更笨的实现"合并成跟 ② 一样的
      // "不存在或已退役"这种含糊话——两句必须互斥。
      expect(text, '已退役必须出现"已于…退役"这句独立文案').toMatch(/已于.*退役/)
      expect(text, '已退役绝不能说成"这个地址不对"——那会让用户去查一个链接输错，而真相是这台机器真实存在过').not.toMatch(/这个地址不对/)
      // docs/design/30 §36-37：退役是不可逆操作，UI 不该给出一个点了必定 400/409 的入口。
      await expect(page.getByRole('button', { name: /启用|禁用/ }), '退役卡片不该出现任何状态变更按钮').toHaveCount(0)
    })

    test('Runner-③ 从列表点进详情再返回，回到列表', async ({ page, stack }) => {
      const name = freshName('r3')
      await registerRunner(stack.managerUrl, stack.bootstrapKey, name)
      await login(page, stack)
      await page.goto(stack.baseURL + '/runners')
      await expect(page.getByText('加载中…')).toHaveCount(0, { timeout: 5_000 })
      await page.getByRole('heading', { name, level: 2 }).click()
      await expect(page.getByRole('heading', { name, level: 1 }), '必须真的进入这台 runner 的详情页').toBeVisible()
      console.log(`[Runner-③] 进详情页 URL = ${page.url()}`)
      await page.getByRole('link', { name: /回 Runners 列表/ }).click()
      await expect(page).toHaveURL(stack.baseURL + '/runners')
      console.log(`[Runner-③] 返回后 URL = ${page.url()}`)
    })

    test('Runner-④ GET /api/runners?includeRetired=true 返 500：必须"加载失败"+重试，不是"这个地址不对"', async ({ page, stack }) => {
      const name = freshName('r4')
      const runnerId = await registerRunner(stack.managerUrl, stack.bootstrapKey, name)
      await login(page, stack)
      const recover = await injectStatus(page, (u) => u.pathname === '/api/runners' && u.searchParams.get('includeRetired') === 'true', 500)
      await page.goto(stack.baseURL + `/runners/${runnerId}`)
      await expect(page.getByText('加载中…')).toHaveCount(0, { timeout: 5_000 })
      const text = await bodyText(page)
      console.log(`[Runner-④] 失败态页面文本快照: ${text}`)
      expect(text, '500 必须说"加载失败"').toMatch(/加载失败/)
      expect(text, '500 必须给"重试"动作').toMatch(/重试/)
      // 判别力所在：这正是 design/31 §17.1 #3 点名的既有缺陷同构——请求失败绝不能被断言成
      // "不存在"（原因说错，下一步动作也跟着错）。
      expect(text, '500 绝不能渲染成"这个地址不对"').not.toMatch(/这个地址不对/)
      await recover()
      await page.getByRole('button', { name: /重试/ }).click()
      await expect(page.getByText(/加载失败/)).toHaveCount(0, { timeout: 5_000 })
      await expect(page.getByRole('heading', { name }), '恢复后必须真的显示这台 runner').toBeVisible()
    })

    test('Runner-⑤ readonly 打开同一条链接：admin-only 操作位置必须留显式文案，不是空白', async ({ page, stack }) => {
      const admin = await makeAdminClient(stack.managerUrl, stack.bootstrapKey)
      const readonlyName = freshName('r5-token')
      const readonly = await admin.createReadonlyToken(readonlyName)
      const name = freshName('r5')
      const runnerId = await registerRunner(stack.managerUrl, stack.bootstrapKey, name)

      await loginWithToken(page, stack, readonly.token)
      // 🔴 `layout.tsx:108-112`：page token 有 `name` 时**优先显示那个 name**，"readonly 会话"
      // 只在 `session.name` 为空时才出现——创建 token 时传了名字，这里就该断言那个名字，
      // 不是断言"readonly 会话"这句字面文案（第一版栽在这上面：token 有名字，断言永远等不到）。
      await expect(page.getByText(readonlyName), '前置条件：必须真的以这个 readonly token 登录').toBeVisible()
      await page.goto(stack.baseURL + `/runners/${runnerId}`)
      await expect(page.getByText('加载中…')).toHaveCount(0, { timeout: 5_000 })
      console.log(`[Runner-⑤] 页面文本快照: ${await bodyText(page)}`)
      await expect(page.getByText('需要 admin 权限才能启用/禁用这台 runner'), 'readonly 必须看到这句显式文案，不是渲染一个空白/"—"').toBeVisible()
      await expect(page.getByRole('button', { name: /启用|禁用/ }), 'readonly 不该看到任何真的能点的状态变更按钮').toHaveCount(0)
    })
  })

  test.describe('project', () => {
    test('Project-① 直开真实 id：显示这个项目的卡片', async ({ page, stack }) => {
      const name = freshName('p1')
      const project = await createProject(stack.managerUrl, stack.bootstrapKey, name)
      await login(page, stack)
      await page.goto(stack.baseURL + `/projects/${project.id}`)
      await expect(page.getByText('加载中…')).toHaveCount(0, { timeout: 5_000 })
      console.log(`[Project-①] URL = ${page.url()}`)
      await expect(page.getByRole('heading', { name }), '必须真的显示这个项目的名字').toBeVisible()
      const text = await bodyText(page)
      expect(text).not.toMatch(/这个地址不对/)
    })

    test('Project-② 不存在 id：显式"这个地址不对——没有这个项目"', async ({ page, stack }) => {
      await login(page, stack)
      await page.goto(stack.baseURL + '/projects/prj_definitely_missing_xyz')
      await expect(page.getByText('加载中…')).toHaveCount(0, { timeout: 5_000 })
      const text = await bodyText(page)
      console.log(`[Project-②] 页面文本快照: ${text}`)
      expect(text, '必须精确匹配 project 的 not-found 文案').toMatch(/这个地址不对——没有这个项目/)
      // 同 Runner-② 的注释：not-found 态下有两个"回 Projects 列表"链接，用 exact 精确点
      // NotFoundPanel 里的那个。
      await page.getByRole('link', { name: '回 Projects 列表', exact: true }).click()
      await expect(page).toHaveURL(stack.baseURL + '/projects')
    })

    test('Project-③ 从列表点进详情再返回，回到列表', async ({ page, stack }) => {
      const name = freshName('p3')
      await createProject(stack.managerUrl, stack.bootstrapKey, name)
      await login(page, stack)
      await page.goto(stack.baseURL + '/projects')
      await expect(page.getByText('加载中…')).toHaveCount(0, { timeout: 5_000 })
      await page.getByRole('link', { name }).click()
      await expect(page.getByRole('heading', { name, level: 1 }), '必须真的进入这个项目的详情页').toBeVisible()
      console.log(`[Project-③] 进详情页 URL = ${page.url()}`)
      await page.getByRole('link', { name: /回 Projects 列表/ }).click()
      await expect(page).toHaveURL(stack.baseURL + '/projects')
    })

    test('Project-④ GET /api/projects 返 500：必须"加载失败"+重试，不是"不存在"', async ({ page, stack }) => {
      const name = freshName('p4')
      const project = await createProject(stack.managerUrl, stack.bootstrapKey, name)
      await login(page, stack)
      const recover = await injectStatus(page, (u) => u.pathname === '/api/projects', 500)
      await page.goto(stack.baseURL + `/projects/${project.id}`)
      await expect(page.getByText('加载中…')).toHaveCount(0, { timeout: 5_000 })
      const text = await bodyText(page)
      console.log(`[Project-④] 失败态页面文本快照: ${text}`)
      expect(text, '500 必须说"加载失败"').toMatch(/加载失败/)
      expect(text, '500 必须给"重试"动作').toMatch(/重试/)
      expect(text, '500 绝不能渲染成"这个地址不对"').not.toMatch(/这个地址不对/)
      await recover()
      await page.getByRole('button', { name: /重试/ }).click()
      await expect(page.getByText(/加载失败/)).toHaveCount(0, { timeout: 5_000 })
      await expect(page.getByRole('heading', { name })).toBeVisible()
    })

    test('Project-⑤ readonly 打开同一条链接：admin-only 操作位置必须留显式文案', async ({ page, stack }) => {
      const admin = await makeAdminClient(stack.managerUrl, stack.bootstrapKey)
      const readonlyName = freshName('p5-token')
      const readonly = await admin.createReadonlyToken(readonlyName)
      const name = freshName('p5')
      const project = await createProject(stack.managerUrl, stack.bootstrapKey, name)

      await loginWithToken(page, stack, readonly.token)
      // 见 Runner-⑤ 那条注释：token 有 name 时 layout 优先显示 name，不是"readonly 会话"字面文案。
      await expect(page.getByText(readonlyName)).toBeVisible()
      await page.goto(stack.baseURL + `/projects/${project.id}`)
      await expect(page.getByText('加载中…')).toHaveCount(0, { timeout: 5_000 })
      console.log(`[Project-⑤] 页面文本快照: ${await bodyText(page)}`)
      await expect(page.getByText('需要 admin 权限才能归档/恢复这个项目'), 'readonly 必须看到这句显式文案').toBeVisible()
      await expect(page.getByRole('button', { name: /归档|恢复/ })).toHaveCount(0)
    })
  })

  test.describe('relay', () => {
    test('Relay-① 直开真实 id：显示这条 relay 的卡片', async ({ page, stack }) => {
      const cookie = await adminCookie(stack.managerUrl, stack.bootstrapKey)
      const url = `https://relay-${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 6)}.e2e-test.invalid:3340`
      const relay = await createRelay(stack.managerUrl, cookie, url)
      await login(page, stack)
      await page.goto(stack.baseURL + `/relays/${relay.id}`)
      await expect(page.getByText('加载中…')).toHaveCount(0, { timeout: 5_000 })
      console.log(`[Relay-①] URL = ${page.url()}`)
      await expect(page.getByRole('heading', { name: relay.url }), '必须真的显示这条 relay 的 URL').toBeVisible()
      const text = await bodyText(page)
      expect(text).not.toMatch(/这个地址不对/)
    })

    test('Relay-② 不存在 id：文案必须诚实承认歧义，且【精确不同于 runner 的文案】', async ({ page, stack }) => {
      await login(page, stack)
      await page.goto(stack.baseURL + '/relays/rl_definitely_missing_xyz')
      await expect(page.getByText('加载中…')).toHaveCount(0, { timeout: 5_000 })
      const text = await bodyText(page)
      console.log(`[Relay-②] 页面文本快照: ${text}`)
      // relay 的移除在 GET /api/relays 里结构性不可见——文案不能像 runner 那样自信地说
      // "这个地址不对"，必须承认"也可能是已被移除"这个歧义。
      expect(text, '必须精确匹配 relay 的 not-found 文案（承认歧义）').toMatch(/这个地址不对，或者对应的 relay 已被移除/)
      // 判别力所在（这是 team-lead 明确要求的跨实体对照）：不能是 runner 那句话原样照抄。
      expect(text, 'relay 的 not-found 文案不能是 runner 那句"这个地址不对——没有这台 runner"').not.toMatch(/这个地址不对——没有这台 runner/)
      // 同 Runner-② 的注释：not-found 态下有两个"回 Relays 列表"链接，用 exact 精确点
      // NotFoundPanel 里的那个。
      await page.getByRole('link', { name: '回 Relays 列表', exact: true }).click()
      await expect(page).toHaveURL(stack.baseURL + '/relays')
    })

    test('Relay-③ 从列表点进详情再返回，回到列表', async ({ page, stack }) => {
      const cookie = await adminCookie(stack.managerUrl, stack.bootstrapKey)
      const url = `https://relay-${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 6)}.e2e-test.invalid:3340`
      const relay = await createRelay(stack.managerUrl, cookie, url)
      await login(page, stack)
      await page.goto(stack.baseURL + '/relays')
      await expect(page.getByText('加载中…')).toHaveCount(0, { timeout: 5_000 })
      await page.getByRole('link', { name: relay.url }).click()
      await expect(page.getByRole('heading', { name: relay.url, level: 1 }), '必须真的进入这条 relay 的详情页').toBeVisible()
      console.log(`[Relay-③] 进详情页 URL = ${page.url()}`)
      await page.getByRole('link', { name: /回 Relays 列表/ }).click()
      await expect(page).toHaveURL(stack.baseURL + '/relays')
    })

    test('Relay-④ GET /api/relays 返 500：必须"加载失败"+重试，不是不存在/已被移除', async ({ page, stack }) => {
      const cookie = await adminCookie(stack.managerUrl, stack.bootstrapKey)
      const url = `https://relay-${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 6)}.e2e-test.invalid:3340`
      const relay = await createRelay(stack.managerUrl, cookie, url)
      await login(page, stack)
      const recover = await injectStatus(page, (u) => u.pathname === '/api/relays', 500)
      await page.goto(stack.baseURL + `/relays/${relay.id}`)
      await expect(page.getByText('加载中…')).toHaveCount(0, { timeout: 5_000 })
      const text = await bodyText(page)
      console.log(`[Relay-④] 失败态页面文本快照: ${text}`)
      expect(text, '500 必须说"加载失败"').toMatch(/加载失败/)
      expect(text, '500 必须给"重试"动作').toMatch(/重试/)
      expect(text, '500 绝不能渲染成 not-found 那句话').not.toMatch(/这个地址不对，或者对应的 relay 已被移除/)
      await recover()
      await page.getByRole('button', { name: /重试/ }).click()
      await expect(page.getByText(/加载失败/)).toHaveCount(0, { timeout: 5_000 })
      await expect(page.getByRole('heading', { name: relay.url })).toBeVisible()
    })

    test('Relay-⑤ readonly 打开同一条链接：admin-only 操作位置必须留显式文案', async ({ page, stack }) => {
      const admin = await makeAdminClient(stack.managerUrl, stack.bootstrapKey)
      const readonlyName = freshName('rl5-token')
      const readonly = await admin.createReadonlyToken(readonlyName)
      const cookie = await adminCookie(stack.managerUrl, stack.bootstrapKey)
      const url = `https://relay-${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 6)}.e2e-test.invalid:3340`
      const relay = await createRelay(stack.managerUrl, cookie, url)

      await loginWithToken(page, stack, readonly.token)
      // 见 Runner-⑤ 那条注释：token 有 name 时 layout 优先显示 name，不是"readonly 会话"字面文案。
      await expect(page.getByText(readonlyName)).toBeVisible()
      await page.goto(stack.baseURL + `/relays/${relay.id}`)
      await expect(page.getByText('加载中…')).toHaveCount(0, { timeout: 5_000 })
      console.log(`[Relay-⑤] 页面文本快照: ${await bodyText(page)}`)
      await expect(page.getByText('需要 admin 权限才能删除这条 relay'), 'readonly 必须看到这句显式文案').toBeVisible()
      await expect(page.getByRole('button', { name: '删除' })).toHaveCount(0)
    })
  })

  test('Cross-1 🔴 runner 与 relay 的"不存在"文案必须精确不同（不是三个实体套同一个组件）', async ({ page, stack }) => {
    await login(page, stack)

    await page.goto(stack.baseURL + '/runners/run_definitely_missing_xyz')
    await expect(page.getByText('加载中…')).toHaveCount(0, { timeout: 5_000 })
    const runnerText = await bodyText(page)

    await page.goto(stack.baseURL + '/relays/rl_definitely_missing_xyz')
    await expect(page.getByText('加载中…')).toHaveCount(0, { timeout: 5_000 })
    const relayText = await bodyText(page)

    console.log(`[Cross-1] runner not-found 片段: ${runnerText.match(/这个地址不对[^。]*。/)?.[0]}`)
    console.log(`[Cross-1] relay  not-found 片段: ${relayText.match(/这个地址不对[^。]*。/)?.[0]}`)

    const runnerMsg = runnerText.match(/这个地址不对[^。]*。/)?.[0]
    const relayMsg = relayText.match(/这个地址不对[^。]*。/)?.[0]
    expect(runnerMsg, 'runner 的 not-found 消息必须存在').toBeDefined()
    expect(relayMsg, 'relay 的 not-found 消息必须存在').toBeDefined()
    // 判别力核心：这是 team-lead 明确要求的对照——如果实现偷懒把两个实体套同一句文案
    // （比如都写成"这个地址不对"就完事），这条必须抓住它。
    expect(runnerMsg, 'runner 与 relay 的 not-found 文案不能相同——relay 结构上分不清"不存在"与"已被移除"，必须诚实承认这一点，runner 可以自信地说"不存在"').not.toBe(relayMsg)
  })
})
