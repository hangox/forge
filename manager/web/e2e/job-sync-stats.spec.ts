// manager/web/e2e/job-sync-stats.spec.ts —— Job 详情页「源码同步」stats 展示（design/20 §8.2）
//
// 【设计意图】反证"只显示一个模式单词"这种笨实现。用户报过"只改了几行代码却要同步两分钟"，
// 根因是全量重传 665MB 而界面看不出——所以这条用例卡的不是"有东西显示"，是 **mode / bytes /
// files 三个字段都要在**，且 full 与 incremental 的严重程度要一眼可分（full 带"整个工作区被
// 重新传输"提示，incremental 没有）。
//
// 【为什么不 mock】沿用 19 §9.3：直接往 DB 塞行或 mock /api 都抓不到"真实 manager 落库后
// buildSnapshot 投影里 syncStats 字段是否真的到达前端"这个闭环。所以照抄
// src/__tests__/http-main-path.test.ts 的真实 HTTP 路径（身份模型改造后：project token 提交、
// runner token 领活），全部走真实端点，不插 DB。

import { test, expect } from './fixtures/stack'
import { makeAdminClient } from './fixtures/manager'
import { loginButton } from './helpers/login'
import { expectApplicationShell } from './helpers/assertions'

interface RunnerHandle {
  runnerId: string
  runnerToken: string
}

async function apiReq(base: string, method: string, path: string, opts: { token?: string; body?: unknown } = {}): Promise<{ status: number; json: any }> {
  const headers: Record<string, string> = {}
  if (opts.token) headers.Authorization = `Bearer ${opts.token}`
  if (opts.body !== undefined) headers['Content-Type'] = 'application/json'
  const res = await fetch(`${base}${path}`, {
    method,
    headers,
    body: opts.body !== undefined ? JSON.stringify(opts.body) : undefined,
  })
  const text = await res.text()
  return { status: res.status, json: text.length > 0 ? JSON.parse(text) : null }
}

function assertOk(res: { status: number; json: any }, step: string): void {
  if (res.status !== 200) throw new Error(`${step} 失败: HTTP ${res.status} ${JSON.stringify(res.json)}`)
}

const CONFIG = {
  mounts: [],
  dockerArgs: {},
  env: {},
  sync: { exclude: [] },
  image: { source: 'registry' as const, image: 'img:latest' },
}

/**
 * 走真实端点把一条 job 从提交推进到 succeeded，syncStats 在 ready 一步注入。projectToken 来自
 * POST /api/projects（管理员会话）；runner 在提交前注册好（保证 submit 立即 leased 而不是
 * waiting——只有一台在线 runner 且无其它活跃 job，跟 http-main-path.test 主链路一致）。
 */
async function seedJob(
  base: string,
  bootstrapKey: string,
  projectToken: string,
  runner: RunnerHandle,
  project: string,
  syncStats: { mode: 'incremental' | 'full'; bytes: number; files: number },
): Promise<string> {
  const build = await apiReq(base, 'POST', '/v1/builds', {
    token: projectToken,
    body: { project, command: ['gradle', 'assembleDebug'], artifacts: ['app/build/outputs/apk/debug/app-debug.apk'], imageTag: 'img:tag', config: CONFIG },
  })
  assertOk(build, '提交构建')
  const jobId = build.json.jobId as string
  const jobSecret = build.json.jobSecret as string

  assertOk(await apiReq(base, 'PUT', `/v1/builds/${jobId}/lease`, { token: projectToken }), '续租')
  const reservationId = `rsv_${jobId.slice(-8)}`
  assertOk(
    await apiReq(base, 'POST', '/v1/reservations/verify', {
      token: runner.runnerToken,
      body: { jobId, jobSecret, runnerId: runner.runnerId, manifestVersion: 1, reservationId },
    }),
    'verify reservation',
  )
  assertOk(
    await apiReq(base, 'POST', `/v1/builds/${jobId}/ready`, {
      token: projectToken,
      body: { manifestVersion: 1, reservationId, syncStats },
    }),
    'ready',
  )

  const next = await apiReq(base, 'GET', `/v1/runners/jobs/next?wait=1`, { token: runner.runnerToken })
  assertOk(next, '领活')
  const executionId = next.json.executionId as string
  assertOk(await apiReq(base, 'POST', `/v1/jobs/${jobId}/status`, { token: runner.runnerToken, body: { executionId, status: 'running' } }), 'running')
  assertOk(
    await apiReq(base, 'POST', `/v1/jobs/${jobId}/result`, {
      token: runner.runnerToken,
      body: { executionId, status: 'succeeded', artifacts: [], error: null, executionStats: { imageBuilt: true, durationMs: 1000 } },
    }),
    'result succeeded',
  )
  return jobId
}

async function login(page: import('@playwright/test').Page, stack: { baseURL: string; bootstrapKey: string }): Promise<void> {
  await page.goto(stack.baseURL + '/login')
  await page.getByLabel('token').fill(stack.bootstrapKey)
  await loginButton(page).click()
  await expectApplicationShell(page)
}

test.describe('Job 详情页「源码同步」stats', () => {
  test('full 与 incremental 都展示 mode + bytes + files，且严重程度一眼可分', async ({ page, stack }) => {
    // 管理员会话：建 project 拿 project token（真实 POST /api/projects，token 明文只此一次）。
    const admin = await makeAdminClient(stack.managerUrl, stack.bootstrapKey)

    // 注册一台 runner（bootstrap 鉴权，真实端点）——保证 submit 立即 leased。
    const runnerName = `e2e-runner-${Date.now().toString(36)}`
    const runner = await apiReq(stack.managerUrl, 'POST', '/v1/runners/register', {
      token: stack.bootstrapKey,
      body: { name: runnerName, hostname: runnerName, httpUrl: 'http://127.0.0.1:1', labels: [], maxConcurrent: 1, workspaceRoot: '/srv/forge' },
    })
    assertOk(runner, '注册 runner')

    const fullProject = await admin.createProject(`e2e-sync-full-${Date.now().toString(36)}`)
    const incrProject = await admin.createProject(`e2e-sync-incr-${Date.now().toString(36)}`)

    const fullJobId = await seedJob(
      stack.managerUrl, stack.bootstrapKey, fullProject.token,
      { runnerId: runner.json.runnerId, runnerToken: runner.json.runnerToken },
      fullProject.name,
      { mode: 'full', bytes: 665 * 1024 * 1024, files: 1200 },
    )
    const incrementalJobId = await seedJob(
      stack.managerUrl, stack.bootstrapKey, incrProject.token,
      { runnerId: runner.json.runnerId, runnerToken: runner.json.runnerToken },
      incrProject.name,
      { mode: 'incremental', bytes: 3 * 1024 * 1024, files: 14 },
    )

    await login(page, stack)

    // —— full job：mode / bytes / files 三者都在，且带严重度提示 ——
    await page.goto(stack.baseURL + `/jobs/${fullJobId}`)
    await expect(page.getByText('源码同步')).toBeVisible()
    await expect(page.getByText('全量', { exact: true })).toBeVisible()
    await expect(page.getByText('665 MB')).toBeVisible()
    await expect(page.getByText(/1200 个文件/)).toBeVisible()
    await expect(page.getByText('整个工作区被重新传输')).toBeVisible()

    // —— incremental job：三者都在，但不带 full 才有的严重度提示 ——
    await page.goto(stack.baseURL + `/jobs/${incrementalJobId}`)
    await expect(page.getByText('源码同步')).toBeVisible()
    await expect(page.getByText('增量', { exact: true })).toBeVisible()
    await expect(page.getByText('3.0 MB')).toBeVisible()
    await expect(page.getByText(/14 个文件/)).toBeVisible()
    await expect(page.getByText('整个工作区被重新传输')).toHaveCount(0)

    // —— API 侧原始事实（§㊺：打印原始事实，不只在 UI 上断言）——
    const snapshot = await apiReq(stack.managerUrl, 'GET', `/v1/builds/${fullJobId}`, { token: fullProject.token })
    console.log('[job-sync-stats] full job syncStats（API 原始事实）:', JSON.stringify(snapshot.json?.syncStats))
    expect(snapshot.json?.syncStats).toEqual({ mode: 'full', bytes: 665 * 1024 * 1024, files: 1200 })
  })
})
