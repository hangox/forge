// manager/web/e2e/jobs-endpoint-filter-label.spec.ts —— Jobs 列表页「机器」筛选下拉的 label
//
// 【设计意图】修的是用户报的真实问题：下拉选项显示的是 clientEndpointId 前 8 位十六进制
// （如 `13a7eb2d`），而同一个页面表格「机器」列早就在显示 hostname——同一个概念「机器」在
// 两个地方渲染成两种完全不同的东西。改法是 label 换成 hostname、value 仍是 clientEndpointId
// （筛选参数按它过滤，不是按 hostname）。
//
// 【为什么不能只测"能显示 hostname 了"】筛选参数本身没变，真正有风险的是两件容易被想当然
// 忽略的事——这条用例专门盯着它们：
//   ① `clientEndpointId` 由本机 `endpoint-secret.key` 派生，key 丢失/重装后同一台机器会拿到
//      全新 id（docs/client/01「机器标识从哪来」）——同一个 hostname 可能对应多个 id，label
//      必须仍能让用户区分「两个同名但不同 id」的选项，不能塌缩成一个。
//   ② hostname 本身"可伪造、可撞名"（`hostinfo::hostname()` 文档原话）——但更重要的是
//      **筛选功能不能因为 label 变了而跟着断**：选中某个"同名不同 id"的选项后，实际生效的
//      过滤条件必须还是那个具体的 id，不是 hostname（否则会把两台不同机器的 job 混在一起）。
//   ③ hostname 缺失（老 client 没上报 / 这条 job 从未带这个字段）时必须退化回旧行为
//      （裸 id 前 8 位），不能因为改动而让这类选项从下拉里消失或显示成空字符串。
//
// 【为什么走真实 HTTP 不 mock】沿用 19 §9.3、同目录 job-sync-stats.spec.ts 的既有做法：
// mock /api 抓不到"manager 落库后 buildSnapshot 投影里的字段是否真的按预期到达前端"这个闭环，
// 尤其这次要验证的正是"两条 clientEndpointId 不同、hostname 相同的 job 是否被正确地当成
// 两个独立选项"——这类多行聚合行为用 mock 数据造起来反而更容易替测试者自己的假设背书，不如
// 走真实提交 + 真实 GET /api/jobs。

import { test, expect } from './fixtures/stack'
import { makeAdminClient } from './fixtures/manager'
import type { Page } from '@playwright/test'
import { loginButton } from './helpers/login'
import { expectApplicationShell } from './helpers/assertions'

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

async function login(page: Page, stack: { baseURL: string; bootstrapKey: string }): Promise<void> {
  await page.goto(stack.baseURL + '/login')
  await page.getByLabel('token').fill(stack.bootstrapKey)
  await loginButton(page).click()
  await expectApplicationShell(page)
}

const CONFIG = {
  mounts: [],
  dockerArgs: {},
  env: {},
  sync: { exclude: [] },
  image: { source: 'registry' as const, image: 'img:latest' },
}

/** 走真实 POST /v1/builds 提交一条 job，带上要测的 clientEndpointId/submittedByHostname 组合。 */
async function submitBuild(
  base: string,
  projectToken: string,
  project: string,
  clientEndpointId: string,
  submittedByHostname: string | null,
): Promise<string> {
  const res = await apiReq(base, 'POST', '/v1/builds', {
    token: projectToken,
    body: {
      project,
      command: ['gradle', 'assembleDebug'],
      artifacts: [],
      imageTag: 'img:tag',
      config: CONFIG,
      clientEndpointId,
      submittedByHostname,
    },
  })
  assertOk(res, `提交构建（clientEndpointId=${clientEndpointId}）`)
  return res.json.jobId as string
}

test.describe('Jobs 列表「机器」筛选下拉的 label', () => {
  test('label 显示 hostname+id 前缀而不是裸 id；同 hostname 不同 id 仍可区分；筛选仍按 id 生效', async ({ page, stack }) => {
    const admin = await makeAdminClient(stack.managerUrl, stack.bootstrapKey)

    // 至少一台在线 runner，否则 POST /v1/builds 会因 NO_RUNNER 直接拒绝（连 job 都建不出来）。
    const runnerName = `e2e-runner-${Date.now().toString(36)}`
    const runner = await apiReq(stack.managerUrl, 'POST', '/v1/runners/register', {
      token: stack.bootstrapKey,
      body: { name: runnerName, hostname: runnerName, httpUrl: 'http://127.0.0.1:1', labels: [], maxConcurrent: 1, workspaceRoot: '/srv/forge' },
    })
    assertOk(runner, '注册 runner')

    const project = await admin.createProject(`e2e-endpoint-label-${Date.now().toString(36)}`)

    // ① 单一 hostname ↔ 单一 id：label 应该是 "hostname (id 前 8 位)"。
    const soloId = 'aaaa1111-solo-machine'
    const soloHostname = 'solo-machine.local'
    await submitBuild(stack.managerUrl, project.token, project.name, soloId, soloHostname)

    // ② 同一 hostname、两个不同 id（模拟本机 endpoint-secret.key 丢失后重新生成）：
    //    两个选项都要出现，且 label 要能各自区分——不能塌缩成一个。
    const sharedHostname = 'shared-host.local'
    const sharedIdOld = 'bbbb2222-shared-old'
    const sharedIdNew = 'cccc3333-shared-new'
    await submitBuild(stack.managerUrl, project.token, project.name, sharedIdOld, sharedHostname)
    await submitBuild(stack.managerUrl, project.token, project.name, sharedIdNew, sharedHostname)

    // ③ 有 id 没有 hostname（老 client 未上报这个展示字段）：label 应退化回旧行为——裸 id 前 8 位。
    const noHostnameId = 'dddd4444-no-hostname'
    await submitBuild(stack.managerUrl, project.token, project.name, noHostnameId, null)

    await login(page, stack)
    await page.goto(stack.baseURL + '/jobs')
    await expect(page.getByRole('heading', { name: '构建' })).toBeVisible()

    const endpointTrigger = page.getByRole('combobox').filter({ hasText: '全部机器' })
    await endpointTrigger.click()

    const soloLabel = `${soloHostname} (${soloId.slice(0, 8)})`
    const sharedOldLabel = `${sharedHostname} (${sharedIdOld.slice(0, 8)})`
    const sharedNewLabel = `${sharedHostname} (${sharedIdNew.slice(0, 8)})`
    const noHostnameLabel = noHostnameId.slice(0, 8)

    // §㊺：打印原始事实，不只打结论——把下拉实际渲染出的全部选项文本贴出来，
    // 后面的断言失败时能直接看到"下拉里到底有什么"，而不是只知道"断言失败了"。
    const optionTexts = await page.getByRole('option').allTextContents()
    console.log('[jobs-endpoint-filter-label] 下拉选项原始文本:', JSON.stringify(optionTexts))

    await expect(page.getByRole('option', { name: soloLabel, exact: true })).toBeVisible()
    await expect(page.getByRole('option', { name: sharedOldLabel, exact: true })).toBeVisible()
    await expect(page.getByRole('option', { name: sharedNewLabel, exact: true })).toBeVisible()
    await expect(page.getByRole('option', { name: noHostnameLabel, exact: true })).toBeVisible()
    // 反向确认：旧的"裸 id 前 8 位"形态不应该再出现在【有 hostname 的】那三个选项上——
    // 如果代码退化成一直显示裸 id（改动没生效），这条会失败而不是被前面的断言掩盖过去。
    await expect(page.getByRole('option', { name: soloId.slice(0, 8), exact: true })).toHaveCount(0)

    // —— 筛选参数仍是 id，不是 hostname：选中「共享 hostname、新 id」那个选项后，
    // 表格必须只剩它一条——如果内部误用了 hostname 当过滤值，两条同 hostname 的 job
    // 会同时留在表里，这条断言会直接失败。
    await page.getByRole('option', { name: sharedNewLabel, exact: true }).click()
    await expect(page.getByRole('cell', { name: sharedHostname })).toHaveCount(1)
    // 「端点」列显示的 id 前缀必须是新 id，不是旧 id——双重确认过滤命中的是对的那一条。
    await expect(page.getByText(`${sharedIdNew.slice(0, 8)}…`)).toBeVisible()
    await expect(page.getByText(`${sharedIdOld.slice(0, 8)}…`)).toHaveCount(0)
  })
})
