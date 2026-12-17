// manager/src/lib/__tests__/build-snapshot-completeness.test.ts
//
// `buildSnapshotJson()` 必须返回契约 `buildSnapshotBase` 声明的**每一个**字段——本文件是
// `src/__tests__/job-summary-completeness.test.ts` 在**详情页这条链**上的同构件，两者防的
// 是同一个病、但**覆盖的是不同的出口**（那条盯 `jobSummary`，这条盯 `BuildSnapshot`）。
//
// 【为什么需要它——那条既有防线挡不住这个】`lib/build-snapshot.ts` 是**逐字段手写投影**，
// 而 `buildSnapshotBase` 里 `.optional()` 的字段**漏掉完全不影响类型检查**：返回对象少一个键，
// TS 不会报错（optional 允许缺席），zod 在出口也不会报错（默认 strip 未知字段，而"少一个键"
// 连"未知字段"都算不上）⇒ **静默丢失，没有任何东西会响**。
//
// 这个坑在本仓库**已经真实发生过一次**（`entities.ts` 里 `canceledByKind` 那段注释记的原型
// 事故）：两个字段只加进了组装逻辑、没加进出口 schema，于是被 zod 悄悄抹掉，详情页永远显示
// 不出发起方。2026-09-16 加客户端环境六件套时，**同一个坑从反方向又出现了一次**：
// `buildSnapshotBase` 声明了六个字段，而 `build-snapshot.ts` 这边一行都没投影 ⇒ 契约里有、
// 响应里没有。本文件就是给这条链补上"会响"的那道防线。
//
// ⇒ 拿**契约声明的字段集**跟**函数实际返回的字段集**做双向差集，两个方向都必须为空。
//
// 🔴 【为什么用运行期 `shape`，不解析源码文本——不要改回去】
// 解析源码是在测"源码长什么样"而不是测行为：重构成 spread、把字段列表提成变量，正则就假红；
// 注释里出现一个 `clientVersion:` 也会被算成"实现返回了它"，那是假绿。更具体的教训在
// `job-summary-completeness.test.ts` 里记着（契约里 `jobId,` / `projectId,` 是**简写属性**，
// 任何匹配 `名字:` 的正则都结构性地看不见它们，当天据此报过一份**方向相反的假差集**）。
// ⇒ 两边都取运行期真实值（`Object.keys(schema.shape)` / `Object.keys(返回值)`），与源码写法无关。

import { describe, expect, it } from 'vitest'
import { buildSnapshotBase } from '../../../schema/entities.ts'
import type { JobConfig } from '../../../schema/entities.ts'
import { buildSnapshotJson } from '../build-snapshot.ts'
import type { Db } from '../../db/client.ts'
import type { jobs as jobsTable } from '../../db/schema.ts'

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
 * 一个"每个可空字段都有值"的 jobs 行。
 *
 * ⚠️ **故意不留 null**（`job-summary-completeness.test.ts` 同款理由）：值恰好为 null 的键和
 * "根本没有这个键"在 `Object.keys` 差集里**表现一样**，都被算成缺失。给每个字段一个非空值，
 * 漏投影时差异最刺眼——只有真的漏了，`missing` 里才会出现它。
 *
 * 🔴 **构造两个"零 DB 访问"的前提，本文件下面有一道守卫盯着它们**：
 *   - `runnerId: null` ⇒ `buildSnapshotJson` 不会去查 runners 表（`row.runnerId ? ... : null`）；
 *   - `status: 'succeeded'`（非 waiting/queued）⇒ 不会去算位次与 ETA。
 * 这不是"为了测试偷懒"，而是这条完整性断言关心的是**投影本身**，跟真实 DB 无关；用真库只会
 * 让失败噪音变多。但它是**前提**而不是保证，所以下面用 `neverTouchedDb()` 把它变成会响的东西。
 */
function fullRow(overrides: Partial<typeof jobsTable.$inferSelect> = {}): typeof jobsTable.$inferSelect {
  return {
    id: 'job_full1',
    projectId: 'prj_1',
    project: 'p1',
    workspaceTag: 'wst_1',
    clientEndpointId: 'a'.repeat(64),
    submittedByEndpointId: 'b'.repeat(64),
    submittedByHostname: 'host-1',
    transport: 'iroh',
    // —— 客户端环境诊断六件套（迁移 0032）——
    clientVersion: 'v0.14.1-3-gabc1234',
    clientPlatform: 'macos-arm64',
    clientOsVersion: 'macOS 14.5 (23F79)',
    clientGitCommit: 'c'.repeat(40),
    clientGitDirty: true,
    clientInvokedVia: 'cli',
    runnerId: null,
    command: ['true'],
    artifacts: [],
    imageTag: 'img:latest',
    config: JOB_CONFIG,
    syncRulesHash: 'srh_1',
    status: 'succeeded',
    jobSecret: 'js_1',
    jobSecretExpiresAt: 2,
    leaseExpiresAt: null,
    reservationId: null,
    reservedVersion: null,
    runnerEpoch: null,
    executionId: null,
    uncertainSince: null,
    cancelRequestedAt: null,
    cancelAckAt: null,
    canceledByKind: 'admin-session',
    canceledBy: 'alice',
    cancelFenced: false,
    createdAt: 1,
    promotedAt: 1,
    readyAt: 1,
    assignedAt: 1,
    startedAt: 1,
    finishedAt: 2,
    artifactsResult: null,
    error: null,
    errorCode: null,
    allocationStats: null,
    syncStats: null,
    executionStats: null,
    phase: null,
    // 合成测试构建的隐藏开关（迁移 0034）。**给 null 是刻意的**，跟上面那条"每个可空字段都给
    // 非空值"的规矩不冲突：那条规矩是为了让"漏投影"在差集里显形，而 `hiddenAt` **根本不在
    // `buildSnapshotBase` 契约里**（它是纯展示过滤用的，详情页照常显示被隐藏的 job），
    // 所以它取什么值都不影响下面的双向差集。null 同时是它的真实语义：这个 job 没被隐藏。
    hiddenAt: null,
    ...overrides,
  }
}

/**
 * 一个"一旦被碰就当场炸"的 Db 替身。
 *
 * 🔴 **为什么不是随便传个 `{}`**：`fullRow()` 构造的"零 DB 访问"是一个**前提**——它靠的是
 * "`runnerId` 为 null 且状态非 waiting/queued 时 `buildSnapshotJson` 恰好不碰库"。这是一条
 * 关于**别人代码**的隐式假设，而隐式假设失效时不会有任何提示：某天有人在非 waiting 路径上加
 * 一次 DB 查询，传 `{}` 会得到一个难懂的 `db.select is not a function`，甚至更糟——静默走进
 * 某个分支让断言在**别的地方**变红。用这个替身，失败会直接指着"你在这条路径上碰库了"。
 * （§㊽：把"错了但什么都不响"变成会响的东西。）
 */
function neverTouchedDb(): Db {
  return new Proxy(
    {},
    {
      get(_target, prop) {
        throw new Error(
          `buildSnapshotJson 在这条路径上访问了 db.${String(prop)} —— 本测试的前提是"零 DB 访问"` +
            `（runnerId=null / 非 waiting·queued）。要么这个前提已经不成立（那就得给测试配真库），` +
            `要么这是一处不该有的查询。`,
        )
      },
    },
  ) as unknown as Db
}

/** 两个分支都走到：`includeJobSecret`/`includeInvocation` 各自控制一个**条件加入**的键，
 * 不打开的话它们会以"缺失"的身份出现在差集里，掩盖真正的漏投影。 */
function snapshotOf(row: typeof jobsTable.$inferSelect) {
  return buildSnapshotJson(neverTouchedDb(), row, { includeJobSecret: true, includeInvocation: true })
}

describe('buildSnapshotJson 的字段完整性', () => {
  it('契约 buildSnapshotBase 声明的每一个字段都必须被投影出来', () => {
    const declared = Object.keys(buildSnapshotBase.shape)
    const returned = Object.keys(snapshotOf(fullRow()))
    const missing = declared.filter((k) => !returned.includes(k))

    // §㊺：先打原始事实再断言——只打结论的话，"读到 0 个声明字段"也会显示成通过。
    console.log('契约声明字段数 =', declared.length, '/ 实际返回 =', returned.length)
    expect(declared.length, '读不到契约字段说明这条测试自己坏了（buildSnapshotBase.shape 拿空了）').toBeGreaterThan(20)

    expect(
      missing,
      'buildSnapshotJson 漏了这些契约字段——它们会被 zod 在出口静默 strip，消费方（管理页/CLI）永远看不到，且没有任何报错',
    ).toEqual([])

    // 🔴 **反方向同样要断言**：实现多返回、契约没声明的字段会被 zod **静默 strip**
    // ⇒ 消费方永远看不到它，而实现这边看起来"我明明返回了"。两个方向的失败现象都是
    // "字段不见了"，但原因相反（一边是没投影，一边是没声明），修法也相反（§㊾）。
    const extra = returned.filter((k) => !declared.includes(k))
    expect(extra, 'buildSnapshotJson 返回了契约没声明的字段——它们会被 zod 静默 strip，消费方看不到').toEqual([])
  })

  // 🔴 **这条守卫必须比"集合相等"，不能比"数量相等"。**
  // 现场（`job-summary-completeness.test.ts` 记着）：复核用文本方式抽字段名去对，两边**都得到
  // 14**、判定"一致"，而真实情况是契约 16 个、实现 16 个，各自缺的两个正好抵消掉计数差。
  it('这条守卫自己不能被"数量相等"骗过——集合不同但数量相同时必须报出来', () => {
    const declared = ['a', 'b', 'c']
    const returned = ['a', 'b', 'd']
    const missing = declared.filter((k) => !returned.includes(k))
    const extra = returned.filter((k) => !declared.includes(k))
    expect(declared.length).toBe(returned.length)
    expect(missing).toEqual(['c'])
    expect(extra).toEqual(['d'])
  })

  it('客户端环境六件套真的透传了值（不只是键存在）', () => {
    // 键存在但值恒为 undefined/null 同样是"详情页看不到"——所以断言的是**值**。
    const s = snapshotOf(fullRow())
    expect({
      clientVersion: s.clientVersion,
      clientPlatform: s.clientPlatform,
      clientOsVersion: s.clientOsVersion,
      clientGitCommit: s.clientGitCommit,
      clientGitDirty: s.clientGitDirty,
      clientInvokedVia: s.clientInvokedVia,
      transport: s.transport,
    }).toEqual({
      clientVersion: 'v0.14.1-3-gabc1234',
      clientPlatform: 'macos-arm64',
      clientOsVersion: 'macOS 14.5 (23F79)',
      clientGitCommit: 'c'.repeat(40),
      clientGitDirty: true,
      clientInvokedVia: 'cli',
      transport: 'iroh',
    })
  })

  it('clientGitCommit 是完整 40 位 sha —— manager 侧不许截短', () => {
    // 截短是**展示层**的事。截在这里等于把完整值永久丢掉，而排障时可能要拿完整 sha 去对 commit。
    const s = snapshotOf(fullRow())
    expect(s.clientGitCommit).toBe('c'.repeat(40))
    expect(s.clientGitCommit).toHaveLength(40)
  })

  it('clientGitDirty 的 null 必须原样返回 null，绝不能被归一成 false（MUT: ?? false 反证）', () => {
    // 🔴 这条盯的是**一个具体的错误实现**：组装时顺手写 `row.clientGitDirty ?? false`。
    //
    // 它会通过上面每一条断言（`true` 那条照样是真、键照样在），只有下面这两条能抓它。
    // **实测（2026-09-16 真的把它改坏跑了一遍）**：`?? false` ⇒ **2 条红**——
    //   ① 本条（`expected false to be null`）；
    //   ② "六个字段缺失时返回 null"那条（它断言的是七元组，`clientGitDirty` 那一格从 null 变 false）。
    // ⚠️ 我第一版注释在这里写的是"**只有这条会红**"，**是错的**，是跑完 mutation 才发现的——
    // 这正是本仓库"mutation 之后要数红了几条、是哪几条"那条纪律的现场：只看"红没红"永远
    // 不知道防线有几条宽（§㊸/§107）。红集是 2 不是 1，所以这里如实写 2。
    //
    // 为什么值得专门盯：合并之后，`null`（没测出来：不是 git 工程 / git 层不可用）与
    // `false`（测过且干净）在详情页上是**两条不同的话**——把"这个目录根本不是 git 仓库"
    // 显示成"代码是干净的"，不是少显示一条信息，是**给出一个错误的结论**（§㉞：最危险的一类
    // 缺陷不是什么都不说，是说了但说错了）。语义的权威定义在 `entities.ts` 的
    // `clientGitDirty` 注释与 `0032_client_env_diagnostics.sql` 文件头。
    expect(snapshotOf(fullRow({ clientGitDirty: null })).clientGitDirty).toBeNull()
    expect(snapshotOf(fullRow({ clientGitDirty: false })).clientGitDirty).toBe(false)
    expect(snapshotOf(fullRow({ clientGitDirty: true })).clientGitDirty).toBe(true)
  })

  it('六个字段缺失时返回 null/undefined（旧 job），不被替换成任何哨兵值', () => {
    // 旧 job 这六列全是 NULL，**不回填**（那一刻的环境信息没人记下来，事后补的是编的）。
    // 组装层对它们零加工 ⇒ 缺失就是 null，不会变成 '' / 0 / 'unknown'——哨兵值会让
    // "没记录"和"记录了一个空值"在页面上同形。
    const s = snapshotOf(
      fullRow({
        clientVersion: null,
        clientPlatform: null,
        clientOsVersion: null,
        clientGitCommit: null,
        clientGitDirty: null,
        clientInvokedVia: null,
        transport: null,
      }),
    )
    expect([
      s.clientVersion,
      s.clientPlatform,
      s.clientOsVersion,
      s.clientGitCommit,
      s.clientGitDirty,
      s.clientInvokedVia,
      s.transport,
    ]).toEqual([null, null, null, null, null, null, null])
  })
})
