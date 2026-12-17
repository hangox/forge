// 管理台双语基础回归：真实 Vite 页面验证首次语言候选、切换和持久化。
import { test, expect } from './fixtures/stack'

async function expectNoChineseUi(page: import('@playwright/test').Page) {
  const content = await page.evaluate(() => {
    const ignored = (node: Element) => node.closest('pre, code, [data-raw-diagnostic], [data-log-output]') !== null
    const text: string[] = []
    const walker = document.createTreeWalker(document.body, NodeFilter.SHOW_TEXT)
    while (walker.nextNode()) {
      const node = walker.currentNode as Text
      if (node.nodeValue?.trim() && node.parentElement && !ignored(node.parentElement)) text.push(node.nodeValue)
    }
    const attributes: string[] = []
    for (const element of document.querySelectorAll<HTMLElement>('[aria-label], [title], [placeholder]')) {
      if (ignored(element)) continue
      for (const name of ['aria-label', 'title', 'placeholder']) {
        const value = element.getAttribute(name)
        if (value) attributes.push(value)
      }
    }
    return [...text, ...attributes].join(' ')
  })
  expect(content).not.toMatch(/[\u4e00-\u9fff]/)
}

test('语言切换后持久化，并同步 html lang 与 aria label', async ({ page, stack }) => {
  await stack.goto(page, '/login')

  const language = page.getByLabel('语言')
  await expect(language).toHaveValue('zh-CN')

  await page.getByLabel('token').fill('invalid-token-for-i18n-test')
  await page.getByRole('button', { name: '登录' }).click()
  await expect(page.getByText('Token 无效或已过期。')).toBeVisible()

  await language.selectOption('en-US')

  await expect(page.locator('html')).toHaveAttribute('lang', 'en-US')
  await expect(page.getByLabel('Language')).toHaveValue('en-US')
  await expect(page.getByText('Paste your token to enter the build control center')).toBeVisible()
  await expect(page.getByText('The token is invalid or expired.')).toBeVisible()
  await expect(page.evaluate(() => window.localStorage.getItem('forge.locale'))).resolves.toBe('en-US')

  await page.reload()
  await expect(page.getByLabel('Language')).toHaveValue('en-US')
  await expect(page.locator('html')).toHaveAttribute('lang', 'en-US')
})

test('英文视图的主要管理页使用英文 UI 文案', async ({ page, stack }) => {
  await stack.goto(page, '/login')
  await page.getByLabel('token').fill(stack.bootstrapKey)
  await page.getByRole('button', { name: '登录' }).click()
  await expect(page.getByRole('heading', { name: '概览' })).toBeVisible()
  await page.getByLabel('语言').selectOption('en-US')

  await page.goto(`${stack.baseURL}/projects`)
  await page.getByPlaceholder('Project name, e.g. acme_android').fill('i18n-e2e-project')
  await page.getByRole('button', { name: 'Create and issue token' }).click()
  await expect(page.getByText(/✓ Created /)).toBeVisible()
  await page.getByRole('button', { name: 'Archive' }).first().click()
  await expect(page.getByRole('alertdialog')).toContainText('All tokens for this project will be revoked')
  await expect(page.getByRole('alertdialog')).toContainText('Archive')
  await expectNoChineseUi(page)
  await page.getByRole('button', { name: 'Cancel' }).click()

  // `/release-tokens` 已并入 `/releases?tab=tokens`；`/webhooks` 遍历三个标签及 `/settings`、`/subscribe`（登录态自动跳 `/webhooks?tab=subscriptions`），确保 en-US 下无任何中文字符。
  for (const path of ['/', '/jobs', '/runners', '/runner-telemetry', '/relays', '/projects', '/workspaces', '/reports', '/releases', '/webhooks', '/webhooks?tab=subscriptions', '/webhooks?tab=deliveries', '/settings', '/subscribe']) {
    await page.goto(`${stack.baseURL}${path}`)
    await expect(page.locator('html')).toHaveAttribute('lang', 'en-US')
    await expectNoChineseUi(page)
  }
})

test('浏览器首选语言为英文且没有持久化选择时，首次进入使用 en-US', async ({ browser, stack }) => {
  const context = await browser.newContext({ locale: 'en-US' })
  await context.addInitScript(() => window.localStorage.removeItem('forge.locale'))
  const page = await context.newPage()
  try {
    await stack.goto(page, '/login')
    await expect(page.locator('html')).toHaveAttribute('lang', 'en-US')
    await expect(page.getByLabel('Language')).toHaveValue('en-US')

    await page.goto(`${stack.baseURL}/subscribe`)
    await expect(page.locator('html')).toHaveAttribute('lang', 'en-US')
    await expectNoChineseUi(page)
  } finally {
    await context.close()
  }
})
