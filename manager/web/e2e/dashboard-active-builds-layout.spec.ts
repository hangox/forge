// manager/web/e2e/dashboard-active-builds-layout.spec.ts —— 概览页「活跃构建」长命令排版回归
//
// 验证长构建命令在活跃构建卡片内折行时，左侧状态徽标（圆点 + 文字）与右侧「查看日志」按钮
// 保持水平单行且圆点不被压扁，状态徽标与命令首行顶部对齐、行内无横向溢出。

import { test, expect } from './fixtures/stack'
import { makeAdminClient } from './fixtures/manager'
import { BUILD_CONFIG, apiReq, assertOk } from './fixtures/jobs'
import { loginButton } from './helpers/login'
import { expectApplicationShell } from './helpers/assertions'

test('概览页活跃构建卡片在超长命令下不挤压状态徽标和查看日志按钮', async ({ page, stack }) => {
  const admin = await makeAdminClient(stack.managerUrl, stack.bootstrapKey)

  const runnerName = `e2e-layout-runner-${Date.now().toString(36)}`
  const runnerRes = await apiReq(stack.managerUrl, 'POST', '/v1/runners/register', {
    token: stack.bootstrapKey,
    body: {
      name: runnerName,
      hostname: runnerName,
      httpUrl: 'http://127.0.0.1:1',
      labels: [],
      maxConcurrent: 1,
      workspaceRoot: '/srv/forge',
    },
  })
  assertOk(runnerRes, '注册 runner')
  const runnerId = runnerRes.json!.runnerId as string
  const runnerToken = runnerRes.json!.runnerToken as string

  const project = await admin.createProject(`e2e-layout-${Date.now().toString(36)}`)
  const longCommand = [
    './gradlew',
    ':main:assembleCommonRelease',
    '-Ptest=false',
    '-PenableLog=false',
    '-PbetaVersion=false',
    '-Pdebug=false',
    '-PpluginMode=true',
    '-PappType=0',
    '-PabiFilters=arm64-v8a',
    '--no-daemon',
  ]
  const buildRes = await apiReq(stack.managerUrl, 'POST', '/v1/builds', {
    token: project.token,
    body: {
      project: project.name,
      command: longCommand,
      artifacts: ['app/build/outputs/apk/release/app-release.apk'],
      imageTag: 'img:latest',
      config: BUILD_CONFIG,
    },
  })
  assertOk(buildRes, '提交构建')
  const jobId = buildRes.json!.jobId as string
  const jobSecret = buildRes.json!.jobSecret as string

  assertOk(await apiReq(stack.managerUrl, 'PUT', `/v1/builds/${jobId}/lease`, { token: project.token }), '续租')
  const reservationId = `rsv_${jobId.slice(-8)}`
  assertOk(
    await apiReq(stack.managerUrl, 'POST', '/v1/reservations/verify', {
      token: runnerToken,
      body: { jobId, jobSecret, runnerId, manifestVersion: 1, reservationId },
    }),
    'verify reservation',
  )

  await page.goto(stack.baseURL + '/login')
  await page.getByLabel('token').fill(stack.bootstrapKey)
  await loginButton(page).click()
  await expectApplicationShell(page)

  const activeSection = page.getByRole('region', { name: '活跃构建' })
  const row = activeSection.locator('a', { hasText: jobId })
  await expect(row).toBeVisible()

  const badge = row.locator('span').filter({ hasText: /^同步中$/ }).first()
  await expect(badge).toBeVisible()

  const dot = badge.locator('span').first()
  const viewLogs = row.getByText('查看日志')
  const cmdParagraph = row.locator('p').first()

  const [badgeBox, dotBox, viewLogsBox, cmdBox] = await Promise.all([
    badge.boundingBox(),
    dot.boundingBox(),
    viewLogs.boundingBox(),
    cmdParagraph.boundingBox(),
  ])

  expect(badgeBox, '应取到状态徽标 boundingBox').not.toBeNull()
  expect(dotBox, '应取到状态圆点 boundingBox').not.toBeNull()
  expect(viewLogsBox, '应取到查看日志按钮 boundingBox').not.toBeNull()
  expect(cmdBox, '应取到命令段落 boundingBox').not.toBeNull()

  // 状态徽标保持单行横排且圆点不被压扁
  expect(badgeBox!.width).toBeGreaterThan(badgeBox!.height)
  expect(badgeBox!.height).toBeLessThanOrEqual(30)
  expect(Math.abs(dotBox!.width - dotBox!.height)).toBeLessThanOrEqual(1)
  expect(dotBox!.width).toBeGreaterThanOrEqual(7)

  // 查看日志按钮保持单行横排
  expect(viewLogsBox!.width).toBeGreaterThan(viewLogsBox!.height)
  expect(viewLogsBox!.height).toBeLessThanOrEqual(36)

  // 状态徽标与命令首行顶部对齐
  expect(Math.abs(badgeBox!.y - cmdBox!.y)).toBeLessThanOrEqual(6)

  // 行内无横向溢出
  const noHorizontalOverflow = await row.evaluate((el) => el.scrollWidth <= el.clientWidth + 1)
  expect(noHorizontalOverflow).toBe(true)
})
