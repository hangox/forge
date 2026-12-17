// manager/web/e2e/webhooks.spec.ts —— 告警通知页（页面内通道编辑、群聊/成员订阅、/subscribe 分流与设置阈值）端到端测试

import http from 'node:http'
import { test, expect } from './fixtures/stack'
import { expectApplicationShell } from './helpers/assertions'
import { loginButton } from './helpers/login'

test('页面内配置 POPO 通道（无弹窗）、一键测试、投递历史与设置阈值热保存', async ({ page, stack }) => {
  const receivedBodies: Array<Record<string, unknown>> = []
  const mockServer = http.createServer((req, res) => {
    const chunks: Buffer[] = []
    req.on('data', (chunk) => chunks.push(chunk as Buffer))
    req.on('end', () => {
      receivedBodies.push(JSON.parse(Buffer.concat(chunks).toString('utf8')) as Record<string, unknown>)
      res.writeHead(200, { 'Content-Type': 'application/json' })
      res.end(JSON.stringify({ data: { msgId: 'e2e_msg_1' }, errcode: 0, errmsg: 'ok' }))
    })
  })
  await new Promise<void>((resolve) => mockServer.listen(0, '127.0.0.1', () => resolve()))
  const addr = mockServer.address() as { port: number }
  const webhookUrl = `http://127.0.0.1:${addr.port}/open-apis/robots/v1/hook/e2e`

  try {
    await page.goto(`${stack.baseURL}/login`)
    await page.getByLabel('token').fill(stack.bootstrapKey)
    await loginButton(page).click()
    await expectApplicationShell(page)

    // 进入左侧栏「告警通知」页
    await page.getByRole('link', { name: '告警通知' }).click()
    await expect(page.getByRole('heading', { name: '告警通知' })).toBeVisible()

    // 进入页面内全宽通道编辑器（无 dialog 弹窗）
    await page.getByRole('button', { name: '新增通知通道' }).click()
    await expect(page.getByRole('dialog')).toHaveCount(0)
    await expect(page.getByRole('heading', { name: '新增通知通道' })).toBeVisible()

    await page.getByLabel('通道名称').fill('POPO E2E 联调群')
    await page.getByRole('radio', { name: /POPO 自定义机器人/ }).click()
    await page.getByLabel('Webhook URL').fill(webhookUrl)
    await page.getByLabel('签名密钥（可选）').fill('e2e-popo-secret')
    await page.getByRole('button', { name: '保存' }).first().click()

    await expect(page.getByText('POPO E2E 联调群')).toBeVisible()
    await expect(page.getByText('已加签')).toBeVisible()

    // 一键发送测试
    await page.getByRole('button', { name: '发送测试' }).click()
    await expect(page.getByText(/测试发送成功/)).toBeVisible()
    expect(receivedBodies).toHaveLength(1)
    expect(receivedBodies[0]).toHaveProperty('message')
    expect(receivedBodies[0]).toHaveProperty('timestamp')
    expect(receivedBodies[0]).toHaveProperty('signData')

    // 切换到「投递历史」shadcn Tab 并展开查看载荷
    await page.getByRole('tab', { name: '投递历史' }).click()
    await expect(page).toHaveURL(/\/webhooks\?tab=deliveries/)
    await expect(page.getByRole('cell', { name: 'POPO E2E 联调群' })).toBeVisible()
    await expect(page.getByRole('cell', { name: '测试通知' })).toBeVisible()
    await page.getByRole('cell', { name: 'POPO E2E 联调群' }).click()
    await expect(page.getByText('事件载荷：')).toBeVisible()
    await expect(page.getByText('e2e_msg_1')).toBeVisible()

    // 前往 /settings 更新告警阈值并刷新验证持久化
    await page.getByRole('link', { name: '设置' }).click()
    await expect(page.getByText('Runner 告警阈值与链接')).toBeVisible()
    await page.getByLabel('离线判定（秒）').fill('90')
    await page.getByLabel('管理页外部地址（可选）').fill('https://forge.internal')
    await page.getByRole('button', { name: '保存' }).last().click()
    await expect(page.getByText('告警设置已保存并立即生效')).toBeVisible()

    await page.reload()
    await expect(page.getByLabel('离线判定（秒）')).toHaveValue('90')
    await expect(page.getByLabel('管理页外部地址（可选）')).toHaveValue('https://forge.internal')
  } finally {
    mockServer.closeAllConnections?.()
    await new Promise<void>((resolve) => mockServer.close(() => resolve()))
  }
})

test('POPO 群聊订阅 + 个人自助订阅全流程（无弹窗创建群订阅与测试、/subscribe 免登录及登录态分流）', async ({ page, stack }) => {
  const sentPopoBodies: Array<{ receiver: string; msgType: string; message: Record<string, unknown> }> = []
  const mockPopo = http.createServer((req, res) => {
    const chunks: Buffer[] = []
    req.on('data', (chunk) => chunks.push(chunk as Buffer))
    req.on('end', () => {
      const body = Buffer.concat(chunks).toString('utf8')
      if (req.url === '/open-apis/robots/v1/token') {
        res.writeHead(200, { 'Content-Type': 'application/json' })
        res.end(JSON.stringify({ errcode: 0, errmsg: 'ok', data: { accessToken: 'e2e_app_tok', accessExpiredAt: Date.now() + 3600_000 } }))
        return
      }
      if (req.url === '/open-apis/robots/v1/im/send-msg') {
        const parsed = JSON.parse(body) as { receiver: string; msgType: string; message: Record<string, unknown> }
        sentPopoBodies.push(parsed)
        res.writeHead(200, { 'Content-Type': 'application/json' })
        res.end(JSON.stringify({ errcode: 0, errmsg: 'ok', data: { msgInfo: { [parsed.receiver]: `e2e_${sentPopoBodies.length}` } } }))
        return
      }
      res.writeHead(404)
      res.end()
    })
  })
  await new Promise<void>((resolve) => mockPopo.listen(0, '127.0.0.1', () => resolve()))
  const port = (mockPopo.address() as { port: number }).port
  const popoBaseUrl = `http://127.0.0.1:${port}`

  try {
    // 管理员在页面内配置 POPO 应用机器人与 managerPublicUrl
    await page.goto(`${stack.baseURL}/login`)
    await page.getByLabel('token').fill(stack.bootstrapKey)
    await loginButton(page).click()
    await expectApplicationShell(page)

    await page.getByRole('link', { name: '告警通知' }).click()
    await page.getByRole('button', { name: '新增通知通道' }).click()
    await page.getByLabel('通道名称').fill('Forge构建告警')
    await page.getByLabel('AppKey').fill('DEMO9E2E')
    await page.getByLabel('AppSecret').fill('e2e-app-secret')
    await page.getByLabel('消息卡片模板 ID（可选）').fill('series_0000000')
    await page.getByLabel('POPO 开放平台地址').fill(popoBaseUrl)
    await page.getByRole('button', { name: '保存' }).first().click()
    await expect(page.getByText('仅告警订阅底座')).toBeVisible()

    // 切换到「告警订阅」，测试在页面内直接添加 POPO 群聊订阅并发送群测试卡片
    await page.getByRole('tab', { name: '告警订阅' }).click()
    await expect(page).toHaveURL(/\/webhooks\?tab=subscriptions/)
    await page.getByRole('button', { name: '新增群聊 / 成员订阅' }).click()
    await expect(page.getByRole('dialog')).toHaveCount(0)
    await page.getByLabel('订阅目标（POPO 群 ID 或邮箱）').fill('8800123')
    await expect(page.getByText('识别为：POPO 群聊')).toBeVisible()
    await page.getByPlaceholder(/手动补充 Tag/).last().fill('acme-app-ios')
    await page.getByRole('button', { name: '添加' }).last().click()
    await page.getByRole('button', { name: '保存' }).click()

    await expect(page.getByText('8800123', { exact: true })).toBeVisible()
    await page.getByRole('button', { name: '测试发送 8800123' }).click()
    await expect(page.getByText(/已向 8800123 发送测试告警卡片/)).toBeVisible()
    expect(sentPopoBodies).toHaveLength(1)
    expect(sentPopoBodies[0]!.receiver).toBe('8800123')

    // 配置外部管理页地址，然后登出走个人免登录订阅流程
    await page.getByRole('link', { name: '设置' }).click()
    await page.getByLabel('管理页外部地址（可选）').fill(stack.baseURL)
    await page.getByRole('button', { name: '保存' }).last().click()
    await expect(page.getByText('告警设置已保存并立即生效')).toBeVisible()

    await page.getByRole('button', { name: /admin/i }).click()
    await page.getByRole('menuitem', { name: '退出登录' }).click()
    await page.getByRole('link', { name: /个人 POPO 告警自助订阅/ }).click()
    await expect(page.getByRole('heading', { name: 'Forge Runner 告警自助订阅' })).toBeVisible()

    await page.getByLabel('POPO 邮箱').fill('alice@company.com')
    await page.getByRole('button', { name: '发送 POPO 验证卡片' }).click()
    await expect(page.getByText(/验证卡片已发送至 alice@company\.com/)).toBeVisible()
    expect(sentPopoBodies).toHaveLength(2)

    const verifyUrl = (sentPopoBodies[1]!.message.publicVariableMap as Record<string, string>).linkUrl!
    expect(verifyUrl).toContain('/subscribe?token=subt_')

    // 未登录同事点开 Magic Link，地址栏 token 立即剥离并进入第 2 步
    await page.goto(verifyUrl)
    await expect(page.getByText('alice@company.com')).toBeVisible()
    await expect(page).toHaveURL(/\/subscribe$/)
    expect(page.url()).not.toContain('token=')

    await page.getByPlaceholder(/手动补充 Tag/).fill('acme-app-android')
    await page.getByRole('button', { name: '添加' }).click()
    await page.getByRole('button', { name: '保存订阅' }).click()
    await expect(page.getByText(/个人订阅设置已保存/)).toBeVisible()

    await page.getByRole('button', { name: '发送测试卡片给我' }).click()
    await expect(page.getByText(/测试卡片已发送至你的 POPO 单聊窗口/)).toBeVisible()
    expect(sentPopoBodies).toHaveLength(3)

    // 管理员回到 /webhooks?tab=subscriptions 查看团队与群聊订阅（同时包含 8800123 与 alice@company.com）
    await page.goto(`${stack.baseURL}/login`)
    await page.getByLabel('token').fill(stack.bootstrapKey)
    await loginButton(page).click()
    await page.getByRole('link', { name: '告警通知' }).click()
    await page.getByRole('tab', { name: '告警订阅' }).click()
    await expect(page).toHaveURL(/\/webhooks\?tab=subscriptions/)
    await expect(page.getByText('8800123', { exact: true })).toBeVisible()
    await expect(page.getByText('alice@company.com', { exact: true })).toBeVisible()
    await expect(page.getByText('acme-app-android')).toBeVisible()

    // 已登录态访问 /subscribe?token=... 会自动分流到 /webhooks?tab=subscriptions，并正常加载配置及退订
    await page.goto(verifyUrl)
    // 等待 SelfSubscribePanel 的 useEffect replaceState 完成 token= 剥离后再做终态断言
    await expect(page).toHaveURL(/\/webhooks\?tab=subscriptions$/)
    expect(page.url()).not.toContain('token=')
    await page.getByRole('button', { name: '退订并删除' }).click()
    await page.getByRole('button', { name: '确认退订' }).click()
    await expect(page.getByText(/已退订并删除个人告警配置/)).toBeVisible()
  } finally {
    mockPopo.closeAllConnections?.()
    await new Promise<void>((resolve) => mockPopo.close(() => resolve()))
  }
})
