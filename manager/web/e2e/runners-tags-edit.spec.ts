// manager/web/e2e/runners-tags-edit.spec.ts
//
// 【这个文件从哪来】docs/design/39 阶段 1 T1-11：原 `runners-tags-takeover.spec.ts` 整体
// 删除——它测的「接管 / 交还」那套机制整套没了（`reportedTags` / `tagsManagedByManager` /
// `tagsManagedAt` 三列随 0035 迁移删除，`releaseTagsToRunner` 从协议里删除）。
// 但 T1-11 有一条硬要求：**删之前逐条读，把顺带覆盖了"tags 编辑"这个保留能力的用例迁出来，
// 不要连坐删掉**（§㊱）。逐条对照表见文件末尾「旧文件逐条去向」。
//
// 【迁过来的两条断言：都跟"接管"无关，改造后仍然成立】
// ① 保存后 effective tags 逐字等于输入的值——不是"保存成功"，是值本身对。
// ② 改的确实是选中的那台 runner，另一台 runner 的 tags 一个字都没变——这是
//    mis-targeting（PATCH 打到了错误的 :id 上）唯一能被抓到的地方：后端对"这次改的是
//    哪台"照单全收、不会报错，只有横向比对"没被点的那台变没变"才看得出来（§㊷：判据
//    反过来写，不是"我要的都在吗"，是"除了我有意改的，还有别的不一样吗"）。
//
// 【没迁过来的那条：接管审计字段跟着变】原 ③ 断言 `tagsManagedByManager === true` /
// `tagsManagedAt !== null`——两个列都已删除，断言没有对象了，跟着机制一起删。
//
// 🔴 【夹具与旧文件的关键差异：注册不再写 tags —— 照抄旧文件这条用例会直接红】
// 阶段 1 之后 `POST /v1/runners/register` 的 `tags` 字段**收下但不落库**
// （docs/design/39 §8.2 T1-6，`manager/src/routes/runners.ts`：保留字段只为旧 runner
// 二进制不被 zod 400 掉）。所以不能像旧文件那样拿注册请求种初值——注册完 `tags` 是 `[]`，
// 上面断言 ① 的基线与 ② 的 bystander 初值都会是空的。
// ⇒ 本文件改成**注册后用 `PATCH /api/runners/:id` 设初值**，走的是阶段 1 之后 tags 的
// 唯一写入路径。这条差异是"改造改了夹具的前提、而夹具在另一个文件里"的典型形态，
// 所以专门写在文件头而不是藏在辅助函数里。
//
// 【这条 E2E 为什么不能用单测替代】管理页保存 tags 是后端【无法】替它兜底的一条路径：
// PATCH 时管理员输入的值本身对后端就是一次合法请求，后端分不清"管理员就是要设成这个值"
// 和"UI 把值发错了 / 把值发给了错的 runner"——只有端到端验证才能同时证明"写对了值"和
// "写对了 runner"。至于"设成空数组不需要确认"那条守卫，后端有独立实现与独立测试
// （`EMPTY_TAGS_REQUIRES_CONFIRMATION`，见 `src/__tests__/api-main-path.test.ts`），
// 本文件只覆盖非空值场景，专注 mis-targeting 这一类后端结构性看不见的错误。

import type { Page } from '@playwright/test'
import { expect, test } from './fixtures/stack'
import { adminCookie, apiReq, assertOk } from './fixtures/jobs'
import { loginButton } from './helpers/login'
import { expectApplicationShell } from './helpers/assertions'

async function login(page: Page, stack: { baseURL: string; bootstrapKey: string }): Promise<void> {
  await page.goto(stack.baseURL + '/login')
  await page.getByLabel('token').fill(stack.bootstrapKey)
  await loginButton(page).click()
  await expectApplicationShell(page)
}

/** 注册一台 runner。⚠️ **刻意不带 `tags`**：阶段 1 之后注册请求里的 tags 会被忽略，
 *  初值必须走 PATCH（见文件头那条差异）。 */
async function registerRunner(base: string, bootstrapKey: string, name: string): Promise<string> {
  const r = await apiReq(base, 'POST', '/v1/runners/register', {
    token: bootstrapKey,
    body: { name, hostname: name, httpUrl: 'http://127.0.0.1:1', labels: [], maxConcurrent: 1, workspaceRoot: '/srv/forge' },
  })
  assertOk(r, `注册 runner ${name}`)
  return r.json!.runnerId as string
}

/** 用阶段 1 之后 tags 的**唯一写入路径**（PATCH /api/runners/:id，admin 会话）设初值。 */
async function setTags(base: string, cookie: string, runnerId: string, tags: string[]): Promise<void> {
  const r = await apiReq(base, 'PATCH', `/api/runners/${runnerId}`, { cookie, body: { tags } })
  assertOk(r, `PATCH runner ${runnerId} 的 tags 为 ${JSON.stringify(tags)}`)
}

interface ApiRunnerRow {
  id: string
  tags: string[]
}

async function fetchRunners(base: string, cookie: string): Promise<ApiRunnerRow[]> {
  const res = await apiReq(base, 'GET', '/api/runners', { cookie })
  assertOk(res, '查询 /api/runners')
  return (res.json as { items: ApiRunnerRow[] }).items
}

test('管理页编辑保存 tags：写对了值、写对了 runner——两者缺一不可', async ({ page, stack }) => {
  const target = await registerRunner(stack.managerUrl, stack.bootstrapKey, 'e2e-tags-target')
  const bystander = await registerRunner(stack.managerUrl, stack.bootstrapKey, 'e2e-tags-bystander')

  // 初值必须走 PATCH（注册不落 tags）——两台的初值都非空，② 才有判别力：如果 bystander
  // 也是 `[]`，"它没变"这条断言在"PATCH 打错了 id、把两台的都改了"这种情况下**照样通过**。
  const cookie = await adminCookie(stack.managerUrl, stack.bootstrapKey)
  await setTags(stack.managerUrl, cookie, target, ['old-tag'])
  await setTags(stack.managerUrl, cookie, bystander, ['keep-me-1', 'keep-me-2'])

  await login(page, stack)
  await stack.goto(page, '/runners')

  const targetCard = page.locator('article').filter({ hasText: 'e2e-tags-target' })
  await expect(targetCard.getByText('old-tag')).toBeVisible()

  await targetCard.getByRole('button', { name: '编辑' }).click()
  await targetCard.getByPlaceholder(/逗号分隔/).fill('new-tag-a, new-tag-b')
  // `exact: true`：设空那一支的确认弹窗里也有一个名叫「保存」的按钮（两分支互斥、同时只
  // 渲染一个），这里锁死到非空那一支的按钮，避免以后两分支同时存在时选错。见下方注释。
  await targetCard.getByRole('button', { name: '保存', exact: true }).click()

  // UI 侧：新值真的渲染出来了，不是"点了保存按钮就算数"。
  await expect(targetCard.getByText('new-tag-a')).toBeVisible()
  await expect(targetCard.getByText('new-tag-b')).toBeVisible()

  // API 侧才是两条断言的权威判据——UI 断言只能证明"页面显示了什么"，证明不了"库里写的
  // 是什么"，也证明不了"另一台没被波及"（另一台的卡片在这次操作里压根没有渲染变化可看）。
  const rows = await fetchRunners(stack.managerUrl, cookie)
  const targetRow = rows.find((r) => r.id === target)
  const bystanderRow = rows.find((r) => r.id === bystander)
  if (!targetRow) throw new Error(`注册过的 target runner（${target}）在 /api/runners 里查不到`)
  if (!bystanderRow) throw new Error(`注册过的 bystander runner（${bystander}）在 /api/runners 里查不到`)

  // ① 保存的值逐字等于输入的值。
  expect(targetRow.tags).toEqual(['new-tag-a', 'new-tag-b'])

  // ② 另一台 runner 一个字都没变——真的去查，不是假设它没变。
  expect(bystanderRow.tags).toEqual(['keep-me-1', 'keep-me-2'])
})

// ─────────────────────────────────────────────────────────────────────────────
// 旧文件逐条去向（`runners-tags-takeover.spec.ts`，99 行 / 1 个 test()）
//
// 🔴 先纠正一个读错过的数：doc §5.3 表格里这个文件那栏的 **8 是 grep 命中数**
// （reportedTags|tagsManagedByManager|tagsManagedAt|releaseTagsToRunner|reported_tags|
// tags_managed 六个模式在该文件里的命中条数），**不是 8 个用例**——该文件只有 1 个 `test()`。
// 逐条判据落到"断言/行为"这一层：
//
//   迁到本文件（4 条，与接管机制无关）
//     · 点「编辑」→ 填「逗号分隔」输入框 → 点保存按钮   ← 「tags 编辑」的端到端入口
//     · UI：新值渲染可见
//     · 断言①：保存后 effective tags 逐字等于输入值
//     · 断言②：另一台 runner 的 tags 一个字都没变（mis-targeting 的唯一防线）
//
//   随机制删除（7 条）
//     · 「已由 manager 接管」角标可见          ← 角标随 T1-9 删除
//     · 断言③ tagsManagedByManager === true    ← 列已删
//     · 断言③ tagsManagedAt !== null           ← 列已删
//     · 断言② tagsManagedByManager === false   ← 列已删（② 里真正承重的是 tags 那条）
//     · 断言② tagsManagedAt === null           ← 列已删
//     · `ApiRunnerRow` 接口的 reportedTags 字段 ← 收窄成 id + tags
//     · 文件头那整段"为什么需要接管"的说明      ← 前提没了
//
// ⚠️ 这个文件本身已经**没有**「接管」语义了：不再有角标、不再有交还、不再有双值展示。
// 名字叫 `runners-tags-edit` 而不是沿用 `takeover`，就是为了让"这个文件在测什么"与
// "系统里还有什么"一致——留 `takeover` 会让下一个人以为那套机制还在（§㊹ 同族：
// 一个不响的错名会长期存活）。如果将来有人往里加回"接管"相关的东西，说明阶段 1 被回退了，
// 那时应当先去看 docs/design/39，而不是直接加断言。
// ─────────────────────────────────────────────────────────────────────────────
