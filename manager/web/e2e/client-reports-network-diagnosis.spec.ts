// manager/web/e2e/client-reports-network-diagnosis.spec.ts —— T5：报告里那条连通性自诊断的
// 五态在**真实浏览器 + 真实 manager** 下的展示（2026-09-14）
//
// 【为什么必须有这条，而不是只靠 vitest + 人工看一眼】
// `lib/network-diagnosis.ts` 的分类逻辑与 `lib/network-diagnosis.test.ts`（7 条）都是纯函数
// 断言：它们证明"给对文本能分对类"，**证明不了"页面上真的长成该有的样子"**——
// `NetworkDiagnosisLine` 是 `.tsx`，本仓库 web 单测不覆盖 `.tsx`（无 jsdom + Testing Library）。
// 这一段接缝正是 §115 说的那种位置：两层各自都测过，串起来的那一句没人测。
//
// 【五态与它们的失效形态】分类依据是客户端 `render_diagnosis` 产出的三个固定前缀
// （见 `lib/network-diagnosis.ts` 文件头「耦合点」）。五态里最容易做错、也最难在真实环境里
// 被发现的**不是**那三种有文本的，而是 `absent`：
//   - 生产上大多数历史报告都是**更早版本的 CLI** 打的，包里根本没有这个字段；
//   - 把它显示成"暂无诊断"会被读成"诊断跑了但没结论"，而那两件事的下一步动作完全不同
//     （一个去查连通性，一个什么都不用做）——正是 §㉞「说了但说错了」那一类。
// ⇒ 所以本文件对 `absent` 除了正向断言那句话以外，还断言**四种诊断文本一个都不出现**。
//
// 【测试数据怎么造，以及它凭什么可信】
// 报告包不是随便一段 gzip：manager 的 `report-store.ts::extractMetaJson` 会把它当 **tar** 流式
// 解析、找 `meta.json` 条目。构造在 [`helpers/report-bundle.ts`](./helpers/report-bundle.ts)
// （条目名与顺序照 `crates/forge-client/src/report/bundle.rs::build_gzip` 里的
// `append_file(builder, "meta.json", …)`：`client.log` 在前、`meta.json` 在后、条目名就是根级
// `meta.json`）。
// ⚠️ **本文件不再自带一份副本**——这份布局知识本来长在这里，developer 抽成 helper 后
// 这里改成 import（§67：同一个动作有 N 个调用点，先让它们形态一致；helper 自己的文件头也
// 写着"别复制第三份"）。
// ⚠️ 引用**符号名不引用行号**——这份文件的行号在本次改动期间就漂过几十行（§111：引用别的文件
// 的位置，要么带基准 commit，要么写性质）。
//
// 🔴 **这份数据不是"照着我以为的格式编的"，它自带证明**：每个用例都把包走**真实
// `POST /v1/reports`** 上传，然后断言 manager 解出来的 `networkDiagnosis` 等于喂进去的字符串。
// 手写的 tar 只要偏移量错一处，`extractMetaJson` 就解不出 → API 断言当场变红。
// **格式错了用例会响，而不是"测了个寂寞仍然全绿"。**
//
// ⚠️ 本文件**不**依赖真实 `forge report` 产出的包：T4（把诊断结论写进包）在本次改动里，
// 而真跑 CLI 需要先构建 client。等正式验收时另有一条独立的端到端用例覆盖那条路径
// （`forge report` → 真包 → 上传 → 页面），本条只钉"包已经在服务器上之后"这一段。

import type { Locator, Page } from '@playwright/test'
import { test, expect, type Stack } from './fixtures/stack'
import { makeAdminClient, type ManagerClient } from './fixtures/manager'
import { submitBuild, apiReq, adminCookie } from './fixtures/jobs'
import { loginButton } from './helpers/login'
import { makeReportBundle } from './helpers/report-bundle'

// ── 客户端真正会产出的文本（逐字抄自 forge-client，不是自己编的措辞）──
//
// 这三段是**真假的分界线**：前缀正是 `lib/network-diagnosis.ts` 用来分类的东西，改一个字
// （比如把全角冒号改成半角）分类就会掉进 `unrecognized`——那正是我们想要的失效形态
// （显示得难看，而不是被吞掉），所以这里逐字对齐，让"客户端改措辞"这件事只能在
// **这条用例变红**的时候被发现。
//
// 🔴 **这些串必须与客户端源码逐字一致，而"看起来一致"不算数**：本文件第一版把
// `AllReachable` 的文案多写了"公网"两个字（"relay 列表与公网对照目标…"，客户端写的是
// "与对照目标…"），**六条用例照样全绿**——喂进去与断言的是同一个串，自洽但失真。
// 检出它的不是用例，是把 Rust 源与本文件做程序化逐字比对。
// ⇒ **改这里的任何一段之前，先重跑一次那个比对**（提取 Rust 字面量时注意续行 `\` 会吃掉
// 后一行的前导空白）。用例全绿不代表这些串是真的。

/** `forge_proto::network_diag::format_diagnosis_message` 的 `Diagnosis::AllReachable` 分支文案
 * （本机网络健康时最可能的一档）。
 *
 * 🔴 **这段文本是照当前源码逐字核出来的，不是凭印象写的**：我第一版写的是"relay 列表与**公网**
 * 对照目标…"，多了两个字，而**六条用例全绿**——因为用例喂进去和断言的是同一个串，自洽但失真。
 * 是拿 Rust 源与本文逐字比对才发现的（做法见文件头「这些串必须与客户端源码逐字一致」那段）。
 * ⇒ 改动这里之前先重跑那次比对。 */
const TEXT_CONCLUSION = 'LNP 自诊断：relay 列表与对照目标启动时 TCP 探测全部可达。'

/** `network::diagnostics::render_diagnosis` 的 `Ok(None)` 分支文案（非 macOS 客户端）。 */
const TEXT_UNSUPPORTED =
  '本平台不支持这项诊断：macOS 本地网络隐私策略（LNP）是 macOS 专有机制，本机没有它的适用对象——这是「没有可观测的数据」，不是「探测过了、结论是没问题」。'

/**
 * `render_diagnosis` 的 `Err(..)` 分支文案：
 * `format!("连通性自诊断未能完成：{err:#}（这不构成任何连通性结论）")`。
 * 中间那段 error 是**这条用例构造的**（真实取值取决于失败原因），前后两截才是客户端的固定文本。
 */
const TEXT_FAILED =
  '连通性自诊断未能完成：获取 network parameters 失败: 连接 manager 超时（这不构成任何连通性结论）'

/** 不认识的文本：模拟"将来某个新版本客户端换了措辞"。 */
const TEXT_UNRECOGNIZED = '（未来版本）本机到 relay 的连通性结论，措辞已经被换掉了'

/** `absent` 由页面自己写一句本地化的话说出，文本来自 `client-reports-section.tsx`（zh-CN）。
 *
 * ⚠️ 2026-09-14 由 developer 更新过一次：原话是"这份包是更早版本的 CLI 打的…"，但那**断言了
 * 一个不成立的因果**——后端 NULL 有 7 种成因，"旧版本没这个字段"只是最常见的一种，另一种
 * （日志很大、解压后超过 512 MiB 扫描预算）真实可达。Reviewer 把它记成 major 后，页面文案改成
 * 不断言成因的版本，这个常量随之更新。 */
const TEXT_ABSENT_UI = '这份报告里没有可展示的连通性自诊断记录'

/** 三种基调对应的 CSS 类（`NetworkDiagnosisLine` 里的三元）：证明"基调不同"不只是文案不同。 */
const CLASS_WARN = /text-amber-700/ // failed
const CLASS_INFO = /text-zinc-600/ // conclusion / unrecognized
const CLASS_MUTED = /text-zinc-400/ // unsupported

// ── 报告包构造 ────────────────────────────────────────────────────────────────
// 走 `helpers/report-bundle.ts::makeReportBundle`（见文件头「测试数据怎么造」）。
// 这里**刻意不内联第二份实现**：同一份 tar 布局知识若有两处副本，改动只落一处时两边
// 各自都"看起来正常"，而其中一份会安静地不合法——那正是 §67 要防的形状。

// ── 用例骨架 ──────────────────────────────────────────────────────────────────

interface Seeded {
  admin: ManagerClient
  cookie: string
  jobId: string
}

/** 登 admin → 建 project → 提交一个 job → 往这个 job 上挂若干份报告。 */
async function seedJobWithReports(stack: Stack, diagnoses: Array<string | null>): Promise<Seeded> {
  const admin = await makeAdminClient(stack.managerUrl, stack.bootstrapKey)
  const project = await admin.createProject(`e2e-t5-${stack.testRunId}-${Math.random().toString(36).slice(2, 8)}`)
  const { jobId } = await submitBuild(stack.managerUrl, project, `t5-${Math.random().toString(36).slice(2, 8)}`)

  for (const diagnosis of diagnoses) {
    await admin.uploadReport(project.token, makeReportBundle(diagnosis), {
      hostname: 'qa-lnp-host',
      jobId,
    })
  }
  // 原始 cookie：`/api/*` 只吃 cookie 不吃 Bearer（见 `fixtures/jobs.ts::adminCookie`），
  // 后面要拿它去断言 API 侧真的存了那个字符串——**不只信页面上渲染出来的东西**。
  return { admin, cookie: await adminCookie(stack.managerUrl, stack.bootstrapKey), jobId }
}

/** 这个 job 的报告行里，`networkDiagnosis` 解出来应当是什么（按 reportId 排序，与上传顺序一致）。 */
async function apiDiagnoses(stack: Stack, cookie: string, jobId: string): Promise<Array<string | null>> {
  const res = await apiReq(stack.managerUrl, 'GET', `/api/reports?jobId=${encodeURIComponent(jobId)}`, { cookie })
  if (res.status !== 200) throw new Error(`GET /api/reports 失败: HTTP ${res.status} ${res.text}`)
  const items = (res.json!.items ?? []) as Array<{ reportId: string; networkDiagnosis?: string | null }>
  return items.map((i) => i.networkDiagnosis ?? null)
}

/** 登录并打开这个 job 的详情页，返回「客户端日志」区块。
 *
 * 参数类型用 `Stack` 原类型而不是手写 `{ baseURL; bootstrapKey }`——后者能过运行时，但把
 * `stack.goto(...)` 挡成了类型错误（`e2e/` 不在任何 tsconfig 的 include 里，`tsc -b` 看不见它，
 * 所以**这种错没有任何自动检查会拦**；是编辑器 LSP 报出来的）。 */
async function openClientReportsSection(page: Page, stack: Stack, jobId: string) {
  await stack.goto(page, '/login')
  await page.getByLabel('token').fill(stack.bootstrapKey)
  await loginButton(page).click()
  await stack.goto(page, `/jobs/${jobId}`)
  const section = page.locator('section[aria-labelledby="client-reports-title"]')
  await expect(section).toBeVisible()
  return section
}

/** 一条诊断行：`NetworkDiagnosisLine` 把原文写进 `title`（非 absent 档），用它做精确定位——
 * 比按可见文本切分稳，长文本里任何一处标点都不会让定位漂移。 */
function diagnosisLine(section: Locator, text: string) {
  return section.getByTitle(text, { exact: true })
}

// ── 逐态用例：一档一条，红了直接指出是哪一档 ──────────────────────────────────

test.describe('T5：客户端报告里的连通性自诊断——五态展示', () => {
  test('真实结论（conclusion）：原样展示，基调是 info（不是警告色）', async ({ page, stack }) => {
    const { cookie, jobId } = await seedJobWithReports(stack, [TEXT_CONCLUSION])

    // API 侧先证明包真的被解出来了（手写 tar 的自证，见文件头）。
    expect(await apiDiagnoses(stack, cookie, jobId)).toEqual([TEXT_CONCLUSION])

    const section = await openClientReportsSection(page, stack, jobId)
    const line = diagnosisLine(section, TEXT_CONCLUSION)
    await expect(line).toBeVisible()
    await expect(line).toHaveClass(CLASS_INFO)
    // 反证：结论不能长成"旧包"那句话。
    await expect(section.getByText(TEXT_ABSENT_UI)).toHaveCount(0)
  })

  test('🔴 absent（更早版本的 CLI）：说出"包里没有这个字段"，且四种诊断文本一个都不出现', async ({ page, stack }) => {
    const { cookie, jobId } = await seedJobWithReports(stack, [null])

    // 字段不存在 ⇒ manager 存 NULL（不是空串，见 `parseNetworkDiagnosis`）。
    expect(await apiDiagnoses(stack, cookie, jobId)).toEqual([null])

    const section = await openClientReportsSection(page, stack, jobId)
    await expect(section.getByText(TEXT_ABSENT_UI)).toBeVisible()
    // 关键的反向断言：这一档**不能**渲染出任何一个诊断行——否则"旧包"会被读成"诊断跑了"。
    expect(await section.locator('p[title]').count()).toBe(0)
    for (const text of [TEXT_CONCLUSION, TEXT_FAILED, TEXT_UNSUPPORTED, TEXT_UNRECOGNIZED]) {
      await expect(section.getByText(text)).toHaveCount(0)
    }
  })

  test('本平台不支持（unsupported）：原样展示，基调 muted，**不是**失败', async ({ page, stack }) => {
    const { cookie, jobId } = await seedJobWithReports(stack, [TEXT_UNSUPPORTED])

    expect(await apiDiagnoses(stack, cookie, jobId)).toEqual([TEXT_UNSUPPORTED])

    const section = await openClientReportsSection(page, stack, jobId)
    const line = diagnosisLine(section, TEXT_UNSUPPORTED)
    await expect(line).toBeVisible()
    await expect(line).toHaveClass(CLASS_MUTED)
    // "本平台不支持"不是失败：不能上警告色（否则非 macOS 用户会以为出事了）。
    await expect(line).not.toHaveClass(CLASS_WARN)
  })

  test('诊断没跑成（failed）：原样展示，基调 warn——与 conclusion 的基调必须不同', async ({ page, stack }) => {
    const { cookie, jobId } = await seedJobWithReports(stack, [TEXT_FAILED])

    expect(await apiDiagnoses(stack, cookie, jobId)).toEqual([TEXT_FAILED])

    const section = await openClientReportsSection(page, stack, jobId)
    const line = diagnosisLine(section, TEXT_FAILED)
    await expect(line).toBeVisible()
    await expect(line).toHaveClass(CLASS_WARN)
    // §㉞：这条读起来必须像"没跑成"，不能和"有结论"共用同一种视觉基调。
    await expect(line).not.toHaveClass(CLASS_INFO)
  })

  test('不认识的文本（unrecognized）：照原样显示，绝不隐藏', async ({ page, stack }) => {
    const { cookie, jobId } = await seedJobWithReports(stack, [TEXT_UNRECOGNIZED])

    expect(await apiDiagnoses(stack, cookie, jobId)).toEqual([TEXT_UNRECOGNIZED])

    const section = await openClientReportsSection(page, stack, jobId)
    // 字面量耦合失效时的安全默认值：分类失败 ≠ 内容丢弃。原文必须还在页面上。
    const line = diagnosisLine(section, TEXT_UNRECOGNIZED)
    await expect(line).toBeVisible()
    // 而且**不能**退化成 absent 那句话——那等于用"没有记录"盖住一条真实记录。
    await expect(section.getByText(TEXT_ABSENT_UI)).toHaveCount(0)
  })

  // ── 组合用例：五态并排 ────────────────────────────────────────────────────
  test('🔴 同一个 job 挂五份包：五态并排渲染、互不混淆（四档诊断 + 一档 absent）', async ({ page, stack }) => {
    const { cookie, jobId } = await seedJobWithReports(stack, [
      null,
      TEXT_CONCLUSION,
      TEXT_UNSUPPORTED,
      TEXT_FAILED,
      TEXT_UNRECOGNIZED,
    ])

    const diagnoses = await apiDiagnoses(stack, cookie, jobId)
    expect(diagnoses).toHaveLength(5)
    expect(new Set(diagnoses.map((d) => d ?? '<absent>')).size).toBe(5)

    const section = await openClientReportsSection(page, stack, jobId)

    // 四档非 absent 各渲染一个带 title 的行；absent 那档**不**产生 title 行（它自己一句话）。
    await expect(section.locator('p[title]')).toHaveCount(4)
    for (const text of [TEXT_CONCLUSION, TEXT_UNSUPPORTED, TEXT_FAILED, TEXT_UNRECOGNIZED]) {
      await expect(diagnosisLine(section, text)).toBeVisible()
    }
    // absent 那句话恰好出现一次——五份包里只有一份是旧包，多出来说明分类串了。
    await expect(section.getByText(TEXT_ABSENT_UI)).toHaveCount(1)

    // 基调分组：warn 恰好 1 条（failed）、info 恰好 2 条（conclusion + unrecognized）。
    // 用计数而不是逐条断言——"某条串色"这类缺陷在逐条断言里可能被别的绿掩盖（§107 同族）。
    await expect(section.locator('p.text-amber-700')).toHaveCount(1)
    await expect(section.locator('p.text-zinc-600')).toHaveCount(2)
  })
})
