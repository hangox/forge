// manager/src/lib/job-summary.ts
//
// jobs 表整行 → JobSummary（`manager/schema/entities.ts`）。`GET /v1/builds`（routes/builds.ts）、
// `GET /api/dashboard`、`GET /api/jobs` 三个调用点共用同一个投影，抽出来避免三份手抄的字段列表
// 慢慢漂移（多一个字段/漏一个字段，三处各改一遍很容易漏）。

import type { z } from 'zod'
import type { jobSummary } from '../../schema/entities.ts'
import type { jobs as jobsTable } from '../db/schema.ts'

/**
 * 🔴 返回类型显式标成契约里的 `JobSummary`，不要让它从 drizzle 行自动推导。
 *
 * 【2026-08-27 加，起因是一次真实分叉】自动推导出来的类型比契约**宽**：`errorCode` 在
 * schema.ts 里是 `text()` ⇒ `string | null`，而契约要的是 `jobErrorCode` 那个闭合联合；
 * `status` 同理。宽类型不会报错，于是"实现返回的形状"和"契约声明的形状"可以静静地分叉——
 * 而这个函数是 `GET /v1/builds`、`/api/jobs`、`/api/dashboard` 三个调用点共用的投影。
 *
 * 🔴 **它挡的是三条路，不是一条**：这个函数被 `GET /v1/builds`、`/api/jobs`、
 * `/api/dashboard` 三处共用。标上契约返回类型之后，"实现与契约不一致"这件事**收敛成一个
 * 必然出现的编译错误**——而不是三个消费端各自在运行时表现出三种不同的故障
 * （一个解析失败、一个字段是 undefined、一个页面显示空白，谁也看不出它们是同一个根因）。
 *
 * 🔴 **但这条防线挡不住"漏字段"，2026-09-04 实证**：`canceledByKind`/`canceledBy` 在契约里是
 * `.optional()`，**漏掉它们完全不影响类型检查**——显式返回类型只能保证"返回的字段类型对"，
 * 保证不了"该返回的字段都返回了"。而这个函数是**逐字段手写**的（不是 spread），漏一个就是
 * 5 个调用点同时静默少一个字段。
 * ⇒ 已补一条机械守卫（`src/__tests__/job-summary-completeness.test.ts`）：拿契约声明的字段集
 * 跟本函数实际返回的字段集做差，**必须为空**。加字段时忘了同步这里，它当场红。
 *
 * ⚠️ 曾经这里有一个 `errorCode as …` 的窄化断言，**已经不需要了**：真正该负责的地方是列定义
 * （`db/schema.ts` 的 `errorCode: text('error_code').$type<JobErrorCode>()`）——
 * **"谁保证这一列只有那几个值"应该钉在数据进出的那一层，不是在每个读它的人那里各写一次断言**。
 */
export function jobRowToSummary(row: typeof jobsTable.$inferSelect): z.infer<typeof jobSummary> {
  return {
    jobId: row.id,
    projectId: row.projectId,
    project: row.project,
    clientEndpointId: row.clientEndpointId,
    submittedByEndpointId: row.submittedByEndpointId,
    submittedByHostname: row.submittedByHostname,
    // 归属判断的那一个（见 schema/entities.ts jobSummary 上方的可信度表）——CLI/列表页
    // 用它区分"这行是不是我提交的"，另外两个只给人看/只作诊断。
    workspaceTag: row.workspaceTag,
    transport: row.transport,
    runnerId: row.runnerId,
    status: row.status,
    command: row.command,
    executionPlan: row.config.executionPlan,
    createdAt: row.createdAt,
    finishedAt: row.finishedAt,
    errorCode: row.errorCode,
    // 取消发起方（迁移 0019）。**列表 / dashboard / runner 卡片都经这一个投影**——
    // 漏在这里，5 个调用点同时看不到发起方，而每一处都不报错。
    canceledByKind: row.canceledByKind,
    canceledBy: row.canceledBy,
  }
}
