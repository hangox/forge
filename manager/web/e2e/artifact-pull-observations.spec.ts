// manager/web/e2e/artifact-pull-observations.spec.ts —— Job 详情页「产物拉取」健康摘要与明细（design/20 §8.1）
//
// 【设计意图】反证"把拉取诊断显示成一句含糊的『暂无/失败』"这类笨实现。用户在 job 终态之后
// 还会 0..N 次 pull 产物，这几次 pull 的成败/耗时/字节是"终态后观测"，不在 job 生命周期里。
// 本 spec 卡的不是"有东西显示"，是：① 部分成功必须三计数可见（success/failed/unattempted），
// ② 失败组不被后一次成功冲掉，③ duration 不平均成一条假线，④ transportSetupMs 显著异常时
// UI 直接点名「传输建立异常」，⑤ 空态三态可分（「未见拉取上报」vs「这台客户端有 N 条观测
// 没能上报」）。
//
// 【为什么不 mock】沿用 19 §9.3 + dev-web 的 job-sync-stats.spec.ts：走真实 HTTP——project
// token 提交 job → runner token 领活 → succeeded 带真实 artifacts → project token POST
// observation → page session GET artifact-pulls。manager 从 canonical artifactsResult 派生
// name/sha/size（§4.1），不信客户端自报——直接塞 DB 或 mock /api 都抓不到这个派生闭环。
//
// 【状态 2026-08-31】阶段 2（manager 存储 + API）与阶段 4（Web 展示）均已落地，schema 三字段
// `transportSetupMs`/`lostObservationCount`/`clientInvocationId` 已补齐（manager/schema/api.ts），
// 本文件 9 条已从 `test.fixme` 取消为会执行的 `test`，实测 9/9 绿。
//
// 🔴 【上一任 fixme 机制的教训，别重犯】上一任把 `test.fixme` 当 `test.fail` 用，写「落地后
// Playwright 会报 expected fail but passed 响铃」——**这句话是错的**：`test.fixme` 的语义是
// 「跳过、从不执行」（Playwright test.d.ts：'Test is immediately aborted'），根本不会跑、也
// 不会响铃。会执行并产生「expected fail but passed」的是 `test.fail`，不是 `test.fixme`。
// 所以那 9 条 fixme 从 e29d28c 落地到本次取消之前，**从未真正跑过一次**——不是「红着等实现」，
// 是「从没执行」。若将来要"红着等实现落地再响铃"，用 `test.fail`，不是 `test.fixme`。
//
// ⚠️ 【注释与断言必须一致】每条 test 标题旁的"杀掉的笨实现"注释是给下一个改用例的人看的
// 路标——改了断言忘了改注释，比没注释更糟。改任一用例时，两处一起改。

import { test, expect, type Page } from './fixtures/stack'
import { makeAdminClient, type ArtifactPullSessionPayload } from './fixtures/manager'
import { makeNetworkPath, makeNetworkPathSample, makePullItem, makePullSession } from './fixtures/data'
import { loginButton } from './helpers/login'
import { expectApplicationShell } from './helpers/assertions'

// ── 真实 HTTP 种一条 succeeded 且带真实 artifacts 的 job（对齐 dev-web 的 seedJob，但 result
// 带 artifacts——manager 需要 canonical artifactsResult 才能给 observation 派生 name/sha/size）。──

const CONFIG = { mounts: [], dockerArgs: {}, env: {}, sync: { exclude: [] }, image: { source: 'registry' as const, image: 'img:latest' } }

interface RunnerHandle { runnerId: string; runnerToken: string }
interface SeedArtifact { index: number; name: string; size: number }

async function apiReq(base: string, method: string, path: string, opts: { token?: string; body?: unknown } = {}): Promise<{ status: number; json: any }> {
  const headers: Record<string, string> = {}
  if (opts.token) headers.Authorization = `Bearer ${opts.token}`
  if (opts.body !== undefined) headers['Content-Type'] = 'application/json'
  const res = await fetch(`${base}${path}`, { method, headers, body: opts.body !== undefined ? JSON.stringify(opts.body) : undefined })
  const text = await res.text()
  return { status: res.status, json: text.length > 0 ? JSON.parse(text) : null }
}

function assertOk(res: { status: number; json: any }, step: string): void {
  if (res.status !== 200) throw new Error(`${step} 失败: HTTP ${res.status} ${JSON.stringify(res.json)}`)
}

const sha = (n: number) => n.toString(16).padStart(64, '0')

async function seedJobWithArtifacts(
  base: string, bootstrapKey: string, projectToken: string, runner: RunnerHandle, project: string, artifacts: SeedArtifact[],
): Promise<string> {
  const build = await apiReq(base, 'POST', '/v1/builds', {
    token: projectToken,
    body: { project, command: ['gradle', 'assembleDebug'], artifacts: artifacts.map((a) => a.name), imageTag: 'img:tag', config: CONFIG },
  })
  assertOk(build, '提交构建')
  const jobId = build.json.jobId as string
  const jobSecret = build.json.jobSecret as string

  assertOk(await apiReq(base, 'PUT', `/v1/builds/${jobId}/lease`, { token: projectToken }), '续租')
  const reservationId = `rsv_${jobId.slice(-8)}`
  assertOk(await apiReq(base, 'POST', '/v1/reservations/verify', {
    token: runner.runnerToken,
    body: { jobId, jobSecret, runnerId: runner.runnerId, manifestVersion: 1, reservationId },
  }), 'verify reservation')
  assertOk(await apiReq(base, 'POST', `/v1/builds/${jobId}/ready`, {
    token: projectToken,
    body: { manifestVersion: 1, reservationId, syncStats: { mode: 'incremental' as const, bytes: 1, files: 1 } },
  }), 'ready')

  const next = await apiReq(base, 'GET', `/v1/runners/jobs/next?wait=1`, { token: runner.runnerToken })
  assertOk(next, '领活')
  const executionId = next.json.executionId as string
  assertOk(await apiReq(base, 'POST', `/v1/jobs/${jobId}/status`, { token: runner.runnerToken, body: { executionId, status: 'running' } }), 'running')
  assertOk(await apiReq(base, 'POST', `/v1/jobs/${jobId}/result`, {
    token: runner.runnerToken,
    body: {
      executionId, status: 'succeeded', error: null,
      artifacts: artifacts.map((a) => ({ index: a.index, name: a.name, relativePath: a.name, size: a.size, sha256: sha(a.index) })),
      executionStats: { imageBuilt: true, durationMs: 1000 },
    },
  }), 'result succeeded')
  return jobId
}

async function login(page: Page, stack: { baseURL: string; bootstrapKey: string }): Promise<void> {
  await page.goto(stack.baseURL + '/login')
  await page.getByLabel('token').fill(stack.bootstrapKey)
  await loginButton(page).click()
  await expectApplicationShell(page)
}

/** 注册一台 runner（对齐 dev-web）。 */
async function registerRunner(base: string, bootstrapKey: string, name: string): Promise<RunnerHandle> {
  const r = await apiReq(base, 'POST', '/v1/runners/register', {
    token: bootstrapKey,
    body: { name, hostname: name, httpUrl: 'http://127.0.0.1:1', labels: [], maxConcurrent: 1, workspaceRoot: '/srv/forge' },
  })
  assertOk(r, '注册 runner')
  return { runnerId: r.json.runnerId, runnerToken: r.json.runnerToken }
}

const ARTIFACTS: SeedArtifact[] = [
  { index: 0, name: 'app-debug.apk', size: 208 * 1024 * 1024 },
  { index: 1, name: 'symbols.zip', size: 42 * 1024 * 1024 },
  { index: 2, name: 'mapping.txt', size: 1024 },
]

/** 一条 partial-failed 的观测：item0 成功（delta）、item1 失败（integrity）、item2 未尝试。 */
function partialFailedSession(pullId: string): ArtifactPullSessionPayload {
  return makePullSession({
    pullId, status: 'partial-failed', expectedCount: 3,
    items: [
      makePullItem({ id: `${pullId}-i0`, artifactIndex: 0, ordinal: 0, mode: 'delta', outcome: 'succeeded', transferredBytes: 10 * 1024 * 1024, durationMs: 26700 }),
      makePullItem({ id: `${pullId}-i1`, artifactIndex: 1, ordinal: 1, mode: 'full', outcome: 'failed', transferredBytes: 8 * 1024 * 1024, durationMs: 800, failureStage: 'integrity', failureCode: 'integrity_mismatch' }),
    ],
  })
}

/** 本文件 9 条用例共享 worker 作用域的一台 runner——见 seed 处的注释：每测注册一台会积累
 *  多台在线 runner，picker 按「负载最低→diskFreePct→插入序」挑，可能把 job 派给上一测的
 *  runner，verify reservation 撞 WRONG_RUNNER（qa 实测：整跑 5/9 红，单测 -g 全绿）。 */
const runnerTest = test.extend<{ runner: RunnerHandle }>({
  runner: [
    async ({ stack }, use) => {
      const runner = await registerRunner(stack.managerUrl, stack.bootstrapKey, `e2e-runner-${Date.now().toString(36)}`)
      await use(runner)
    },
    { scope: 'worker' },
  ],
})

runnerTest.describe('Job 详情页「产物拉取」健康摘要与明细', () => {
  runnerTest('空态第一态：无 session → 「未见拉取上报」，不是「0 次拉取/0 字节」', async ({ page, stack, runner }) => {
    // 杀掉的笨实现：把"没数据"显示成"0 次拉取 / 0 字节"或一句模糊的"暂无"。
    const admin = await makeAdminClient(stack.managerUrl, stack.bootstrapKey)
    const project = await admin.createProject(`e2e-pull-empty-${Date.now().toString(36)}`)
    const jobId = await seedJobWithArtifacts(stack.managerUrl, stack.bootstrapKey, project.token, runner, project.name, ARTIFACTS)

    await login(page, stack)
    await page.goto(stack.baseURL + `/jobs/${jobId}`)

    await expect(page.getByText('未见拉取上报')).toBeVisible()
    await expect(page.getByText(/0 次拉取|0 字节/)).toHaveCount(0)
  })

  runnerTest('部分成功：组标题三计数（1 成功/1 失败/1 未尝试），展开后与 item 行一致', async ({ page, stack, runner }) => {
    // 杀掉的笨实现：只存一个总退出码，把 partial-failed 渲染成 failed；或未尝试也伪造 item 行。
    const admin = await makeAdminClient(stack.managerUrl, stack.bootstrapKey)
    const project = await admin.createProject(`e2e-pull-partial-${Date.now().toString(36)}`)
    const jobId = await seedJobWithArtifacts(stack.managerUrl, stack.bootstrapKey, project.token, runner, project.name, ARTIFACTS)

    const pullId = `pul_${Date.now().toString(36)}`
    await admin.postArtifactPullObservations(jobId, project.token, partialFailedSession(pullId))

    await login(page, stack)
    await page.goto(stack.baseURL + `/jobs/${jobId}`)

    // 组标题：部分成功 + 1 成功 / 1 失败 / 1 未尝试。
    await expect(page.getByText('部分成功')).toBeVisible()
    await expect(page.getByText(/1 成功/)).toBeVisible()
    await expect(page.getByText(/1 失败/)).toBeVisible()
    await expect(page.getByText(/1 未尝试/)).toBeVisible()
    // 展开后：两条 item 行（成功 + 失败），未尝试不伪造第三行。
    // 🔴 作用域到 pull 区块：job 详情页底部「产物」区块也渲染 artifact 名，页级 getByText 会撞 strict mode。
    const pull = page.locator('section[aria-labelledby="artifact-pull-title"]')
    await expect(pull.getByText('app-debug.apk')).toBeVisible()
    await expect(pull.getByText('symbols.zip')).toBeVisible()
    await expect(pull.getByText('mapping.txt')).toHaveCount(0) // 未尝试不是 item 行
  })

  runnerTest('失败不被后续成功冲掉：先 failed 后 succeeded，摘要仍显示「有问题」', async ({ page, stack, runner }) => {
    // 杀掉的笨实现：最后一次覆盖前一次；失败组被后一次成功过滤。
    const admin = await makeAdminClient(stack.managerUrl, stack.bootstrapKey)
    const project = await admin.createProject(`e2e-pull-retain-${Date.now().toString(36)}`)
    const jobId = await seedJobWithArtifacts(stack.managerUrl, stack.bootstrapKey, project.token, runner, project.name, ARTIFACTS)

    const failed = makePullSession({
      status: 'failed', expectedCount: 3, items: [],
      failureStage: 'transport_setup', failureCode: 'transport_setup_failed',
    })
    await admin.postArtifactPullObservations(jobId, project.token, failed)
    const ok = makePullSession({ status: 'succeeded', expectedCount: 3, items: [makePullItem({ id: `ok-i0`, artifactIndex: 0, mode: 'full', outcome: 'succeeded' })] })
    await admin.postArtifactPullObservations(jobId, project.token, ok)

    await login(page, stack)
    await page.goto(stack.baseURL + `/jobs/${jobId}`)

    // 作用域到 pull 区块：job 详情页有「没有活跃隧道，直连也失败」这类含「失败」字样的
    // 状态文本，页级 getByText('失败') 会撞 strict mode（上一轮实测撞的就是这条）。
    // 🔴 现在组标题的路径行（networkPath 落地后）对 transport_setup 失败还会多出「传输建立
    // 失败，未形成路径」一行，同样含「失败」——断言必须锚定组标题 summary 的「 · 失败 · 」。
    const pull = page.locator('section[aria-labelledby="artifact-pull-title"]')
    await expect(pull.getByText(/有问题/)).toBeVisible()
    await expect(pull.getByText(/· 失败 ·/)).toBeVisible()
  })

  runnerTest('不平均 duration：30s失败/2s成功/4s成功 → 不出现「12s」平均线', async ({ page, stack, runner }) => {
    // 杀掉的笨实现：把多次 session duration 求和/平均成一条"拉取耗时"线。
    const admin = await makeAdminClient(stack.managerUrl, stack.bootstrapKey)
    const project = await admin.createProject(`e2e-pull-avg-${Date.now().toString(36)}`)
    const jobId = await seedJobWithArtifacts(stack.managerUrl, stack.bootstrapKey, project.token, runner, project.name, ARTIFACTS)

    const one = makePullSession({ durationMs: 30000, items: [makePullItem({ id: `a1-i0`, durationMs: 30000, outcome: 'failed', failureStage: 'network', failureCode: 'stream_failed' })] })
    await admin.postArtifactPullObservations(jobId, project.token, one)
    const two = makePullSession({ durationMs: 2000, items: [makePullItem({ id: `a2-i0`, durationMs: 2000 })] })
    await admin.postArtifactPullObservations(jobId, project.token, two)
    const three = makePullSession({ durationMs: 4000, items: [makePullItem({ id: `a3-i0`, durationMs: 4000 })] })
    await admin.postArtifactPullObservations(jobId, project.token, three)

    await login(page, stack)
    await page.goto(stack.baseURL + `/jobs/${jobId}`)

    // 正向锚（team-lead 2026-08-31：负断言必须配正断言——区块没渲染时负断言也绿）：
    // 三条 session 各自的真实 duration 都必须可见（30s / 2s / 4s），证明区块真的渲染了。
    const pull = page.locator('section[aria-labelledby="artifact-pull-title"]')
    await expect(pull.getByText(/本次命令 30s/)).toBeVisible()
    await expect(pull.getByText(/本次命令 2s/)).toBeVisible()
    await expect(pull.getByText(/本次命令 4s/)).toBeVisible()
    // 负断言：不出现把三次 duration 平均出来的「12s」平均线。
    await expect(pull.getByText(/12\s*s/)).toHaveCount(0)
  })

  runnerTest('transportSetupMs 独立分量：显著大于 Σitem 时 UI 点名「传输建立异常」', async ({ page, stack, runner }) => {
    // 杀掉的笨实现：把 transport 建立耗时并进 session 总时长，让用户自己减 Σitem。
    // 🔴 依赖 transportSetupMs 字段——dev 的 schema 草稿还没这个字段，落地前必须补齐。
    const admin = await makeAdminClient(stack.managerUrl, stack.bootstrapKey)
    const project = await admin.createProject(`e2e-pull-transport-${Date.now().toString(36)}`)
    const jobId = await seedJobWithArtifacts(stack.managerUrl, stack.bootstrapKey, project.token, runner, project.name, ARTIFACTS)

    const slowTransport = makePullSession({
      transportSetupMs: 60000,
      durationMs: 60267,
      items: [makePullItem({ id: `t1-i0`, durationMs: 267 })],
    })
    await admin.postArtifactPullObservations(jobId, project.token, slowTransport)

    await login(page, stack)
    await page.goto(stack.baseURL + `/jobs/${jobId}`)

    await expect(page.getByText('传输建立异常')).toBeVisible()
  })

  runnerTest('第三态：lostObservationCount>0 → 「这台客户端有 N 条观测没能上报」，且带作用域限定', async ({ page, stack, runner }) => {
    // 杀掉的笨实现：只说"暂无"；或把丢失写成"本 job 丢了 N 条"（伪造归属）。
    // 🔴 依赖 lostObservationCount 字段——dev 的 schema 草稿还没这个字段。
    const admin = await makeAdminClient(stack.managerUrl, stack.bootstrapKey)
    const project = await admin.createProject(`e2e-pull-lost-${Date.now().toString(36)}`)
    const jobId = await seedJobWithArtifacts(stack.managerUrl, stack.bootstrapKey, project.token, runner, project.name, ARTIFACTS)

    const lost = makePullSession({ lostObservationCount: 3, items: [makePullItem({ id: `l1-i0` })] })
    await admin.postArtifactPullObservations(jobId, project.token, lost)

    await login(page, stack)
    await page.goto(stack.baseURL + `/jobs/${jobId}`)

    await expect(page.getByText(/这台客户端/)).toBeVisible()
    await expect(page.getByText(/3 条/)).toBeVisible()
    await expect(page.getByText(/可能包含其它 job/)).toBeVisible()
    await expect(page.getByText('未见拉取上报')).toHaveCount(0)
  })

  runnerTest('lostObservationCount 取最新值：旧 session 5 条 + 新 session 0 条 → 不显示第三态', async ({ page, stack, runner }) => {
    // 杀掉的笨实现：Math.max 取最大值——清零后警告仍常亮（§8.1「为什么只能取最新」）。
    const admin = await makeAdminClient(stack.managerUrl, stack.bootstrapKey)
    const project = await admin.createProject(`e2e-pull-lost-latest-${Date.now().toString(36)}`)
    const jobId = await seedJobWithArtifacts(stack.managerUrl, stack.bootstrapKey, project.token, runner, project.name, ARTIFACTS)

    // 旧 session（先 POST）携带积压 5；新 session（后 POST）携带 0——已补报、已清零。
    // receivedAt 是 manager 侧整数毫秒，两次快速 POST 可能同毫秒平手；pullId 字典序 old < new，
    // 平手时按 manager 的 `ORDER BY receivedAt DESC, pullId DESC` 判新胜出（跟 UI 派生一致）。
    const older = makePullSession({ pullId: 'pul_aaa_older', lostObservationCount: 5, items: [makePullItem({ id: 'old-i0', artifactIndex: 0 })] })
    await admin.postArtifactPullObservations(jobId, project.token, older)
    const newer = makePullSession({ pullId: 'pul_zzz_newer', lostObservationCount: 0, items: [makePullItem({ id: 'new-i0', artifactIndex: 0 })] })
    await admin.postArtifactPullObservations(jobId, project.token, newer)

    await login(page, stack)
    await page.goto(stack.baseURL + `/jobs/${jobId}`)

    // 最新值是 0（已经补报上来），第三态不应显示；但两条 session 仍在（不是空态）。
    await expect(page.getByText(/这台客户端/)).toHaveCount(0)
    await expect(page.getByText(/2 次拉取/)).toBeVisible()
  })

  runnerTest('晚到刷新：页面先加载（空态），再 POST 一条 session，无需改 job 状态即出现新记录', async ({ page, stack, runner }) => {
    // 杀掉的笨实现：只在 terminal snapshot 渲染时读一次，后续上报不刷新。
    const admin = await makeAdminClient(stack.managerUrl, stack.bootstrapKey)
    const project = await admin.createProject(`e2e-pull-late-${Date.now().toString(36)}`)
    const jobId = await seedJobWithArtifacts(stack.managerUrl, stack.bootstrapKey, project.token, runner, project.name, ARTIFACTS)

    await login(page, stack)
    await page.goto(stack.baseURL + `/jobs/${jobId}`)
    await expect(page.getByText('未见拉取上报')).toBeVisible()

    await admin.postArtifactPullObservations(jobId, project.token, makePullSession({ items: [makePullItem({ id: `late-i0`, artifactIndex: 0 })] }))
    await page.getByRole('button', { name: /刷新/ }).click()

    const pull = page.locator('section[aria-labelledby="artifact-pull-title"]')
    await expect(pull.getByText('app-debug.apk')).toBeVisible()
    await expect(pull.getByText('未见拉取上报')).toHaveCount(0)
  })

  runnerTest('1024px 下逐 artifact 的 mode/字节/耗时/失败原因仍可访问', async ({ page, stack, runner }) => {
    // 杀掉的笨实现：窄视口把明细列挤出可视区。
    const admin = await makeAdminClient(stack.managerUrl, stack.bootstrapKey)
    const project = await admin.createProject(`e2e-pull-1024-${Date.now().toString(36)}`)
    const jobId = await seedJobWithArtifacts(stack.managerUrl, stack.bootstrapKey, project.token, runner, project.name, ARTIFACTS)

    await admin.postArtifactPullObservations(jobId, project.token, partialFailedSession(`pul_${Date.now().toString(36)}`))

    await login(page, stack)
    await page.setViewportSize({ width: 1024, height: 768 })
    await page.goto(stack.baseURL + `/jobs/${jobId}`)

    const pull = page.locator('section[aria-labelledby="artifact-pull-title"]')
    await expect(pull.getByText('app-debug.apk')).toBeVisible()
    await expect(pull.getByText(/差量/)).toBeVisible()
    await expect(pull.getByText('integrity_mismatch')).toBeVisible()
  })

  runnerTest('API 500 显示「拉取诊断加载失败 + 重试」，不说「未见拉取上报」', async ({ page, stack, runner }) => {
    // 杀掉的笨实现：把 API 失败误报成空数据（§㉞ 说错了比不说更危险）。
    const admin = await makeAdminClient(stack.managerUrl, stack.bootstrapKey)
    const project = await admin.createProject(`e2e-pull-500-${Date.now().toString(36)}`)
    const jobId = await seedJobWithArtifacts(stack.managerUrl, stack.bootstrapKey, project.token, runner, project.name, ARTIFACTS)

    await login(page, stack)
    await page.route(`**/api/jobs/${jobId}/artifact-pulls`, (route) =>
      route.fulfill({ status: 500, contentType: 'application/json', body: JSON.stringify({ error: 'internal error', code: 'INTERNAL' }) }),
    )
    await page.goto(stack.baseURL + `/jobs/${jobId}`)

    // 🔴 作用域到 pull 区块：job 详情页的 ClientReportsSection 也可能显示「加载失败/重试」，
    // `.first()` 会把 strict mode 碰撞消音成"静默取第一个"，取到的可能是另一个组件——假绿。
    const pull = page.locator('section[aria-labelledby="artifact-pull-title"]')
    await expect(pull.getByText(/加载失败/)).toBeVisible()
    await expect(pull.getByRole('button', { name: /重试/ })).toBeVisible()
    await expect(pull.getByText('未见拉取上报')).toHaveCount(0)

    // API 侧原始事实（§㊺）：确认 500 是真错误、不是空列表伪装。
    await page.unroute(`**/api/jobs/${jobId}/artifact-pulls`)
    const list = await admin.listArtifactPulls(jobId)
    console.log('[artifact-pull-observations] API 恢复后原始事实:', JSON.stringify(list))
  })

  // ── 网络路径（design/20 §4.5/§8.1）──

  /** 单条 selected 路径的摘要（无候选交替、无切换历史），模拟"这台机器这次就走这一条路"。
   *  ⑨：selectedHistory 是纯切换日志——单条路径没有切换，历史为空。 */
  function singleSelectedPath(localIp: string, remoteIp: string, interfaceName: string, rttMs: number) {
    const path = makeNetworkPathSample({ selected: true, localIp, remoteIp, interfaceName, rttMs })
    return makeNetworkPath({ finalPaths: [path] })
  }

  runnerTest('两条同为 kind=ip 的路径按 local/remote/interface 一眼区分，且不出现「直连」', async ({ page, stack, runner }) => {
    // 杀掉的笨实现：把 kind=ip 翻译成「直连」。两条 ip 路径必须靠 local/remote/interface 区分。
    // ⚠️ 不做「页面不出现 Tailscale/ZeroTier」的负断言：tailscale0 是操作系统给的接口名、是
    // 原始事实，如实显示是对的；禁的是「从 192.168.183.x 推导出 ZeroTier」这种网段猜品牌——
    // 后者没有独立文本可断言（猜出来的词和接口名长得像），靠的是实现里根本没有这段推导代码。
    const admin = await makeAdminClient(stack.managerUrl, stack.bootstrapKey)
    const project = await admin.createProject(`e2e-path-distinct-${Date.now().toString(36)}`)
    const jobId = await seedJobWithArtifacts(stack.managerUrl, stack.bootstrapKey, project.token, runner, project.name, ARTIFACTS)

    // ZeroTier DIRECT：192.168.183.243 → 192.168.183.46，接口 zt7nnjodol。
    await admin.postArtifactPullObservations(jobId, project.token, makePullSession({
      pullId: `pul_zt_${Date.now().toString(36)}`,
      networkPath: singleSelectedPath('192.168.183.243', '192.168.183.46', 'zt7nnjodol', 57),
    }))
    // Tailscale 子网/DERP：100.96.64.57 → 10.211.219.45，接口 tailscale0。
    await admin.postArtifactPullObservations(jobId, project.token, makePullSession({
      pullId: `pul_ts_${Date.now().toString(36)}`,
      networkPath: singleSelectedPath('100.96.64.57', '10.211.219.45', 'tailscale0', 180),
    }))

    await login(page, stack)
    await page.goto(stack.baseURL + `/jobs/${jobId}`)

    const pull = page.locator('section[aria-labelledby="artifact-pull-title"]')
    // 🔴 组标题路径与展开区候选都含同一接口/IP 文本，页级 getByText 会撞 strict mode——
    // 用 data-testid="path-line"（组标题那行）作用域到标题，再 filter 各自的事实。
    const pathLines = pull.locator('[data-testid="path-line"]')
    await expect(pathLines.filter({ hasText: 'zt7nnjodol' })).toBeVisible()
    await expect(pathLines.filter({ hasText: '192.168.183.243 → 192.168.183.46' })).toBeVisible()
    await expect(pathLines.filter({ hasText: 'tailscale0' })).toBeVisible()
    await expect(pathLines.filter({ hasText: '100.96.64.57 → 10.211.219.45' })).toBeVisible()
    // 反证「直连」翻译：kind=ip 只写 Iroh IP，不出现「直连」。
    await expect(pull.getByText('直连')).toHaveCount(0)
  })

  runnerTest('IP 网段不推导品牌：192.168.183.x + 中性接口名 eth0 → 不出现 ZeroTier/Tailscale', async ({ page, stack, runner }) => {
    // 杀掉的笨实现：从 192.168.183.0/24 硬编码 ZeroTier、100.64.0.0/10 硬编码 Tailscale（§4.5 #5）。
    // fixture 接口名用中性的 eth0（本身不含品牌字样），所以任何 ZeroTier/Tailscale 文本都只能来自
    // 网段推导——这正是要杀的。真正的 tailscale0 接口名原样显示，见上一条「两条同为 kind=ip」。
    const admin = await makeAdminClient(stack.managerUrl, stack.bootstrapKey)
    const project = await admin.createProject(`e2e-path-nobrand-${Date.now().toString(36)}`)
    const jobId = await seedJobWithArtifacts(stack.managerUrl, stack.bootstrapKey, project.token, runner, project.name, ARTIFACTS)

    await admin.postArtifactPullObservations(jobId, project.token, makePullSession({
      pullId: `pul_nobrand_${Date.now().toString(36)}`,
      networkPath: singleSelectedPath('192.168.183.243', '192.168.183.46', 'eth0', 57),
    }))

    await login(page, stack)
    await page.goto(stack.baseURL + `/jobs/${jobId}`)

    const pull = page.locator('section[aria-labelledby="artifact-pull-title"]')
    // 原始事实照常显示：IP + 中性接口名。
    const pathLines = pull.locator('[data-testid="path-line"]')
    await expect(pathLines.filter({ hasText: 'eth0' })).toBeVisible()
    await expect(pathLines.filter({ hasText: '192.168.183.243 → 192.168.183.46' })).toBeVisible()
    // 反证品牌推导：网段不产生品牌文案。
    await expect(pull.getByText('ZeroTier')).toHaveCount(0)
    await expect(pull.getByText('Tailscale')).toHaveCount(0)
  })

  runnerTest('未知 kind=custom-v2 中性显示「Iroh 路径（custom-v2）」，不冒充 Iroh IP、不 parse 崩溃', async ({ page, stack, runner }) => {
    // 杀掉的笨实现：把 unknown kind 归并成 Iroh IP（⑥）。开放 string 的目的就是"不崩且不说错"，
    // 不是"不崩但猜一个最像的"。这条同时验不 parse 崩——页面正常渲染出中性文案即证明没崩。
    const admin = await makeAdminClient(stack.managerUrl, stack.bootstrapKey)
    const project = await admin.createProject(`e2e-path-unknown-${Date.now().toString(36)}`)
    const jobId = await seedJobWithArtifacts(stack.managerUrl, stack.bootstrapKey, project.token, runner, project.name, ARTIFACTS)

    const custom = makeNetworkPathSample({ selected: true, kind: 'custom-v2', localIp: null, remoteIp: null, relayUrl: null, interfaceName: null, rttMs: null })
    await admin.postArtifactPullObservations(jobId, project.token, makePullSession({
      pullId: `pul_unknown_${Date.now().toString(36)}`,
      networkPath: makeNetworkPath({ finalPaths: [custom] }),
    }))

    await login(page, stack)
    await page.goto(stack.baseURL + `/jobs/${jobId}`)

    const pull = page.locator('section[aria-labelledby="artifact-pull-title"]')
    // 组标题与展开区候选都含「Iroh 路径（custom-v2）」，页级 getByText 会撞 strict mode——
    // 作用域到 path-line（组标题那行）。
    await expect(pull.locator('[data-testid="path-line"]').filter({ hasText: 'Iroh 路径（custom-v2）' })).toBeVisible()
    // 反证：不冒充 Iroh IP。
    await expect(pull.getByText(/Iroh IP/)).toHaveCount(0)
  })

  runnerTest('路径切换：标题显示切换次数，展开历史顺序与 selectedHistory 一致', async ({ page, stack, runner }) => {
    // 杀掉的笨实现：只存 final 选路，看不到切路；或 history 顺序颠倒。
    const admin = await makeAdminClient(stack.managerUrl, stack.bootstrapKey)
    const project = await admin.createProject(`e2e-path-switch-${Date.now().toString(36)}`)
    const jobId = await seedJobWithArtifacts(stack.managerUrl, stack.bootstrapKey, project.token, runner, project.name, ARTIFACTS)

    const zt = makeNetworkPathSample({ selected: true, localIp: '192.168.183.243', remoteIp: '192.168.183.46', interfaceName: 'zt7nnjodol', rttMs: 57 })
    const relay = makeNetworkPathSample({ selected: true, kind: 'relay', relayUrl: 'https://relay.example.com', localIp: null, remoteIp: null, interfaceName: null, rttMs: 90 })
    const ts = makeNetworkPathSample({ selected: true, localIp: '100.96.64.57', remoteIp: '10.211.219.45', interfaceName: 'tailscale0', rttMs: 180 })
    // ⑨：history 是纯切换日志（无初始条目）——三次切换、三个互不相同的身份（⑤b 去回文：
    // ZT → relay → TS，反序 relay/Zt/TS 一眼可辨）。最终选中的是 TS。
    await admin.postArtifactPullObservations(jobId, project.token, makePullSession({
      pullId: `pul_switch_${Date.now().toString(36)}`,
      networkPath: makeNetworkPath({
        finalPaths: [ts],
        selectedHistory: [
          { observedAtMs: 1200, path: zt },
          { observedAtMs: 3400, path: relay },
          { observedAtMs: 5100, path: ts },
        ],
        selectedChangeCount: 3,
      }),
    }))

    await login(page, stack)
    await page.goto(stack.baseURL + `/jobs/${jobId}`)

    const pull = page.locator('section[aria-labelledby="artifact-pull-title"]')
    await expect(pull.getByText(/切换 3 次/)).toBeVisible()
    // 验顺序不是验存在（§㊸/⑤b）：历史行必须按数组顺序逐项相等，且 observedAt 序列
    // [1200, 3400, 5100] 单调——三个身份互不相同，反序一眼可辨，不会被回文放过。
    const historyRows = pull.locator('[data-testid="path-history"] li')
    await expect(historyRows).toHaveCount(3)
    await expect(historyRows.nth(0)).toContainText('Iroh IP · zt7nnjodol')
    await expect(historyRows.nth(0)).toContainText('1200ms')
    await expect(historyRows.nth(1)).toContainText('Iroh Relay · https://relay.example.com')
    await expect(historyRows.nth(1)).toContainText('3400ms')
    await expect(historyRows.nth(2)).toContainText('Iroh IP · tailscale0')
    await expect(historyRows.nth(2)).toContainText('5100ms')
    // 无丢帧/无截断时，不该出现「不完整」。
    await expect(pull.getByText(/路径历史不完整/)).toHaveCount(0)
  })

  runnerTest('只丢帧（missedEventCount>0、truncated=false）也显示「路径历史不完整」', async ({ page, stack, runner }) => {
    // 杀掉的笨实现：把「路径历史不完整」写成 missed>0 && truncated——丢帧和截断是两路证据，
    // 任何一路单独成立都要显示。这条只造丢帧，不造截断。
    const admin = await makeAdminClient(stack.managerUrl, stack.bootstrapKey)
    const project = await admin.createProject(`e2e-path-missed-${Date.now().toString(36)}`)
    const jobId = await seedJobWithArtifacts(stack.managerUrl, stack.bootstrapKey, project.token, runner, project.name, ARTIFACTS)

    await admin.postArtifactPullObservations(jobId, project.token, makePullSession({
      pullId: `pul_miss_${Date.now().toString(36)}`,
      networkPath: makeNetworkPath({ missedEventCount: 3, truncated: false }),
    }))

    await login(page, stack)
    await page.goto(stack.baseURL + `/jobs/${jobId}`)

    const pull = page.locator('section[aria-labelledby="artifact-pull-title"]')
    await expect(pull.getByText(/路径历史不完整/)).toBeVisible()
  })

  runnerTest('只截断（truncated=true、missedEventCount=0）也显示「路径历史不完整」', async ({ page, stack, runner }) => {
    // 杀掉的笨实现：同上一体——只造截断，不造丢帧。两条独立用例才把 && 与 || 区分开（§㊸/⑤）。
    const admin = await makeAdminClient(stack.managerUrl, stack.bootstrapKey)
    const project = await admin.createProject(`e2e-path-truncated-${Date.now().toString(36)}`)
    const jobId = await seedJobWithArtifacts(stack.managerUrl, stack.bootstrapKey, project.token, runner, project.name, ARTIFACTS)

    await admin.postArtifactPullObservations(jobId, project.token, makePullSession({
      pullId: `pul_trunc_${Date.now().toString(36)}`,
      networkPath: makeNetworkPath({ missedEventCount: 0, truncated: true }),
    }))

    await login(page, stack)
    await page.goto(stack.baseURL + `/jobs/${jobId}`)

    const pull = page.locator('section[aria-labelledby="artifact-pull-title"]')
    await expect(pull.getByText(/路径历史不完整/)).toBeVisible()
  })

  runnerTest('HTTP、旧 client 的 null、transport 建立前失败三种路径状态不混成一句', async ({ page, stack, runner }) => {
    // 杀掉的笨实现：只看 networkPath 单字段，把「建立前失败」和「旧 client/未采集」显示成同一个词。
    const admin = await makeAdminClient(stack.managerUrl, stack.bootstrapKey)
    const project = await admin.createProject(`e2e-path-null-${Date.now().toString(36)}`)
    const jobId = await seedJobWithArtifacts(stack.managerUrl, stack.bootstrapKey, project.token, runner, project.name, ARTIFACTS)

    // HTTP transport：networkPath 是非 null 的 transportKind=http 空摘要。
    await admin.postArtifactPullObservations(jobId, project.token, makePullSession({
      pullId: `pul_http_${Date.now().toString(36)}`,
      networkPath: makeNetworkPath({ transportKind: 'http', finalPaths: [], selectedHistory: [] }),
    }))
    // transport 建立前失败：networkPath=null + failureStage=transport_setup（0 item 的 failed session）。
    await admin.postArtifactPullObservations(jobId, project.token, makePullSession({
      pullId: `pul_setup_${Date.now().toString(36)}`,
      status: 'failed', expectedCount: 3, items: [],
      failureStage: 'transport_setup', failureCode: 'transport_setup_failed',
    }))
    // 旧 client / 未采集：networkPath=null + 无 failureStage。
    await admin.postArtifactPullObservations(jobId, project.token, makePullSession({
      pullId: `pul_old_${Date.now().toString(36)}`,
    }))

    await login(page, stack)
    await page.goto(stack.baseURL + `/jobs/${jobId}`)

    const pull = page.locator('section[aria-labelledby="artifact-pull-title"]')
    await expect(pull.getByText('路径 HTTP')).toBeVisible()
    await expect(pull.getByText('传输建立失败，未形成路径')).toBeVisible()
    await expect(pull.getByText('路径未知（旧 client 或未采集）')).toBeVisible()
    // 三者互不混淆：HTTP 不显示成"路径未知"，建立失败不显示成"旧 client"。
    await expect(pull.getByText(/路径未知/)).toHaveCount(1)
  })
})
