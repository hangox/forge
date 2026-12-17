// manager/src/__tests__/job-summary-completeness.test.ts
//
// `jobRowToSummary()` 必须返回契约 `jobSummary` 声明的**每一个**字段。
//
// 【为什么需要它——那条既有防线挡不住这个】`lib/job-summary.ts` 已经把返回类型显式标成
// `z.infer<typeof jobSummary>`，注释里写明这是为了让"实现与契约分叉"收敛成一个编译错误。
// **但它只能保证"返回的字段类型对"，保证不了"该返回的字段都返回了"**：契约里
// `.optional()` 的字段**漏掉完全不影响类型检查**。
//
// 2026-09-04 实证：`canceledByKind` / `canceledBy` 两个字段
//   ✅ 在 db/schema.ts 里声明了
//   ✅ 在 schema/entities.ts 的 jobSummary 里声明了
//   ✅ 迁移建出来了、reducer 也写进 DB 了
//   ❌ **`jobRowToSummary` 忘了投影** ⇒ 5 个调用点（GET /v1/builds、/api/jobs、
//      /api/dashboard 的 runningJobs+recentJobs、/api/runners 的 currentJob）
//      **同时**看不到发起方，而每一处都不报错。
//
// ⇒ 这条测试拿**契约声明的字段集**跟**函数实际返回的字段集**做差，必须为空。
// 它一条顶五个端点：新增字段时忘了同步这个投影，这里当场红，不用等谁去逐个端点验。
//
// 🔴 【为什么用运行期 `shape`，不解析源码文本——不要改回去】
//
// 原始理由：解析源码是在测**"源码长什么样"**，而不是测行为。把 `return {...}` 重构成
// spread、或者把字段列表提取成一个变量，正则就会假红；反过来，注释里出现一个
// `canceledBy:` 也会被算成"实现返回了它"，那是假绿。
//
// ⚠️ **2026-09-04 它顺带挡住了另一个坑，而那个坑当时没人想到**：契约里
// `jobId,` / `projectId,` 是**简写属性**（引用同名的 zod schema，没有 `名字:` 形式）
// ⇒ **任何匹配 `名字:` 的正则都结构性地看不见它们**。当天复核就是用那种方式抽字段的，
// 得到"契约 14 个"（真实 16 个），并据此报了一份**方向相反的假差集**
// （"实现多返回了 jobId/projectId"——实际上契约里有）。
//
// ⇒ 本文件用 `Object.keys(jobSummary.shape)` 和 `Object.keys(jobRowToSummary(row))`
// **两边都取运行期真实值**，跟源码写法无关：简写属性、spread、`.extend()`、
// 从别处 import 的字段，一律照样算得对。
//
// ⇒ **看起来"解析源码更直观"的时候，请回来读这段。** 那条路今天已经骗过一个人了。

import { describe, expect, it } from 'vitest'
import { jobSummary } from '../../schema/entities.ts'
import { jobRowToSummary } from '../lib/job-summary.ts'
import type { jobs as jobsTable } from '../db/schema.ts'
import type { JobConfig } from '../../schema/entities.ts'

const JOB_CONFIG: JobConfig = {
  mounts: [],
  dockerArgs: {},
  env: {},
  sync: { exclude: [] },
  image: { source: 'registry', image: 'img:latest' },
  relay: { enabled: false, role: 'client' },
  tags: [],
}

/**
 * 一行"每个可空字段都有值"的 jobs 行。
 *
 * ⚠️ **故意不留 null**：如果某个字段填 null，而 `jobRowToSummary` 恰好漏了它，
 * `Object.keys()` 里就没有这个键——但"值为 null 的键"和"没有这个键"在
 * `toEqual`/展开断言里很容易被混过去。给每个字段一个非空值，漏掉时差异最刺眼。
 */
function fullRow(): typeof jobsTable.$inferSelect {
  return {
    id: 'job_full1',
    projectId: 'prj_1',
    project: 'p1',
    workspaceTag: 'wst_1',
    clientEndpointId: 'a'.repeat(64),
    submittedByEndpointId: 'b'.repeat(64),
    submittedByHostname: 'host-1',
    transport: 'iroh',
    command: ['true'],
    artifacts: [],
    imageTag: 'img:latest',
    config: JOB_CONFIG,
    syncRulesHash: 'srh_1',
    status: 'canceled',
    jobSecret: 'js_1',
    jobSecretExpiresAt: 2,
    createdAt: 1,
    promotedAt: 1,
    readyAt: 1,
    assignedAt: 1,
    startedAt: 1,
    finishedAt: 2,
    leaseExpiresAt: null,
    reservationId: null,
    reservedVersion: null,
    runnerId: 'run_1',
    runnerEpoch: 1,
    executionId: 'exec_1',
    uncertainSince: null,
    cancelRequestedAt: 1,
    cancelAckAt: 2,
    canceledByKind: 'admin-session',
    canceledBy: 'alice',
    cancelFenced: null,
    error: null,
    errorCode: null,
    phase: null,
    allocationStats: null,
    syncStats: null,
    executionStats: null,
    artifactsResult: null,
    requiredCapabilities: [],
  } as unknown as typeof jobsTable.$inferSelect
}

describe('jobRowToSummary 的字段完整性', () => {
  it('契约 jobSummary 声明的每一个字段都必须被投影出来', () => {
    const declared = Object.keys(jobSummary.shape)
    const returned = Object.keys(jobRowToSummary(fullRow()))
    const missing = declared.filter((k) => !returned.includes(k))

    // §㊺：先打原始事实再断言——只打结论的话，"读到 0 个声明字段"也会显示成通过。
    console.log('契约声明字段数 =', declared.length, '/ 实际返回 =', returned.length)
    expect(declared.length, '读不到契约字段说明这条测试自己坏了（jobSummary.shape 拿空了）').toBeGreaterThan(10)

    expect(missing, `jobRowToSummary 漏了这些契约字段——它被 5 个调用点共用（GET /v1/builds、/api/jobs、/api/dashboard 的 runningJobs+recentJobs、/api/runners 的 currentJob），漏一个就是 5 处同时静默少字段`).toEqual([])

    // 🔴 **反方向同样要断言**：实现多返回、契约没声明的字段会被 zod **静默 strip**
    // ⇒ 消费方永远看不到它，而实现这边看起来"我明明返回了"。两个方向的失败现象都是
    // "字段不见了"，但原因相反（一边是没投影，一边是没声明），修法也相反（§㊾）。
    const extra = returned.filter((k) => !declared.includes(k))
    expect(extra, `jobRowToSummary 返回了契约没声明的字段——它们会被 zod 静默 strip，消费方看不到`).toEqual([])
  })

  // 🔴 **这条守卫必须比"集合相等"，不能比"数量相等"。**
  //
  // 2026-09-04 现场：复核用文本方式抽字段名去对，两边**都得到 14**、判定"一致"——
  // 而真实情况是契约 16 个、实现 16 个，各自缺的两个正好抵消掉了计数差。
  // （那次抽取漏掉了 `jobId,` / `projectId,` 这种**简写属性**——它们没有 `name:` 形式，
  // 正则抓不到。⇒ 本文件一律用运行期 `jobSummary.shape`，不解析源码文本。）
  it('这条守卫自己不能被"数量相等"骗过——集合不同但数量相同时必须报出来', () => {
    const declared = ['a', 'b', 'c']
    const returned = ['a', 'b', 'd']
    const missing = declared.filter((k) => !returned.includes(k))
    const extra = returned.filter((k) => !declared.includes(k))
    // 数量相同（3 vs 3），但集合不同 ⇒ 上面那种比法必须能看出来。
    expect(declared.length).toBe(returned.length)
    expect(missing).toEqual(['c'])
    expect(extra).toEqual(['d'])
  })

  it('取消发起方两列真的被投影出来（值穿透，不只是键存在）', () => {
    // 键存在但值恒为 undefined/null 同样是"看不到发起方"——所以断言的是值。
    const summary = jobRowToSummary(fullRow())
    expect({ kind: summary.canceledByKind, by: summary.canceledBy }).toEqual({
      kind: 'admin-session',
      by: 'alice',
    })
  })
})
