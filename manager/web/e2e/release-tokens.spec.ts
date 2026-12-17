// manager/web/e2e/release-tokens.spec.ts —— 发布凭据页的前端契约（docs/design/24 §六.5）
//
// 同 releases-ui.spec.ts 的理由：这一页要摆的三种状态（一次性明文 / 已撤销灰行 / 从未使用）
// 用 stub 才造得出来，而且不该被后端进度挡住。凭据本身的行为（撤销立即生效、只存 hash）
// 由 manager 侧用例覆盖。
//
// 🔴 特别钉住两条最容易悄悄坏掉的：
//   ① 明文**只在创建响应里出现一次**——列表接口绝不能再出现它（出现了就是多一个泄露面）；
//   ② "最近使用 = 从未使用" 与 "已撤销" 是两件事，不能都渲染成空白（§㉟：缺席和"没有"同形）。

import type { Page } from '@playwright/test'
import { test, expect } from './fixtures/stack'
import { loginButton } from './helpers/login'
import { expectApplicationShell } from './helpers/assertions'

const LIST_GLOB = '**/api/release-tokens'

async function login(page: Page, stack: { baseURL: string; bootstrapKey: string }): Promise<void> {
  await page.goto(stack.baseURL + '/login')
  await page.getByLabel('token').fill(stack.bootstrapKey)
  await loginButton(page).click()
  await expectApplicationShell(page)
}

function tokenRow(id: string, over: Record<string, unknown> = {}) {
  return { id, name: null, createdAt: 1_788_000_000_000, lastUsedAt: null, revokedAt: null, ...over }
}

test.describe('T 表：发布凭据页', () => {
  test('T1 列表：已撤销 / 从未使用 / 在用三种行分开显示，计数同时给在用与总数', async ({ page, stack }) => {
    await login(page, stack)
    await page.route(LIST_GLOB, (route) =>
      route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({
          items: [
            tokenRow('tok_active1', { name: 'gitlab-stage', createdAt: 1_788_000_000_000 }),
            tokenRow('tok_used', { name: 'rotating-old', lastUsedAt: 1_788_000_900_000 }),
            tokenRow('tok_revoked', { name: 'retired', revokedAt: 1_788_001_000_000 }),
          ],
        }),
      }),
    )
    await page.goto(stack.baseURL + '/releases?tab=tokens')

    await expect(page.getByText('gitlab-stage')).toBeVisible()
    // 从未通过鉴权 ≠ 已撤销 ≠ 空白：三句不同的话
    await expect(page.getByText('从未使用').first()).toBeVisible()
    await expect(page.getByText(/^已撤销（/).first()).toBeVisible()
    // 标题同时给"在用"和"共"两个数——只给一个数的话，"3 条里 3 条已撤销"和
    // "3 条都在用"在页面上会长得一模一样。
    await expect(page.getByText('已签发的发布凭据（2 条在用 / 共 3 条）')).toBeVisible()
    await page.unroute(LIST_GLOB)
  })

  test('T2 创建：一次性明文 + "填去哪"的指示（Masked + Protected）确实渲染出来', async ({ page, stack }) => {
    await login(page, stack)
    const oneTime = 'frk_ONETIMEPLAINTVALUE0123456789'
    await page.route(LIST_GLOB, (route) =>
      route.request().method() === 'POST'
        ? route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify({ tokenId: 'tok_new', token: oneTime }) })
        : route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify({ items: [] }) }),
    )
    await page.goto(stack.baseURL + '/releases?tab=tokens')
    await expect(page.getByText('还没有发布凭据')).toBeVisible()

    await page.getByPlaceholder(/gitlab-stage-client-release/).fill('ci')
    await page.getByRole('button', { name: '创建', exact: true }).click()

    await expect(page.getByText(oneTime)).toBeVisible()
    await expect(page.getByText(/Settings → CI\/CD → Variables/)).toBeVisible()
    await expect(page.getByText(/Masked \+ Protected/)).toBeVisible()
    // tag 也要 protected——只设变量不设 tag 等于没设，这句是最容易漏的一半
    await expect(page.getByText(/protected tag/).last()).toBeVisible()
    await page.unroute(LIST_GLOB)
  })

  test('T3 撤销确认框说清轮换顺序与"最近使用"这个证据，且取消不发出任何写请求', async ({ page, stack }) => {
    await login(page, stack)
    const writes: string[] = []
    await page.route(LIST_GLOB, (route) => {
      if (route.request().method() !== 'GET') writes.push(route.request().method() + ' ' + route.request().url())
      return route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({ items: [tokenRow('tok_x', { name: 'gitlab-stage' })] }),
      })
    })
    await page.goto(stack.baseURL + '/releases?tab=tokens')
    await page.getByRole('button', { name: '撤销', exact: true }).click()
    const dialog = page.getByRole('alertdialog')
    await expect(dialog).toContainText('立即生效且不可恢复')
    await expect(dialog).toContainText('先建新的一条')
    await expect(dialog).toContainText('从未使用') // 这一条在种子里没被使用 → 说"从未使用"而不是空白
    await dialog.getByRole('button', { name: '取消' }).click()
    await expect(dialog).toHaveCount(0)
    // 原始事实 + 结论：只是打开确认框看了文案就取消，不该有任何写请求
    expect(writes).toEqual([])
    await page.unroute(LIST_GLOB)
  })
})
