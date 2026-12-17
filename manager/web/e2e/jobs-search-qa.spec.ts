// manager/web/e2e/jobs-search-qa.spec.ts —— 批次 1（`/jobs` 筛选与分页进 URL）独立验收（QA）
//
// 【为什么与 developer 的 `/tmp` 自证脚本分开】developer 已用临时脚本自验 7/7 PASS，但那是
// 实现者自证，不是验收（custom.md：qa 不外包，即便 developer 说验过仍以独立复测为准）。
// 本文件在 e2e 套件里独立设计断言，不读那份脚本。
//
// 【判据矩阵，每条标注它挡住哪个"更笨的实现"（§㊸）】
//   J1 直开 `?status=…&project=…&page=2`     → 下拉/页码/表格内容三者都对齐 URL
//      挡：「只把 URL 当初始值读一次」——那种实现能过初次渲染，但下面 J3 会先把它打死
//   J2 点详情再点"返回"                       → 回到【带筛选的】列表，不是裸 `/jobs`
//   J3 浏览器后退                              → 🔴 下拉本身的值必须回退，不能只退 URL
//      挡：「push 但从不回读 URL 进本地 state」——旧 `reports.tsx` 单向同步形态正是这个洞
//   J4 `?status=<非法值>`                     → 出现横幅，且 URL 里的非法值原样还在
//   J5 `?page=9999`                            → "超出范围"提示，不是静默回第 1 页
//   J6 第 3 页改筛选                           → 落在第 1 页，且不出现越界横幅
//   J7 零参数直开 `/jobs`                      → 三个下拉都是"全部"、页码不出现（只有 1 页）
//
// 【DB 隔离】`stack` 是 worker 作用域，同 worker 里更早的 spec 会往同一个 DB 种数据
// （上一轮 qa 在 Q3/Q4 上踩过）。这里**每个 test 建一个带时间戳的独立 project**，
// URL 里始终带 `project=<该名字>`，从结构上排除跨用例/跨文件的数据污染，不依赖"库是空的"。
//
// 【状态选择】判据原文举的例子是 `status=failed`，但 `failed` 需要一次真实构建执行失败，
// 在没有真实 runner 执行构建的测试栈里造不出来。本文件改用 `waiting`/`canceled` 两个真实
// 可达的状态验证 URL⇄UI 同步这件事本身，判据的实质（能不能正确分流 4 态、能不能双向同步）
// 与用哪个状态字面值无关。
//
// 🔴 **`submitBuild` 不保证落 waiting、也不保证【留在】waiting——这是本文件挖到的一个真实
// 环境噪音，写进这里免得下一个人重踩**：
// ⚠️ **观测条件要说准（2026-09-10 更正）**：下面那句"几乎必现"是**本机** `--workers=2`
// （与 CI 同 worker 数，但不是在 CI 上）的观测。**真实 CI 上没有观测到过它兑现**
// ——两条 trace 逐条 1.3–1.7s、0 次 goto 超时，见 `test.describe.configure` 上方那段。
// 机制本身在 CI 上同样成立（那台幽灵 runner 确实在消耗队列），**只是量级没到**。
// `fixtures/jobs.ts` 文档写「测试栈里不注册 runner，提交必然落 waiting」，这话只在
// **没有任何 spec 在同一个 worker 里注册过在线 runner**时成立。2026-09-10 实测（用
// `npx playwright test --workers=2` 复现，跟 CI 的 worker 数一致）：若同一 worker 更早跑过
// `jobs-endpoint-filter-label.spec.ts`（它注册了一台 httpUrl 不可达的"在线"runner），
// 那台 runner 不是"提交那一刻抓一次就完了"，而是**持续在整个共享 DB 范围内消耗 waiting
// 队列**（约每次租约到期转 `expired`、slot 释放就再抓下一条，不区分是哪个项目提交的）——
// 一条在提交时刻确认过是 waiting 的 job，几秒之后再查后端就可能已经变成别的状态。这跟本批
// 改动（URL⇄UI 同步）完全无关，是"worker 作用域共享同一个 manager 进程"的副作用（同一族：
// 上一轮 qa 记的"DB 会被更早的 spec 种数据"是**静态**污染，这次是**持续消耗**，处理方式不
// 一样：静态污染可以"多算一个 delta"绕过，持续消耗必须换一个不会被动的维度）。
// ⇒ 本文件的应对分两层：① J1/J6 不假定"提交的第几条是什么状态"，改成先查后端真实
// 状态/真实分页结果再断言（动态 `totalPages`/`page2Markers`）；② J2/J3 需要"一条稳定不变
// 的记录"来测 URL⇄UI 同步本身，**status 字段会被这个后台进程动，`clientEndpointId` 不会**
// （它是创建时定死的展示字段，没有任何调度逻辑会改写它）——改用它做筛选维度，判据本身
// （下拉必须真的回读 URL）与用哪个筛选字段无关，但不再暴露在这个噪音下。

import { test, expect, type Page } from './fixtures/stack'
import { makeAdminClient } from './fixtures/manager'
import { submitBuild, apiReq, assertOk, BUILD_CONFIG, type CreatedProject } from './fixtures/jobs'
import { loginButton } from './helpers/login'
import { expectApplicationShell } from './helpers/assertions'

async function login(page: Page, stack: { baseURL: string; bootstrapKey: string }): Promise<void> {
  await page.goto(stack.baseURL + '/login')
  await page.getByLabel('token').fill(stack.bootstrapKey)
  await loginButton(page).click()
  await expectApplicationShell(page)
}

function freshProjectName(tag: string): string {
  return `e2e-jobs-search-${tag}-${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 6)}`
}

/** 依次提交 n 条 build（序号 001..00n 编进 marker，保证创建顺序=序号顺序）。**不保证全部落
 *  waiting**——见文件头「状态选择」一节；调用方需要用真实的 waiting 集合而不是假定的全集。 */
async function submitSequential(base: string, project: CreatedProject, prefix: string, n: number): Promise<string[]> {
  const markers: string[] = []
  const results: Array<{ marker: string; jobId: string; status: string }> = []
  for (let i = 1; i <= n; i++) {
    const marker = `${prefix}-${String(i).padStart(3, '0')}`
    const r = await submitBuild(base, project, marker)
    markers.push(marker)
    results.push({ marker, jobId: r.jobId, status: r.status })
  }
  const nonWaiting = results.filter((r) => r.status !== 'waiting')
  if (nonWaiting.length > 0) {
    // §㊺：原始事实先打出来——如果提交那一刻就不是 waiting，后面任何"少一条"都不该
    // 归咎于列表/分页逻辑，根子在这里。
    console.log(`[submitSequential:${prefix}] 🔴 提交时状态不是 waiting: ${JSON.stringify(nonWaiting)}`)
  }
  return markers
}


/** 表格里某一行是否存在（按 marker 命中 `command` 文本，列表没有 jobId 列——沿用既有 spec 的定位法）。 */
function rowByMarker(page: Page, marker: string) {
  return page.locator(`tbody tr:has-text("${marker}")`)
}

async function gotoJobs(page: Page, stack: { baseURL: string }, search: string, opts: { timeoutMs?: number } = {}): Promise<void> {
  // 🔴 不用 `waitUntil: 'networkidle'`——`networkidle` 会等"网络安静 500ms"，跟页面是否真的
  // 就绪无关；真正的就绪信号是下面两行（heading 可见 + "加载中…"消失）。
  // J7（零参数、无 project 过滤）机制上确实比 J1-J6 更重：`GET /api/jobs` 零过滤时后端要算
  // 全库 total，前端还并发拉 workspaces/runners/最近 100 条 jobs 三个查询——理论上数据量越大
  // 越慢。但 2026-09-10 team-lead 从真实 CI trace（job 2080249，pipeline 539864）里取的逐条
  // 耗时显示**这个机制在当前测试规模下没有兑现**：J1-J7 在 CI 上全部 1.3-1.7 秒，J7（1.3s）
  // 跟 J1-J6 完全同量级，没有任何特殊之处，整个 job 84-118 秒。⇒ 机制推理是对的，量级没到——
  // 不给 J7 单独加超时预算，见下面 J7 test 里那条注释的完整交待。
  //
  // 🔴 2026-09-10 team-lead 复核指出的真实缺陷（③）：`opts.timeoutMs` 曾被当成"每一步各自的
  // 超时"，三步顺序 `await`，最坏情况是三步各自都顶满——旧写法 `const t = opts.timeoutMs ?? 45_000`
  // 配三次 `{ timeout: t }`，最坏耗时 3×45s=135s，而 `test.describe.configure({ timeout: 60_000 })`
  // 只给 60s，数学上永远凑不出来（调大 `timeoutMs` 只会让最坏情况更差，不是解法）。
  // ⇒ 改成**总预算三分**：`opts.timeoutMs` 语义变成"这次调用整体最多花多久"，三步各分到
  // `total/3`，最坏耗时 = `total`，不再是 `3×total`。默认总预算 30s——与 Playwright 自己
  // `page.goto` 的默认导航超时同量级，CI 实测 1.3-1.7s 对它已有约 20 倍余量，且与下面
  // `test.describe.configure({ timeout: 60_000 })` 之间留出真实的 30s 余量给每条用例自己的
  // submitBuild 循环/UI 交互（不是凑巧够用）。
  const total = opts.timeoutMs ?? 30_000
  const step = Math.floor(total / 3)
  await page.goto(stack.baseURL + '/jobs' + search, { timeout: step })
  await expect(page.getByRole('heading', { name: '构建' })).toBeVisible({ timeout: step })
  await expect(page.getByText('加载中…')).toHaveCount(0, { timeout: step })
}

// 🔴 **这个 60s 的来历，以及一条被误署成 CI 的观测（2026-09-10 更正，请连着读完再改数字）**
//
// 原文写的是「默认 30s 测试超时在"CI workers=2 全量跑"下实测撞过两次」。**那个 "CI" 是
// 【本机按 CI 的 worker 数跑】，不是在 CI 上。** 措辞把 CI 的权威借给了一条本机读数，
// 而它随后真的被当成 CI 证据用过一次（据它把 J7 的预算抬到 180s/240s，后被 CI 数据推翻）。
//
//   真实 CI（两条独立 pipeline 的 job trace，含本文件更新前后两个版本；
//            pipeline 539864 / commit 142082f / 67 tests · job 2080249
//            pipeline 539875 / commit aec4fba / 68 tests · job 2080315）：
//     J1 1.5/1.6s · J2 1.5/1.5s · J3 1.5/1.6s · J4 1.3/1.3s · J5 1.3/1.4s
//     J6 1.7/1.7s · J7 1.3/1.4s      `page.goto: Timeout` 命中 0 / 0
//     整个 test-web-e2e job 1.1–1.2 分钟（历史 8 条全绿，84–118 秒）
//   本机 `--workers=2`（与 CI 同 worker 数，不是 CI）：撞过两次导航超时；
//     放宽后测出 J7 真实耗时 56.3s
//   本机当时的负载：load average 一度 15.93/19.53/13.06，51 个用户，约 40 个并发 node 进程
//
// 🔴 **最干净的反证在同一台机器上（2026-09-10 team-lead 实测，`--workers=1` 隔离跑）**：
//     J1 771ms · J2 691ms · J3 664ms · J4 542ms · J5 566ms · J6 721ms · **J7 591ms**
//     ⇒ **J7 是七条里最快的之一**，同一台机器 56,310ms → 591ms，**差约 95 倍**。
//     ⇒ 「J7 零参数=全库查询、结构性更慢」这个理论**在任何环境下都没有兑现过**：
//        CI 上它 1.3–1.4s（与其它同量级），本机隔离跑它 591ms（比其它还快）。
//        那 56.3s **100% 来自并发争抢**，与这条用例的语义无关。
//   ⇒ 两者差约 40–95 倍。**本机高负载下的读数不能用来定这里的配额**
//     （§74：实验条件在 CI 里不成立；§106：真实但不适用的证据最难拦）。
//
// 那两次超时的机制判断是对的（同机同时跑 2 个完整 manager+vite，单机 CPU/IO 争抢），
// 只是它描述的是**这台开发机**，不是 CI。60s 对 CI 实测 1.3–1.7s 有约 35 倍余量，够了；
// 本机负载 15+ 时跑不过，正确结论是「这台机器当下不适合跑 workers=2 的全量 e2e」，
// **不是把配额抬到能扛住它**——那会把一个真实信号换成一段更长的沉默等待。
// ⚠️ 这个数字必须跟 `gotoJobs` 的默认预算（30s）**留出真实余量**——`gotoJobs` 本身顶满
// 只花 30s，剩 30s 给每条用例自己的 submitBuild 循环/UI 交互，不是"凑巧够用"。
test.describe.configure({ timeout: 60_000 })

test.describe('批次 1：/jobs 筛选与分页进 URL · QA 独立验收', () => {
  test('J1 直开 status+project+page=2：下拉/页码/表格三者与 URL 一致', async ({ page, stack }) => {
    const admin = await makeAdminClient(stack.managerUrl, stack.bootstrapKey)
    const project = await admin.createProject(freshProjectName('j1'))
    // 27 条（留 2 条冗余）：**不假定**它们全部落 waiting。2026-09-10 实测踩过一次——同一
    // worker 里更早的 spec（`jobs-endpoint-filter-label.spec.ts`）注册了一台在线 runner，
    // 那台 runner 在本 worker 存活期间一直在线，picker 会把提交按 maxConcurrent=1 派出去一条，
    // 使第一条落 `leased` 而不是 `waiting`（`submitSequential` 已打印这条原始事实）。
    // ⇒ 判据本身（下拉/页码/表格内容三者一致）跟"落地状态具体是哪个词"无关，所以这里改成
    // **以后端返回的 waiting 集合为准**，不要求提交时全部是 waiting——这样测试不受"这个 worker
    // 里有没有别的在线 runner"这个环境噪音影响，同时仍然严格验证 UI 与后端内容逐条一致。
    await submitSequential(stack.managerUrl, project, 'j1', 27)

    // 🔴 独立于 UI 的原始事实：直接调后端 API 拿 page1/page2 的权威结果，UI 断言以它为准
    // （不是以"我提交了多少条"为准）——这样"UI 少一行"和"提交时状态就不是 waiting"能被
    // 分开定位，而不是把环境噪音误判成 UI/URL 同步的缺陷（§㊺）。
    const rawPage1 = await admin.request<{ items: Array<{ command: string[] }>; total: number }>(
      'GET',
      `/api/jobs?status=waiting&project=${project.name}&page=1&pageSize=20`,
    )
    const rawPage2 = await admin.request<{ items: Array<{ command: string[] }>; total: number }>(
      'GET',
      `/api/jobs?status=waiting&project=${project.name}&page=2&pageSize=20`,
    )
    console.log(`[J1] 后端原始事实 page1.total=${rawPage1.total} page1.items=${rawPage1.items.length} markers=${JSON.stringify(rawPage1.items.map((it) => it.command))}`)
    console.log(`[J1] 后端原始事实 page2.total=${rawPage2.total} page2.items=${rawPage2.items.length} markers=${JSON.stringify(rawPage2.items.map((it) => it.command))}`)

    // 判据要求"确实有第 2 页且有内容"（不是巧合走到只有 1 页的空对照）——总数必须够跨到第 2 页
    // 且第 2 页非空，否则这条用例根本没测到它该测的场景，须响亮失败而不是悄悄通过。
    expect(rawPage1.total, '总数必须多于 20 条，否则测不到"第 2 页"这个场景').toBeGreaterThan(20)
    expect(rawPage2.items.length, '第 2 页必须非空，否则测不到"第 2 页有内容"这个场景').toBeGreaterThan(0)
    const totalPages = Math.ceil(rawPage1.total / 20)
    const page2Markers = rawPage2.items.map((it) => it.command[1]!)
    const page1OnlyMarkers = rawPage1.items.map((it) => it.command[1]!)

    await login(page, stack)
    await gotoJobs(page, stack, `?status=waiting&project=${project.name}&page=2`)

    // ── 原始事实：下拉、页码、表格逐行 ──
    const statusTrigger = page.getByRole('combobox').filter({ hasText: /^waiting$/ })
    const rows = await page.locator('tbody tr').allTextContents()
    console.log(`[J1] statusTrigger 命中数=${await statusTrigger.count()}`)
    console.log(`[J1] 分页文案: ${await page.getByText(/^\d+ \/ \d+$/).innerText()}`)
    console.log(`[J1] tbody 原始行: ${JSON.stringify(rows)}`)

    await expect(statusTrigger, '状态下拉必须显示 waiting（不是"全部状态"）').toHaveCount(1)
    // 🔴 判据原文只要求"下拉显示 [status]"，不要求项目下拉也回显 project 值——而且它结构上
    // 做不到：`jobs.tsx:73` 的 `projectOptions` 来自 `/api/workspaces`，不是 jobs 本身；本用例
    // 只提交 build、没有任何 workspace 同步动作，所以项目名永远不会出现在这个下拉的选项里
    // （这跟 clientEndpointId 有 `endpointNotInOptions` 兜底横幅不同——project 没有等价兜底，
    // 是一个真实但独立于本批改动的既有缺口，已在汇报里另记，不在本条断言范围）。
    // 这里的 `project=` 只用于**从结构上隔离本用例的数据**（worker 作用域 DB 会被别的 spec
    // 种数据），查询本身按 project 过滤是生效的——下面表格内容的断言就是这件事的证据。
    await expect(page.getByText(`2 / ${totalPages}`), `页码必须是 2/${totalPages}（后端 total=${rawPage1.total}）`).toBeVisible()
    await expect(page.locator('tbody tr')).toHaveCount(page2Markers.length)
    for (const m of page2Markers) {
      await expect(rowByMarker(page, m), `第 2 页必须含 ${m}`).toHaveCount(1)
    }
    for (const m of page1OnlyMarkers) {
      await expect(rowByMarker(page, m), `第 2 页不该出现第 1 页的 ${m}`).toHaveCount(0)
    }
  })

  test('J2 点进详情再点"返回"：回到带筛选的列表，不是裸 /jobs', async ({ page, stack }) => {
    const admin = await makeAdminClient(stack.managerUrl, stack.bootstrapKey)
    const project = await admin.createProject(freshProjectName('j2'))
    // 用 clientEndpointId 筛选而不是 status——同 J3 的理由：status 会被同 worker 里的环境
    // 噪音（在线 runner 持续消耗 waiting 队列）动，clientEndpointId 是创建时定死的展示字段，
    // 不受调度影响，判据本身（返回后 query 是否保留）跟用哪个筛选维度无关。
    const jobId = `j2-machine-${Date.now().toString(36)}`
    const res = await apiReq(stack.managerUrl, 'POST', '/v1/builds', {
      token: project.token,
      body: {
        project: project.name,
        command: ['cancel-e2e', jobId],
        artifacts: ['out.txt'],
        imageTag: 'img:latest',
        workspaceTag: `wst_${jobId}`,
        config: BUILD_CONFIG,
        clientEndpointId: jobId,
        submittedByHostname: 'j2-host',
      },
    })
    assertOk(res, '提交构建')

    await login(page, stack)
    const search = `?clientEndpointId=${jobId}&project=${project.name}`
    await gotoJobs(page, stack, search)
    await rowByMarker(page, jobId).click()
    await expect(page.getByRole('heading', { level: 1 })).toBeVisible()
    console.log(`[J2] 进详情后 URL = ${page.url()}`)

    await page.getByRole('button', { name: /返回/ }).first().click()
    console.log(`[J2] 点返回后 URL = ${page.url()}`)
    // 判别力所在：不是"回到了某个 /jobs 页"，是"带着刚才那个筛选回去的"。
    // 更笨的实现「返回按钮硬编码 navigate('/jobs')」能让 URL 里【出现】/jobs，但会丢掉 query。
    expect(new URL(page.url()).search, '返回后 URL 的 query 必须与进入前一致').toBe(search)
    await expect(page.getByText(/加载中…/)).toHaveCount(0, { timeout: 5_000 })
    const endpointTrigger = page.getByRole('combobox').filter({ hasText: 'j2-host' })
    await expect(endpointTrigger, '返回后机器下拉必须仍显示这台机器（不是被重置成"全部机器"）').toHaveCount(1)
  })

  test('J3 🔴 浏览器后退：下拉本身的值必须回退，不能只退 URL', async ({ page, stack }) => {
    const admin = await makeAdminClient(stack.managerUrl, stack.bootstrapKey)
    const project = await admin.createProject(freshProjectName('j3'))
    // ⚠️ 2026-09-10 这条判据我写岔过一次，记下来避免下一个人（或我自己）重蹈：
    // 第一版嫌 status 字段会被同 worker 里的环境噪音（在线 runner 持续消耗 waiting 队列）
    // 动，改用 clientEndpointId 做切换维度——**但那样 mutation 验收时验的就不再是 status
    // 字段的同步逻辑**（team-lead 要求的 mutation 是"把 status 下拉改回单向同步"，
    // 那条 mutation 下 clientEndpointId 的下拉完全不受影响，J3 会照样绿，判据落空）。
    // 复盘发现：真正被噪音污染的从来不是"下拉文本"本身（下拉只读 URL 参数，跟有没有
    // 匹配的行无关），而是我当时多加的一条"表格必须显示那一行"的**附加**断言——那条断言
    // 才需要 job 保持 waiting。判据原文只要求"下拉本身的值必须回退"，不要求连带验证表格
    // 行——去掉那条附加断言，直接用 status 就同时满足判据、扛住 mutation、也不怕噪音。
    await submitBuild(stack.managerUrl, project, 'j3')

    await login(page, stack)
    const stateA = `?status=waiting&project=${project.name}`
    await gotoJobs(page, stack, stateA)

    const statusTrigger = () => page.getByRole('combobox').filter({ hasText: /^(waiting|canceled)$/ })
    await expect(statusTrigger(), 'state A：下拉应显示 waiting').toHaveText('waiting')

    // 用 UI 操作切到 state B（不是直接 goto，确保产生一条真实的浏览器历史记录）。
    await statusTrigger().click()
    await page.getByRole('option', { name: 'canceled', exact: true }).click()
    await expect(page).toHaveURL(/status=canceled/)
    await expect(statusTrigger(), 'state B：切换后下拉应显示 canceled').toHaveText('canceled')

    // 🔴 核心判据：后退，下拉必须**真的**变回 waiting，不能只是 URL 变了。
    await page.goBack()
    console.log(`[J3] 后退后 URL = ${page.url()}`)
    await expect(page).toHaveURL(/status=waiting/)
    const afterBack = statusTrigger()
    console.log(`[J3] 后退后下拉文本 = ${await afterBack.innerText().catch(() => '(未找到)')}`)
    await expect(afterBack, '后退后下拉必须变回 waiting——只退 URL、下拉原地不动的实现会在这里败露').toHaveText('waiting')
  })

  test('J4 ?status=<非法值>：出现横幅，且 URL 里的非法值仍在', async ({ page, stack }) => {
    const admin = await makeAdminClient(stack.managerUrl, stack.bootstrapKey)
    const project = await admin.createProject(freshProjectName('j4'))
    await login(page, stack)
    await gotoJobs(page, stack, `?status=bogus-status-xyz&project=${project.name}`)

    console.log(`[J4] URL = ${page.url()}`)
    await expect(page.getByText(/bogus-status-xyz/), '横幅必须点名这个非法值').toBeVisible()
    expect(new URL(page.url()).searchParams.get('status'), '非法值必须原样留在地址栏（不能被静默清掉）').toBe('bogus-status-xyz')
    // 反向：不能把非法值悄悄当成合法状态在筛——下拉应回退到"全部状态"，不是显示这个乱七八糟的值。
    await expect(page.getByRole('combobox').filter({ hasText: '全部状态' })).toHaveCount(1)
  })

  test('J5 ?page=9999：超出范围提示，不是静默回第 1 页', async ({ page, stack }) => {
    const admin = await makeAdminClient(stack.managerUrl, stack.bootstrapKey)
    const project = await admin.createProject(freshProjectName('j5'))
    await submitSequential(stack.managerUrl, project, 'j5', 3) // 只 3 条，1 页都不满
    await login(page, stack)
    await gotoJobs(page, stack, `?project=${project.name}&page=9999`)

    console.log(`[J5] URL = ${page.url()}`)
    await expect(page.getByText(/超出范围/), '必须出现"超出范围"提示').toBeVisible()
    // 反向：判别力所在——一个"静默回第 1 页"的更笨实现会让 URL 的 page 消失/变 1，
    // 而这里必须原样保留 9999（横幅说明的是"你要的第 9999 页超出范围"，不是偷偷已经回去了）。
    expect(new URL(page.url()).searchParams.get('page'), 'URL 里的 page 必须仍是 9999').toBe('9999')
    // 不能同时又说"没有匹配的构建"——那是空态文案，跟"越界"是两件不同的事，说错了会误导排查方向。
    await expect(page.getByText(/没有匹配的构建/)).toHaveCount(0)
  })

  test('J6 在第 3 页改筛选：落在第 1 页，且不出现越界横幅', async ({ page, stack }) => {
    const admin = await makeAdminClient(stack.managerUrl, stack.bootstrapKey)
    const project = await admin.createProject(freshProjectName('j6'))
    // 45 条：够到第 3 页（20/20/5）。同 J1 的理由，**不假定全部落 waiting**——用后端真实
    // total 算 totalPages，不硬编码"3/3"，避免被同 worker 里的环境噪音（在线 runner 顺手
    // 抓走一条）打成假红。
    await submitSequential(stack.managerUrl, project, 'j6', 45)
    const rawTotal = (
      await admin.request<{ total: number }>('GET', `/api/jobs?status=waiting&project=${project.name}&page=1&pageSize=20`)
    ).total
    const totalPages = Math.max(1, Math.ceil(rawTotal / 20))
    console.log(`[J6] 后端原始事实 waiting total=${rawTotal} totalPages=${totalPages}`)
    expect(totalPages, '总数必须够到第 3 页，否则测不到本用例的场景').toBeGreaterThanOrEqual(3)

    await login(page, stack)
    await gotoJobs(page, stack, `?status=waiting&project=${project.name}&page=3`)
    await expect(page.getByText(`3 / ${totalPages}`)).toBeVisible()

    // 改筛选（状态切到 canceled——本 project 下没有任何 canceled job，筛完应是"空态"而不是"越界"）。
    const statusTrigger = page.getByRole('combobox').filter({ hasText: /^waiting$/ })
    await statusTrigger.click()
    await page.getByRole('option', { name: 'canceled', exact: true }).click()

    console.log(`[J6] 改筛选后 URL = ${page.url()}`)
    // 🔴 判别力所在：如果实现忘了把 page 归 1，这里 URL 仍带 page=3，而 canceled 集合下
    // 结果只有 0 页/1 页，会同时渲染"第 3 页超出范围"和"没有匹配的构建"——把用户没做错的事
    // 说成"你的 URL 错了"（§十七.3 原文举的那个反例，本用例就是钉它）。
    expect(new URL(page.url()).searchParams.get('page'), '改筛选后 page 必须被删掉（回到默认第 1 页）').toBeNull()
    await expect(page.getByText(/超出范围/), '改筛选后不该出现越界横幅').toHaveCount(0)
    await expect(page.getByText(/没有匹配的构建/), '这个 project 下没有 canceled job，应显示诚实空态').toBeVisible()
  })

  test('J7 零参数直开 /jobs：三个下拉都是"全部"、无分页条（只有一页数据时）', async ({ page, stack }) => {
    // 🔴 2026-09-10 这条一度给过 J7 单独的超时预算（timeoutMs: 180_000 + test.setTimeout(240_000)），
    // 依据是本机 `--workers=2` 全量跑复现 J7 的 `page.goto` 卡在默认预算上限、放宽后测出真实
    // 耗时 56,310ms。**这个依据后来被 team-lead 用真实 CI trace 推翻**（job 2080249，
    // pipeline 539864）：J1-J7 在 CI 上全部 1.3-1.7 秒，**J7（1.3s）跟 J1-J6 完全同量级，没有
    // 任何特殊之处**。56,310ms 是这台开发机在 load average 15.93/19.53/13.06（51 个用户共享）
    // 下的读数，且团队另一次类似量级的观测（45000ms 超时、实际 55.8s）**跟这次是同一台机器
    // 的同一段极端负载**（两个 worktree 同在 `grbs-worktrees/` 下），不是"两次独立机器复现"
    // ——两个真实数据点拼出了一个不成立的论据（§106/§81 那一族：数据本身是真的，用在了它
    // 不适用的场景上）。⇒ **不再给 J7 特殊处理**，用 `gotoJobs` 的默认总预算（30s，对 CI
    // 实测 1.3s 已有约 20 倍余量）——本机跑不过不该靠加配额掩盖（那会让一个真实信号"机器
    // 太忙"变成 180 秒的沉默等待），`--workers=1` 隔离跑本条已实测 7/7 全绿、5.8s。
    const admin = await makeAdminClient(stack.managerUrl, stack.bootstrapKey)
    const project = await admin.createProject(freshProjectName('j7'))
    await submitSequential(stack.managerUrl, project, 'j7', 2)
    await login(page, stack)
    // 🔴 用 project 过滤把断言限定在本用例造的数据上——DB 是 worker 作用域，其它文件/用例
    // 种下的数据不受这条 project 过滤影响，但下面对"三个下拉都是全部"的断言必须只看
    // status/clientEndpointId（project 本身这里故意不传，测的正是"零参数=零筛选"这件事本身）。
    await gotoJobs(page, stack, '')

    console.log(`[J7] URL = ${page.url()}`)
    expect(new URL(page.url()).search, '零参数应仍是零参数（不该被补全成某个默认值写回地址栏）').toBe('')
    await expect(page.getByRole('combobox').filter({ hasText: '全部状态' })).toHaveCount(1)
    await expect(page.getByRole('combobox').filter({ hasText: '全部机器' })).toHaveCount(1)
    await expect(page.getByRole('combobox').filter({ hasText: '全部项目' })).toHaveCount(1)
    // 页码文案（"N / M"）只在 totalPages>1 时渲染（Pagination 组件 totalPages<=1 return null）。
    // 全库数据量不可控（worker 共享），所以不断言"看不到分页条"，只断言"如果看到了，页码是 1"。
    const pageIndicator = page.getByText(/^\d+ \/ \d+$/)
    if (await pageIndicator.count() > 0) {
      const text = await pageIndicator.innerText()
      expect(text.startsWith('1 / '), `零参数应停在第 1 页，实际"${text}"`).toBe(true)
    }
  })
})
