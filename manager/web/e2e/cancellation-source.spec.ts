// manager/web/e2e/cancellation-source.spec.ts —— 「这次构建是谁取消的」在页面上真的看得见
//
// 【为什么必须有这个文件】这条链 2026-09-04 的实测形态是：**写入端、投影、API 出口四环全通，
// 前端零渲染**。也就是说数据一路到了浏览器，页面只说一个 `canceled`——用户体验上等于这个功能
// 不存在。而它能在四轮独立验收之前一直潜伏，就是因为**整套测试里没有任何一层看"页面上有没有"**：
// 单测测 DB 落库、契约测试测 schema、API 测试测响应体，全绿。
// ⇒ 本文件是那层缺失的守卫。**如果将来有人把这两列从页面上摘掉，这里必须响。**
//
// 【每条用例卡的不是"有东西显示"，而是"能区分"】§㊸：先问「有没有一个更笨的实现也能通过我这条
// 验收」。这里对应的笨实现有三个，每条都配了能杀掉它的断言：
//   笨实现 A「三种 kind 都印同一句『已取消』」→ 被 §一致性/§区分度 用例杀
//   笨实现 B「逢 job 就印一行取消来源」→ 被**没被取消过**的反证用例杀
//   笨实现 C「把 canceledBy 原样打出来当身份」→ 被 admin-session **不出现 page** 那条杀
//   （那条值实测恒为 'page'，`SessionIdentity.kind` 写死 + bootstrap 登录 name=null，
//    显示它就是"说了但说错了"——比不说更害人）
//
// 【造数据全走真实端点】CLI 取消走 `DELETE /v1/builds/:id`、管理页走 `DELETE /api/jobs/:id`、
// replace 走带 `replaceJobId` 的真实提交——三个 kind 分别从各自的**真入口**产生，才证明 kind
// 是真按入口分的，而不是我手填进库里的。见 fixtures/jobs.ts 文件头。
//
// 【唯一一处直写 DB】"字段上线前的历史行"没有任何 API 能产生（那正是它的定义）。做法也不是
// 凭空造一行，而是**先真实取消一条 job、再把那两列改回 NULL**——得到的形状与升级前的存量行
// 逐字节相同。理由写在那条用例里。

import { test, expect, type Page } from './fixtures/stack'
import { makeAdminClient } from './fixtures/manager'
import { queryAll } from './helpers/raw-signals'
import Database from 'better-sqlite3'
import { adminCookie, cancelViaAdmin, cancelViaCli, submitBuild } from './fixtures/jobs'
import { loginButton } from './helpers/login'
import { expectApplicationShell } from './helpers/assertions'

async function login(page: Page, stack: { baseURL: string; bootstrapKey: string }): Promise<void> {
  await page.goto(`${stack.baseURL}/login`)
  await page.getByLabel('token').fill(stack.bootstrapKey)
  await loginButton(page).click()
  await expectApplicationShell(page)
}

/** 详情页头部。**作用域到 header**：页级 getByText 会跟日志区/产物区撞 strict mode。 */
async function detailHeaderText(page: Page, stack: { baseURL: string }, jobId: string): Promise<string> {
  await page.goto(`${stack.baseURL}/jobs/${jobId}`, { waitUntil: 'networkidle' })
  const header = page.locator('header').first()
  await expect(header).toContainText(jobId) // 前置：确认我看的确实是这个 job 的页面，而不是白页/404
  return header.innerText()
}

/** 列表页某一行的文本。按命令里带的唯一 marker 定位——列表**没有 jobId 列**。 */
async function listRowText(page: Page, stack: { baseURL: string }, marker: string): Promise<string> {
  await page.goto(`${stack.baseURL}/jobs`, { waitUntil: 'networkidle' })
  const row = page.locator(`tr:has-text("cancel-e2e ${marker}")`)
  await expect(row).toHaveCount(1) // 0 条 = 找不到行（会静默把"没显示"读成"这行不存在"）；>1 = marker 不唯一
  return (await row.first().innerText()).replace(/\s+/g, ' ')
}

const CANCEL_WORDS = ['命令行取消', '管理页取消', '被新构建替换', '被新的构建替换', '取消发起方未记录', '已请求']

test.describe('取消发起方在页面上可见（canceledByKind / canceledBy）', () => {
  test('CLI 取消 → 两个面都说是命令行，且带得出 token 身份', async ({ page, stack }) => {
    const admin = await makeAdminClient(stack.managerUrl, stack.bootstrapKey)
    const project = await admin.createProject(`e2e-cancel-cli-${Date.now().toString(36)}`)
    const { jobId } = await submitBuild(stack.managerUrl, project, 'cli')
    await cancelViaCli(stack.managerUrl, project, jobId)

    // DB 事实（四路对照的第一路）：证明页面说的不是它自己编的
    const row = queryAll(stack.dbPath, 'SELECT status, canceled_by_kind, canceled_by FROM jobs WHERE id = ?', jobId)[0] as {
      status: string
      canceled_by_kind: string | null
      canceled_by: string | null
    }
    expect(row).toEqual({ status: 'canceled', canceled_by_kind: 'project-token', canceled_by: expect.any(String) })

    await login(page, stack)
    const detail = await detailHeaderText(page, stack, jobId)
    expect(detail).toContain('由命令行取消')
    // 身份这一维真能落到具体 token：id 一定显示，名字是 join 出来的加分项（join 断了这条会红，
    // 而不是安静地退化成只有 id——那正是"看起来有、其实没区分度"的形态）。
    expect(detail).toContain(row.canceled_by as string)
    expect(detail).toContain(`「${project.name}」`)

    const listed = await listRowText(page, stack, 'cli')
    expect(listed).toContain('命令行取消')
  })

  test('管理页取消 → 说清是管理页来的，但**不把常量 page 伪装成身份**', async ({ page, stack }) => {
    const admin = await makeAdminClient(stack.managerUrl, stack.bootstrapKey)
    const project = await admin.createProject(`e2e-cancel-admin-${Date.now().toString(36)}`)
    const { jobId } = await submitBuild(stack.managerUrl, project, 'admin')
    await cancelViaAdmin(stack.managerUrl, await adminCookie(stack.managerUrl, stack.bootstrapKey), jobId)

    const row = queryAll(stack.dbPath, 'SELECT canceled_by_kind, canceled_by FROM jobs WHERE id = ?', jobId)[0] as {
      canceled_by_kind: string | null
      canceled_by: string | null
    }
    // 先把事实钉在这：这一侧的身份值确实是个常量——所以页面**不该**把它当"谁"展示。
    expect(row.canceled_by_kind).toBe('admin-session')
    expect(row.canceled_by).toBe('page')

    await login(page, stack)
    const detail = await detailHeaderText(page, stack, jobId)
    expect(detail).toContain('由管理页取消')
    expect(detail).toContain('无法区分到具体的人')
    // 🔴 杀笨实现 C：把 'page' 当身份打出来。整词匹配，不用 includes('page')——
    // 页面别处可能本来就有 page 这几个字母（样式类名不会进 innerText，但措辞会变，别赌）。
    expect(/(^|[\s(「])page([\s).,」]|$)/.test(detail)).toBe(false)
    expect((await listRowText(page, stack, 'admin'))).toContain('管理页取消')
  })

  test('--replace 顶掉 → 说清是被新构建替换，并给出可点进去的那条新构建', async ({ page, stack }) => {
    const admin = await makeAdminClient(stack.managerUrl, stack.bootstrapKey)
    const project = await admin.createProject(`e2e-cancel-replace-${Date.now().toString(36)}`)
    const old = await submitBuild(stack.managerUrl, project, 'replaced')
    const next = await submitBuild(stack.managerUrl, project, 'replacer', { replaceJobId: old.jobId })

    const row = queryAll(stack.dbPath, 'SELECT status, canceled_by_kind, canceled_by FROM jobs WHERE id = ?', old.jobId)[0] as {
      status: string
      canceled_by_kind: string | null
      canceled_by: string | null
    }
    // replace 那条的 canceled_by 存的是**新 job id**（协议注释里明写的有意不对称），不是身份。
    expect(row).toEqual({ status: 'canceled', canceled_by_kind: 'replace', canceled_by: next.jobId })

    await login(page, stack)
    const detail = await detailHeaderText(page, stack, old.jobId)
    expect(detail).toContain('被新的构建替换')

    // 链接真的指向那条新构建，并且点得进去（"最有用的一半"是用户能跳过去看替换它的那次）。
    // 按**链接名**取（= 新 jobId）而不是 header 里第一个 <a>：后者会被将来别的链接挤掉而静默失效。
    const link = page.locator('header').first().getByRole('link', { name: next.jobId })
    await expect(link).toHaveCount(1)
    await expect(link).toHaveAttribute('href', `/jobs/${next.jobId}`)
    await link.click()
    await expect(page).toHaveURL(new RegExp(`/jobs/${next.jobId}$`))
    await expect(page.locator('header').first()).toContainText(next.jobId)

    expect(await listRowText(page, stack, 'replaced')).toContain(`被新构建替换 ${next.jobId}`)
  })

  test('字段上线前的历史 canceled 行 → 明说"未记录"，且两个面口径一致', async ({ page, stack }) => {
    const admin = await makeAdminClient(stack.managerUrl, stack.bootstrapKey)
    const project = await admin.createProject(`e2e-cancel-legacy-${Date.now().toString(36)}`)
    const { jobId } = await submitBuild(stack.managerUrl, project, 'legacy')
    await cancelViaCli(stack.managerUrl, project, jobId)
    // 唯一一处直写 DB：**"该字段上线前取消的"这个状态没有任何 API 能产生**（那正是它的定义）。
    // 做法是先真实取消、再把两列清回 NULL ⇒ 得到的形状与迁移 0019 之前的存量行逐字节相同
    // （生产实测这样的行有 16 条）。
    // ⚠️ 不复用 helpers/raw-signals 的 `openDb`：它是**只读**取证通道（`{readonly:true}`），
    //    为这一条用例去放宽它的语义会影响所有读它的人。这里自己开可写句柄，写完立刻 close。
    const db = new Database(stack.dbPath)
    db.prepare('UPDATE jobs SET canceled_by_kind = NULL, canceled_by = NULL WHERE id = ?').run(jobId)
    db.close()
    expect(queryAll(stack.dbPath, 'SELECT status, canceled_by_kind FROM jobs WHERE id = ?', jobId)[0]).toEqual({
      status: 'canceled',
      canceled_by_kind: null,
    })

    await login(page, stack)
    const detail = await detailHeaderText(page, stack, jobId)
    const listed = await listRowText(page, stack, 'legacy')
    // 🔴 杀"没数据就整格空白"这个笨实现——它正是本轮实现第一版自己犯的错：列表空白会被读成
    // "没人取消过"，而真实情况是"没记下来"。两者在页面上同形，只有这一条能分开。
    expect(detail).toContain('取消发起方未记录')
    expect(listed).toContain('取消发起方未记录')
  })

  test('🔴 反证：没被取消过的 job，两个面都不许出现任何取消字样', async ({ page, stack }) => {
    const admin = await makeAdminClient(stack.managerUrl, stack.bootstrapKey)
    const project = await admin.createProject(`e2e-cancel-none-${Date.now().toString(36)}`)
    const { jobId } = await submitBuild(stack.managerUrl, project, 'never') // 只提交，不取消 → waiting

    await login(page, stack)
    const detail = await detailHeaderText(page, stack, jobId)
    const listed = await listRowText(page, stack, 'never')
    // 这一条是整套用例里唯一能杀掉"逢 job 就印一行取消来源"的实现——那个实现能让上面四条
    // 全部通过，偏偏它会给每个成功的构建编造一句"有人取消过，只是没记下来"。
    expect(CANCEL_WORDS.filter((w) => detail.includes(w))).toEqual([])
    expect(CANCEL_WORDS.filter((w) => listed.includes(w))).toEqual([])
  })

  test('三种 kind 必须互不相同（同一条事实不能退化成一句『已取消』）', async ({ page, stack }) => {
    const admin = await makeAdminClient(stack.managerUrl, stack.bootstrapKey)
    const cliP = await admin.createProject(`e2e-kind-a-${Date.now().toString(36)}`)
    const adP = await admin.createProject(`e2e-kind-b-${Date.now().toString(36)}`)
    const rpP = await admin.createProject(`e2e-kind-c-${Date.now().toString(36)}`)
    const a = await submitBuild(stack.managerUrl, cliP, 'kind-a')
    const b = await submitBuild(stack.managerUrl, adP, 'kind-b')
    const c1 = await submitBuild(stack.managerUrl, rpP, 'kind-c1')
    await submitBuild(stack.managerUrl, rpP, 'kind-c2', { replaceJobId: c1.jobId })
    await cancelViaCli(stack.managerUrl, cliP, a.jobId)
    await cancelViaAdmin(stack.managerUrl, await adminCookie(stack.managerUrl, stack.bootstrapKey), b.jobId)

    await login(page, stack)
    const texts = [
      await listRowText(page, stack, 'kind-a'),
      await listRowText(page, stack, 'kind-b'),
      await listRowText(page, stack, 'kind-c1'),
    ]
    // 三行都含 canceled（都在），但取消来源两两不同——只断言"各自含自己的词"挡不住
    // "三行印同一句话"，必须先确认它们互不相同。
    expect(new Set(texts.map((t) => CANCEL_WORDS.filter((w) => t.includes(w)).join('|'))).size).toBe(3)
  })

  test('同一个事实在 API 与两个页面上说法一致（§㉞）', async ({ page, stack }) => {
    const admin = await makeAdminClient(stack.managerUrl, stack.bootstrapKey)
    const project = await admin.createProject(`e2e-cancel-parity-${Date.now().toString(36)}`)
    const { jobId } = await submitBuild(stack.managerUrl, project, 'parity')
    await cancelViaAdmin(stack.managerUrl, await adminCookie(stack.managerUrl, stack.bootstrapKey), jobId)

    // 第一路：API 自己怎么说（走的是页面同一个投影 jobRowToSummary / buildSnapshotJson，
    // 所以这里拿到的值与页面能看到的值是**同一份**，比较才有意义）。
    const detailApi = (await (await fetch(`${stack.managerUrl}/api/jobs/${jobId}`, { headers: { Cookie: await adminCookie(stack.managerUrl, stack.bootstrapKey) } })).json()) as {
      canceledByKind: string | null
      canceledBy: string | null
    }
    const listApi = (await (await fetch(`${stack.managerUrl}/api/jobs?pageSize=100`, { headers: { Cookie: await adminCookie(stack.managerUrl, stack.bootstrapKey) } })).json()) as {
      items: Array<{ jobId: string; canceledByKind: string | null }>
    }
    const listed = listApi.items.find((i) => i.jobId === jobId)
    expect(detailApi.canceledByKind).toBe('admin-session')
    // 列表投影**也**带得出这个值——少一列的话页面结构上就没法显示，而它不会报错（§㉞）。
    expect(listed?.canceledByKind).toBe('admin-session')

    await login(page, stack)
    const detailText = await detailHeaderText(page, stack, jobId)
    const listText = await listRowText(page, stack, 'parity')
    // API 有值 ⇒ 两个面都必须真的说了点什么（空白是最危险的失效：它和"没有来源"同形）。
    expect(detailText).toContain('由管理页取消')
    expect(listText).toContain('管理页取消')
  })
})
