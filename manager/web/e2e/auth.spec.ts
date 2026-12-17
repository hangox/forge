// manager/web/e2e/auth.spec.ts —— 会话闭环冒烟（19 §9.1 第 1 条）
//
// 【设计意图】这是整套 Playwright 基建的"冒烟证明"：真实 manager + 真实 vite + 真实 /api/session
// 登录（不在浏览器里伪造 cookie）→ 路由保护 → 登出。它不 mock 任何东西——登录用的是真实
// bootstrap key、真实 HttpOnly cookie，页面走真实 vite 代理。A/E 表用例都建立在它证明的这条
// 证据链之上：如果这里的登录都断了，后面所有用例的失败都无从归因。

import { test, expect } from './fixtures/stack'
import { makeAdminClient } from './fixtures/manager'
import { loginButton } from './helpers/login'

test('未登录访问受保护页 → 重定向 /login', async ({ page, stack }) => {
  await stack.goto(page, '/')
  await expect(page).toHaveURL(/\/login/)
})

test('真实登录 → Dashboard 可达 → whoami 为 admin', async ({ page, stack }) => {
  await stack.goto(page, '/login')
  await expect(page.getByRole('heading', { name: 'forge manager' })).toBeVisible()

  await page.getByLabel('token').fill(stack.bootstrapKey)
  await loginButton(page).click()

  // 路由保护通过后落在 Dashboard（h1 标题）。
  await expect(page.getByRole('heading', { name: '概览' })).toBeVisible()
  await expect(page).toHaveURL(/\/$/)

  // 会话身份：直连 manager 走真实登录拿 cookie，whoami 是 admin/page。
  const client = await makeAdminClient(stack.managerUrl, stack.bootstrapKey)
  const whoami = await client.whoami()
  expect(whoami).toEqual({ kind: 'page', name: null, role: 'admin' })
})

test('登录态跨导航保持（cookie 会话不丢）', async ({ page, stack }) => {
  const client = await makeAdminClient(stack.managerUrl, stack.bootstrapKey)
  expect(await client.whoami()).toMatchObject({ role: 'admin' })

  // 页面侧重新加载后仍是登录态（cookie 在浏览器里持久）。
  await stack.goto(page, '/login')
  await page.getByLabel('token').fill(stack.bootstrapKey)
  await loginButton(page).click()
  await expect(page.getByRole('heading', { name: '概览' })).toBeVisible()

  await page.goto(stack.baseURL + '/relays')
  await expect(page.getByRole('heading', { name: 'Relay' })).toBeVisible()
})

test('登出后 whoami 失效（DELETE /api/session 清 cookie）', async ({ stack }) => {
  const client = await makeAdminClient(stack.managerUrl, stack.bootstrapKey)
  expect(await client.whoami()).toMatchObject({ role: 'admin' })

  await client.logout()
  await expect(client.whoami()).rejects.toMatchObject({ status: 401 })
})
