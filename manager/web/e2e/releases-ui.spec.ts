// manager/web/e2e/releases-ui.spec.ts —— CLI 发布页与全站提醒的**前端契约**用例（docs/design/24 §六.4/§五.2）
//
// 【为什么用 stub 而不是打真实后端】这里要验的是"页面拿到某种后端答复时，摆出来的话对不对"，
// 而不是后端本身。用 `page.route` 注入响应有三个好处，都是真实需要：
//   ① 能造出**真后端此刻造不出来**的状态（一次 API 调用就摆出"staged 等着人发布"，
//      不需要真跑一遍 CI 上传两个平台的二进制）；
//   ② 能造出**必须被区分的三种失败**（404 未部署 / 503 未配置 / 200 空列表）——
//      真后端只在其中一种下会给出对应答复，另两种要动生产配置；
//   ③ 后端（Domain A）还在改，前端契约不该被他的进度挡住，也不该在他短暂变红时连累本文件。
// 后端侧的行为由 manager/src/__tests__ 那批用例覆盖，不在这儿重复主张。
//
// 🔴 每条用例都带"另一头"的断言（§㊸）：提醒条既验"该出现时出现"，也验"只读账号下不出现"；
// 矛盾核对既验"矛盾时报"，也验"数据正常时不报"。

import type { Page } from '@playwright/test'
import { test, expect } from './fixtures/stack'
import { loginButton } from './helpers/login'
import { expectApplicationShell } from './helpers/assertions'

/** 登录进管理页（admin bootstrap key）。 */
async function login(page: Page, stack: { baseURL: string; bootstrapKey: string }): Promise<void> {
  await page.goto(stack.baseURL + '/login')
  await page.getByLabel('token').fill(stack.bootstrapKey)
  await loginButton(page).click()
  await expectApplicationShell(page)
}

interface Asset {
  platform: string
  sha256: string
  sizeBytes: number
}
interface ReleaseRecord {
  version: string
  state: string
  origin: string
  commitSha: string | null
  pipelineId: string | null
  createdAt: number
  publishedAt: number | null
  activatedBy: string | null
  assets: Asset[]
}

const BOTH_PLATFORMS: Asset[] = [
  { platform: 'macos-arm64', sha256: 'a'.repeat(64), sizeBytes: 12345678 },
  { platform: 'linux-x86_64', sha256: 'b'.repeat(64), sizeBytes: 23456789 },
]

/** 2026-09-12 起的第三个平台。**只在 KNOWN 里，不进 REQUIRED**——R8 就是钉这个的。 */
const AARCH64_ASSET: Asset = { platform: 'linux-aarch64', sha256: 'c'.repeat(64), sizeBytes: 34567890 }
const THREE_PLATFORMS: Asset[] = [...BOTH_PLATFORMS, AARCH64_ASSET]

function release(version: string, state: string, over: Partial<ReleaseRecord> = {}): ReleaseRecord {
  return {
    version,
    state,
    origin: 'ci',
    commitSha: 'deadbeef',
    pipelineId: '1001',
    createdAt: 1_788_000_000_000,
    publishedAt: state === 'published' ? 1_788_000_100_000 : null,
    activatedBy: state === 'published' ? 'alice' : null,
    assets: BOTH_PLATFORMS,
    ...over,
  }
}

/** 注入一份 GET /api/client-releases 答复；返回一个 unstub 函数（用例末尾调它清掉路由）。 */
async function stubReleases(page: Page, body: unknown) {
  await page.route('**/api/client-releases', (route) =>
    route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify(body) }),
  )
  return async () => {
    await page.unroute('**/api/client-releases')
    for (const verb of ['activate', 'yank', 'restore']) await page.unroute(`**/api/client-releases/*/${verb}`)
  }
}

/** 拦一个动作端点，把请求体记下来（用于验 CAS 字段到底传没传、传的是什么），并回一条成功记录。 */
async function spyAction(page: Page, verb: 'activate' | 'yank' | 'restore', respondWith: ReleaseRecord) {
  const posts: (string | null)[] = []
  await page.route(`**/api/client-releases/*/${verb}`, (route) => {
    posts.push(route.request().postData())
    void route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify(respondWith) })
  })
  return posts
}

test.describe('R 表：CLI 发布闸门的前端契约', () => {
  test('R1 有 staged 未发布 → 提醒出现在**别的页面**上（不是要人记得去翻的角落）', async ({ page, stack }) => {
    await login(page, stack)
    const published = release('0.9.9', 'published')
    const staged = release('0.9.10', 'staged')
    const unstub = await stubReleases(page, { items: [published, staged], latest: published, stagedCount: 1, seedImported: false })

    // 先在 Jobs 页看横幅——§六.4 的原始要求就是"不能靠人记性"，只在 /releases 里显示不合格。
    await page.goto(stack.baseURL + '/jobs')
    const banner = page.getByRole('status').filter({ hasText: '已 staged、还没人发布' })
    await expect(banner).toBeVisible()
    await expect(banner).toContainText('1 个')
    await expect(banner).toContainText('当前 latest 仍是 0.9.9')
    await expect(banner.getByRole('link', { name: /去发布页/ })).toBeVisible()

    // 点进去：待发布区把那条列出来并给按钮
    await banner.getByRole('link', { name: /去发布页/ }).click()
    await expect(page.getByRole('heading', { name: '发布' })).toBeVisible()
    await expect(page.getByText('1 个版本已 staged、等人发布')).toBeVisible()
    await expect(page.getByRole('button', { name: /发布（activate）/ }).first()).toBeVisible()
    await expect(page.getByText('0.9.10').first()).toBeVisible()
    await unstub()
  })

  test('R2 activate 带上我此刻看到的 latest 做 CAS；yank 刻意不带（两种转换的语义不同）', async ({ page, stack }) => {
    await login(page, stack)
    const published = release('0.9.9', 'published')
    const staged = release('0.9.10', 'staged')
    const yanked = release('0.9.8', 'yanked')
    const unstub = await stubReleases(page, { items: [yanked, published, staged], latest: published, stagedCount: 1, seedImported: false })
    const activatePosts = await spyAction(page, 'activate', staged)
    const yankPosts = await spyAction(page, 'yank', published)

    await page.goto(stack.baseURL + '/releases')
    await page.getByRole('button', { name: /发布（activate）/ }).first().click()
    const dialog = page.getByRole('alertdialog')
    // 确认框里要看得见"影响面"和"当前 latest 是哪条"——这是人做决定的那一刻该拿到的信息。
    await expect(dialog).toContainText('所有开发机下一次')
    await expect(dialog).toContainText('0.9.9')
    await dialog.getByRole('button', { name: '发布' }).click()
    await expect.poll(() => activatePosts.length).toBe(1)

    await page.getByRole('button', { name: /下线（yank）/ }).first().click()
    await page.getByRole('alertdialog').getByRole('button', { name: '下线' }).click()
    await expect.poll(() => yankPosts.length).toBe(1)

    // 原始事实 + 判据：activate 必须带 CAS 字段；yank 必须**不**带（服务端刻意不收，
    // 多传一个被剥掉的字段会让读代码的人误以为下线也有乐观锁）。
    const activateBody = JSON.parse(String(activatePosts[0])) as Record<string, unknown>
    const yankBody = yankPosts[0] === null ? null : (JSON.parse(yankPosts[0]) as Record<string, unknown>)
    expect(activateBody).toEqual({ expectedCurrentVersion: '0.9.9' })
    expect(yankBody === null || !('expectedCurrentVersion' in yankBody)).toBe(true)
    await unstub()
  })

  test('R3 三种"没有内容"在 UI 上互相可区分（404 未部署 / 503 未配置 / 真的为空）', async ({ page, stack }) => {
    await login(page, stack)

    // ① 404：这台 manager 还没有这个功能
    await page.route('**/api/client-releases', (route) =>
      route.fulfill({ status: 404, contentType: 'application/json', body: JSON.stringify({ error: 'no route', code: 'NOT_FOUND' }) }),
    )
    await page.goto(stack.baseURL + '/releases')
    await expect(page.getByText('读不到 release store')).toBeVisible()
    await expect(page.getByText(/NOT_FOUND/)).toBeVisible()
    await expect(page.getByText(/还没有 CLI 分发端点/)).toBeVisible()
    // 不允许退化成"从未发布过任何版本"那句
    await expect(page.getByText(/还没有任何 published 版本/)).toHaveCount(0)
    await page.unroute('**/api/client-releases')

    // ② 503：功能在，但没配存储
    await page.route('**/api/client-releases', (route) =>
      route.fulfill({ status: 503, contentType: 'application/json', body: JSON.stringify({ error: 'release store 未配置', code: 'CLIENT_RELEASE_STORAGE_UNCONFIGURED' }) }),
    )
    await page.reload()
    await expect(page.getByText(/FORGE_CLIENT_RELEASES_DIR/)).toBeVisible()
    await expect(page.getByText(/还没有任何 published 版本/)).toHaveCount(0)
    await page.unroute('**/api/client-releases')

    // ③ 200 且确实为空：这时候才允许说"从未发布过"
    const unstub = await stubReleases(page, { items: [], latest: null, stagedCount: 0, seedImported: false })
    await page.reload()
    await expect(page.getByText('还没有任何 release')).toBeVisible()
    await expect(page.getByText('读不到 release store')).toHaveCount(0)
    await unstub()
  })

  test('R4 服务端自己给的三个值互相矛盾时，页面报出来而不是挑一个圆过去', async ({ page, stack }) => {
    await login(page, stack)
    // latest 指向一条不在列表里的版本、stagedCount 说 3 但列表里一条都没有
    const unstub = await stubReleases(page, {
      items: [],
      latest: release('0.9.9', 'published'),
      stagedCount: 3,
      seedImported: false,
    })
    await page.goto(stack.baseURL + '/releases')
    const note = page.getByText(/release store 自身的返回互相矛盾/)
    await expect(note).toBeVisible()
    await expect(page.getByText(/stagedCount=3/)).toBeVisible()
    await expect(page.getByText(/不在 items 列表里/)).toBeVisible()
    await unstub()
  })

  test('R5 数据自洽时**不**报矛盾（反向哨兵：一条永远报警的核对同样没用）', async ({ page, stack }) => {
    await login(page, stack)
    const published = release('0.9.9', 'published')
    const unstub = await stubReleases(page, { items: [published], latest: published, stagedCount: 0, seedImported: true })
    await page.goto(stack.baseURL + '/releases')
    await expect(page.getByText(/互相矛盾/)).toHaveCount(0)
    await expect(page.getByText('没有待发布的版本')).toBeVisible()
    // seedImported 的措辞不能暗示"当前 latest 是种子"（§5.3 明确这是两件事）
    await expect(page.getByText(/不代表当前 latest 是种子/)).toBeVisible()
    await unstub()
  })

  test('R6 平台不齐的 staged：标出来、按钮禁用，不从列表里悄悄消失', async ({ page, stack }) => {
    await login(page, stack)
    const broken = release('0.9.11', 'staged', { assets: [BOTH_PLATFORMS[0]] })
    const unstub = await stubReleases(page, { items: [broken], latest: null, stagedCount: 1, seedImported: false })
    await page.goto(stack.baseURL + '/releases')
    await expect(page.getByText('平台不齐').first()).toBeVisible()
    await expect(page.getByRole('button', { name: /发布（activate）/ }).first()).toBeDisabled()
    // 行还在（消失 = 把一次后端故障显示成"一切正常"）
    await expect(page.getByText('0.9.11').first()).toBeVisible()
    await unstub()
  })

  test('R7 只读会话：看得到状态，一个按钮都没有；横幅也不给只读看', async ({ page, stack }) => {
    await login(page, stack)
    await page.route('**/api/session', (route) =>
      route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify({ kind: 'page', name: '只读同事', role: 'readonly' }) }),
    )
    const published = release('0.9.9', 'published')
    const staged = release('0.9.10', 'staged')
    const unstub = await stubReleases(page, { items: [published, staged], latest: published, stagedCount: 1, seedImported: false })
    await page.goto(stack.baseURL + '/releases')
    await expect(page.getByText('1 个版本已 staged、等人发布')).toBeVisible()
    await expect(page.getByRole('button', { name: /发布（activate）/ })).toHaveCount(0)
    await expect(page.getByRole('button', { name: /下线（yank）/ })).toHaveCount(0)
    await expect(page.getByText('需 admin 才能发布')).toBeVisible()

    // 横幅按 isAdmin 门控（也顺带说明它没为看不见的东西去打 API）
    await page.goto(stack.baseURL + '/jobs')
    await expect(page.getByRole('status').filter({ hasText: '已 staged、还没人发布' })).toHaveCount(0)
    await unstub()
    await page.unroute('**/api/session')
  })

  // 🔴 R8 与 R6 是**一对**，一起才说明平台那两套集合真的分开了：
  //   R6：缺**必需**平台 ⇒ 标出来 + 按钮禁用
  //   R8：多出**非必需**平台（aarch64）⇒ 照常可发布、且三个平台的链接都列得出来
  // 只留 R6 时，"把 REQUIRED 写成 KNOWN 的别名"这个错误实现照样绿（§㊸）。
  test('R8 linux-aarch64：两平台历史版本照常可发布；三平台版本也照常可发布且三个平台都列出来', async ({ page, stack }) => {
    await login(page, stack)
    const staged3 = release('0.15.0', 'staged', { assets: THREE_PLATFORMS })
    // 历史形态（v0.14.x 及以前）：只有两个平台，**不能**因为它缺 aarch64 就被拦
    const staged2 = release('0.9.10', 'staged')
    const unstub = await stubReleases(page, { items: [staged3, staged2], latest: null, stagedCount: 2, seedImported: false })
    await page.goto(stack.baseURL + '/releases')

    // 两个都不该被标"平台不齐"，也不该存在任何一个被禁用的发布按钮
    // （staged 会在"待发布"卡片区和版本表里各出现一次，所以数个数没有意义，判据反过来写：
    //   不存在 disabled 的 activate 按钮 = "这两条都被判成可发布"）
    await expect(page.getByText('平台不齐')).toHaveCount(0)
    await expect(page.getByRole('button', { name: /发布（activate）/, disabled: true })).toHaveCount(0)
    await expect(page.getByText('0.9.10').first()).toBeVisible()
    await expect(page.getByText('0.15.0').first()).toBeVisible()

    // 第三个平台确实摆在页面上（KNOWN 那一半：页面遍历 assets，不是遍历一份写死的名单）
    await expect(page.getByText('linux-aarch64').first()).toBeVisible()
    await expect(page.getByText('macos-arm64').first()).toBeVisible()

    // 对照：同一次渲染里，缺 linux-x86_64 的那条仍然要标出来（证明上面"没有平台不齐"
    // 不是因为这条判定整个失效了）
    await unstub()
    const broken = release('0.15.1', 'staged', { assets: [BOTH_PLATFORMS[0]!, AARCH64_ASSET] })
    const unstub2 = await stubReleases(page, { items: [broken], latest: null, stagedCount: 1, seedImported: false })
    await page.goto(stack.baseURL + '/releases')
    await expect(page.getByText('平台不齐').first()).toBeVisible()
    await unstub2()
  })

  // 编号说明：本用例在 560c2613 里原本也叫 R8，而 main 上已有上面那条 aarch64 的 R8
  // （写 560c2613 时 main 还没有它）——合并时撞号，改名为 R9。两条都在，互不覆盖。
  test('R9 合并页标签：默认版本、凭据标签可直达，刷新与返回可恢复', async ({ page, stack }) => {
    await login(page, stack)
    const published = release('0.10.0', 'published')
    const unstub = await stubReleases(page, { items: [published], latest: published, stagedCount: 0, seedImported: false })
    await page.route('**/api/release-tokens', (route) =>
      route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify({ items: [] }) }),
    )

    await page.goto(stack.baseURL + '/releases')
    await expect(page.getByRole('tab', { name: '版本' })).toHaveAttribute('aria-selected', 'true')
    await expect(page.getByText('全部版本（1）')).toBeVisible()

    await page.getByRole('tab', { name: 'CI 凭据' }).click()
    await expect(page).toHaveURL(/\/releases\?tab=tokens$/)
    await expect(page.getByText('还没有发布凭据')).toBeVisible()
    await page.goBack()
    await expect(page).toHaveURL(/\/releases$/)
    await expect(page.getByText('全部版本（1）')).toBeVisible()

    await page.goto(stack.baseURL + '/releases?tab=tokens')
    await expect(page.getByRole('tab', { name: 'CI 凭据' })).toHaveAttribute('aria-selected', 'true')
    await expect(page.getByText('还没有发布凭据')).toBeVisible()
    await page.unroute('**/api/release-tokens')
    await unstub()
  })
})
