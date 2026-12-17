// manager/web/e2e/client-reports-network-diagnosis-interaction.spec.ts —— T5 的**交互**那一半
// （可展开区块 + 复制按钮，2026-09-14 用户拍板的形态）
//
// 【为什么与五态那份分开】`client-reports-network-diagnosis.spec.ts` 钉的是**五态分类与基调**
// （那份写在交互需求确认之前，断言的是收起状态下仍然存在的 `p[title]` 与基调类）。
// 这一份只钉**用户点得出来的两个动作**：展开/收起、复制到剪贴板。
//
// 【为什么必须有 e2e，而不是"组件看着没问题"】`NetworkDiagnosisLine` 是 `.tsx`，本仓库 web
// 单测只跑 `src/lib/**` 的纯函数（无 jsdom）。纯函数只能证明"分类对、复制文本拼得对"，
// **证明不了"点了展开真的会展开、点了复制真的把那段文字放进剪贴板"**——中间那一步接线
// （`useState` 的翻转、`aria-expanded` 的联动、`CopyButton` 真的拿到我们拼的那段文本）
// 是任何单测都碰不到的（§115：缺陷长在两层之间的接缝上）。
//
// 【复制怎么验】Playwright 里读剪贴板要显式授权（`clipboard-read`/`clipboard-write`），
// 本文件在用例内 `grantPermissions`。断言分成两层：
//   ① 主判据：剪贴板里的**内容**（job / 主机 / 报告 id / 状态 / 结论原文 / 目标清单）；
//   ② 兜底观感：按钮文案翻转成"已复制"（`CopyButton` 的既有行为）——万一某个环境读不到
//      剪贴板，至少还能看出"点了没反应"和"点了有反应"的区别。

import { test, expect } from './fixtures/stack'
import { makeAdminClient } from './fixtures/manager'
import { submitBuild, apiReq, adminCookie } from './fixtures/jobs'
import { loginButton } from './helpers/login'
import { makeReportBundle } from './helpers/report-bundle'

/** 一条真实形态的结论（前缀 + 目标清单 + 下一步指引都在里面）。 */
const DIAGNOSIS =
  'LNP 自诊断：全部 2 个 relay 目标启动时 TCP 连接均被内核以 EHOSTUNREACH 拒绝（["http://10.217.44.137:3340/", "http://10.217.44.138:3340/"]），' +
  '且均确认是直连网段邻居（route 无 gateway、且不是隧道接口）、对照目标可达——强烈疑似 macOS 本地网络隐私策略（Local Network Privacy）未授权本进程访问本地网络。'

async function seedOneReport(stack: { managerUrl: string; bootstrapKey: string; testRunId: string }, diagnosis: string | null) {
  const admin = await makeAdminClient(stack.managerUrl, stack.bootstrapKey)
  const project = await admin.createProject(`e2e-t5i-${stack.testRunId}-${Math.random().toString(36).slice(2, 8)}`)
  const { jobId } = await submitBuild(stack.managerUrl, project, `t5i-${Math.random().toString(36).slice(2, 8)}`)
  const uploaded = await admin.uploadReport(project.token, makeReportBundle(diagnosis), {
    hostname: 'qa-lnp-host',
    jobId,
  })
  return { admin, project, jobId, reportId: uploaded.reportId, cookie: await adminCookie(stack.managerUrl, stack.bootstrapKey) }
}

test.describe('T5：诊断区块的可展开 + 可复制', () => {
  test('默认收起；点上「展开」出现结构化区块（状态 / 涉及目标 / 完整原文），再点收起', async ({ page, stack }) => {
    const { jobId, reportId, cookie } = await seedOneReport(stack, DIAGNOSIS)

    // 先证明 manager 侧真的解出了这段文本（手写 tar 的自证，见 helpers/report-bundle.ts）。
    const res = await apiReq(stack.managerUrl, 'GET', `/api/reports?jobId=${encodeURIComponent(jobId)}`, { cookie })
    const items = (res.json!.items ?? []) as Array<{ reportId: string; networkDiagnosis: string | null }>
    expect(items.find((i) => i.reportId === reportId)?.networkDiagnosis).toBe(DIAGNOSIS)

    await stack.goto(page, '/login')
    await page.getByLabel('token').fill(stack.bootstrapKey)
    await loginButton(page).click()
    await stack.goto(page, `/jobs/${jobId}`)

    const panel = page.locator(`#network-diagnosis-${reportId}`)
    // ⚠️ **按 `aria-controls` 定位，不按按钮文案**：那个文案点击后会从"展开"变成"收起"，
    // 拿它当 locator 会在点击之后失配（第一版就是这么写的，红在这里——不是实现的问题，
    // 是"用会变的东西当锚点"这个老毛病）。`aria-controls` 指向面板 id，从头到尾不变。
    const toggle = page.locator(`button[aria-controls="network-diagnosis-${reportId}"]`)

    // ① 默认收起：区块不在 DOM 里（不是"渲染了但看不见"——那样会撑长列表）。
    await expect(panel).toHaveCount(0)
    await expect(toggle).toHaveAttribute('aria-expanded', 'false')
    await expect(toggle).toContainText(/展开|Expand/)

    // ② 展开：结构化区块出现，且三样都在——状态、涉及目标（逐条）、完整原文。
    await toggle.click()
    await expect(panel).toBeVisible()
    await expect(toggle).toHaveAttribute('aria-expanded', 'true')
    // 文案同步翻转（用户据此知道再点一下会收起来）
    await expect(toggle).toContainText(/收起|Collapse/)
    await expect(panel.getByText('状态：')).toBeVisible()
    await expect(panel.getByText('涉及目标：')).toBeVisible()
    // ⚠️ 用 `li` 清单定位，不用 `getByText(目标)`：同一串目标在展开区块里出现**两次**
    // （抽出来的清单 + 完整原文），按文本取会撞 Playwright 的 strict mode——而那两次出现
    // 都是设计要的（清单可扫读、原文不裁剪），所以这里改断言"清单里恰好两条、顺序不变"。
    await expect(panel.locator('li')).toHaveText(['http://10.217.44.137:3340/', 'http://10.217.44.138:3340/'])
    await expect(panel.locator('pre')).toContainText('强烈疑似 macOS 本地网络隐私策略')

    // ③ 收起：区块从 DOM 里消失（回到"列表不臃肿"的状态）。
    await toggle.click()
    await expect(panel).toHaveCount(0)
    await expect(toggle).toHaveAttribute('aria-expanded', 'false')
  })

  test('🔴 点「复制」把"能贴进聊天工具求助"的纯文本放进剪贴板（含 job / 主机 / 报告 id / 结论 / 目标）', async ({
    page,
    stack,
    context,
  }) => {
    const { jobId, reportId } = await seedOneReport(stack, DIAGNOSIS)
    await context.grantPermissions(['clipboard-read', 'clipboard-write'])

    await stack.goto(page, '/login')
    await page.getByLabel('token').fill(stack.bootstrapKey)
    await loginButton(page).click()
    await stack.goto(page, `/jobs/${jobId}`)

    const section = page.locator('section[aria-labelledby="client-reports-title"]')
    await section.getByRole('button', { name: /复制|Copy/ }).click()

    // 兜底观感：CopyButton 的既有行为（点了会翻转成"已复制"）。
    await expect(section.getByRole('button', { name: /已复制|Copied/ })).toBeVisible()

    const copied = await page.evaluate(() => navigator.clipboard.readText())
    // 主判据：拿到这段的人要能一眼看到"哪台机器、哪个 job、结论是什么、下一步该找谁"。
    for (const must of [jobId, 'qa-lnp-host', reportId, '连通性自诊断结论', DIAGNOSIS, 'http://10.217.44.137:3340/']) {
      expect(copied).toContain(must)
    }
    // 纯文本，不是 HTML/JSON 外壳（用户要直接粘进聊天窗口）。
    expect(copied.startsWith('【forge 客户端连通性自诊断】')).toBe(true)
  })

  test('旧版本报告（没有该字段）也有复制入口，且明说"没有这个字段"而不是"结论为空"', async ({ page, stack, context }) => {
    const { jobId } = await seedOneReport(stack, null)
    await context.grantPermissions(['clipboard-read', 'clipboard-write'])

    await stack.goto(page, '/login')
    await page.getByLabel('token').fill(stack.bootstrapKey)
    await loginButton(page).click()
    await stack.goto(page, `/jobs/${jobId}`)

    // 这一档**没有**展开按钮（没有可展开的内容），但复制按钮在——求助时"这份包没这个字段"
    // 本身也是一条信息。
    const section = page.locator('section[aria-labelledby="client-reports-title"]')
    await expect(section.locator('button[aria-controls]')).toHaveCount(0)
    await section.getByRole('button', { name: /复制|Copy/ }).click()

    const copied = await page.evaluate(() => navigator.clipboard.readText())
    expect(copied).toContain('无记录')
    expect(copied).toContain('更早版本的 CLI')
  })
})
