// manager/web/e2e/error-states.spec.ts —— E 表：错误态不是空态（docs/design/19 §9.4 E）
//
// 【设计意图】抓"API 500 后页面把故障误报成空数据"这类缺陷（19 §9.1 第 3 条）——这是最危险的
// 一类：不是界面什么都不说，而是说了但说错了，让人照着"还没有数据"去催同事，失败后还怀疑是
// 自己的问题（§㉞）。每条用例对四个列表端点之一注入 500，断言四件事：loading 有限时间结束、
// 出现"加载失败 + 重试"、**不出现**"还没有数据"、重试恢复 200 后展示真实数据（空 manager 的
// 真实数据 = 诚实的空态，这是唯一允许"还没有"出现的时刻）。
//
// 【关于 page.route】19 §9.3 禁的是"正常用例 mock manager API 躲开真实后端"；错误态用例是
// 显式白名单例外——注入的 body 原样复制 manager 真实 unhandled-error 形态
// （lib/errors.ts handleError：`{error:'internal error', code:'INTERNAL'}`，500），不伪造成功
// 路径。恢复步骤 unroute 后点"重试"，请求打到真实 manager。
//
// 【当前红/绿状态（developer 统一错误口径 §8.3 未落地）】deploy-template 已实现错误态 →
// 绿；relays 列表 / workspaces / reports 尚无"加载失败+重试" → 红，正是本表要卡的门。

import { test, expect, type Page } from './fixtures/stack'
import { assertErrorState, expectApplicationShell } from './helpers/assertions'
import { loginButton } from './helpers/login'

/** 登录进管理页（admin bootstrap key）。 */
async function login(page: Page, stack: { baseURL: string; bootstrapKey: string }): Promise<void> {
  await page.goto(stack.baseURL + '/login')
  await page.getByLabel('token').fill(stack.bootstrapKey)
  await loginButton(page).click()
  await expectApplicationShell(page)
}

/** 对匹配 glob 的请求注入 500（body 同真实 unhandled-error）。返回恢复函数（unroute）。 */
async function inject500(page: Page, urlGlob: string): Promise<() => Promise<void>> {
  await page.route(urlGlob, (route) =>
    route.fulfill({
      status: 500,
      contentType: 'application/json',
      body: JSON.stringify({ error: 'internal error', code: 'INTERNAL' }),
    }),
  )
  return () => page.unroute(urlGlob)
}

test.describe('E 表：错误态不是空态', () => {
  test('E1 /api/relays 500：加载失败+重试，不误报空态；重试恢复后回到真实空态', async ({ page, stack }) => {
    await login(page, stack)
    const recover = await inject500(page, '**/api/relays')
    await page.goto(stack.baseURL + '/relays')

    await assertErrorState(page, /还没有 relay/)

    await recover()
    await page.getByRole('button', { name: /重试/ }).first().click()
    await expect(page.getByText(/加载失败/)).toHaveCount(0)
    await expect(page.getByText(/还没有 relay/)).toBeVisible()
  })

  test('E2 /api/relays/deploy-template 500：展开模板后错误态+重试，恢复后模板内容出现', async ({ page, stack }) => {
    await login(page, stack)
    await page.goto(stack.baseURL + '/relays')

    // 模板查询是 enabled: open，必须先注入 500 再点"展开模板"。
    const recover = await inject500(page, '**/api/relays/deploy-template')
    await page.getByRole('button', { name: '展开模板' }).click()

    await assertErrorState(page, /config\.toml/)

    await recover()
    await page.getByRole('button', { name: /重试/ }).first().click()
    await expect(page.getByText(/加载失败/)).toHaveCount(0)
    await expect(page.getByText(/config\.toml/).first()).toBeVisible()
  })

  test('E3 /api/workspaces 500：加载失败+重试，不误报空态；重试恢复后回到真实空态', async ({ page, stack }) => {
    await login(page, stack)
    const recover = await inject500(page, '**/api/workspaces')
    await page.goto(stack.baseURL + '/workspaces')

    await assertErrorState(page, /还没有任何 workspace/)

    await recover()
    await page.getByRole('button', { name: /重试/ }).first().click()
    await expect(page.getByText(/加载失败/)).toHaveCount(0)
    await expect(page.getByText(/还没有任何 workspace/)).toBeVisible()
  })

  test('E4 /api/reports 500：加载失败+重试，不误报空态；重试恢复后回到真实空态', async ({ page, stack }) => {
    await login(page, stack)
    const recover = await inject500(page, '**/api/reports')
    await page.goto(stack.baseURL + '/reports')

    await assertErrorState(page, /还没有任何客户端日志上传/)

    await recover()
    await page.getByRole('button', { name: /重试/ }).first().click()
    await expect(page.getByText(/加载失败/)).toHaveCount(0)
    await expect(page.getByText(/还没有任何客户端日志上传/)).toBeVisible()
  })
})
