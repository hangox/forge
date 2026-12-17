// manager/src/routes/runner-telemetry.ts
//
// 负载感知调度（docs/design/32 §四）：runner 遥测的**独立 optional capability**。
// 挂在 `/v1/runners`，与 runners.ts（注册/心跳）同一 base path。
//
// 【T3→T4→T5 的边界，2026-09-10 重定】：
//   T3  GET  /me/telemetry/plan      —— 端点与实现同批 ⇒ 能交付一条**真的**
//   T4  runner 拉计划 + 采集 + 本地缓冲（**不上报**）⇒ 摘 `#[allow(dead_code)]`
//   T5（本文件这一批）POST /me/telemetry/samples + 接收/去重/规范化 + 内存样本仓库
//      + 第二条合同 + runner 上报接线
// ⇒ 任何时刻都不存在「端点在但没实现」或「客户端在打空气」的中间态。
//
// 🔴 **为什么 POST 不能先给一个"一律回 accepted"的桩**（T3/T4 阶段就写下的理由，T5 落地时
//   仍要记得）：ack 是给 runner 用的——`accepted` 的语义是「存下了，**不用重发**」⇒ runner
//   会**丢弃本地唯一的那一份数据**。桩在说谎时这条路径的失败形态**完全正常**（HTTP 200、
//   ack 齐全、runner 日志干净、manager 不报错），而数据是永久丢失的。这比"说了但说错了"
//   更硬一档：**它让另一端根据一句假话做了不可逆的动作。** 本文件的 POST 处理器因此：
//   ① 真的查 registry 判断 definitionId/scope 认不认识，② 真的存进
//   `TelemetrySampleStore`，③ ack 的三态（accepted/duplicate/rejected）如实反映①②的结果。

import { createHash } from 'node:crypto'
import { eq } from 'drizzle-orm'
import { zValidator } from '@hono/zod-validator'
import { Hono } from 'hono'
import { telemetryPlan, telemetrySamples, type TelemetryPlanInstance } from '../../schema/telemetry.ts'
import { runners as runnersTable } from '../db/schema.ts'
import type { AppDeps } from '../deps.ts'
import { ApiError, invalidBody } from '../lib/errors.ts'
import { now } from '../lib/time.ts'
import { findDefinition, UNVERIFIED_SCOPE } from '../lib/telemetry-registry.ts'
import { normalizeObservation } from '../lib/telemetry-normalize.ts'
import { runnerAuth, type AuthVariables } from '../middleware/auth.ts'

/**
 * 计划 revision —— **由计划内容派生，不是手改常量**。
 *
 * 🔴 为什么不能是常量：`schema/telemetry.ts` 里 `desiredCollectionRevision` 与请求的
 * `collectionRevision` **不同**是 `plan-not-applied` 的**唯一判据**。若它是个手改常量，
 * T5 让计划非空之后，runner 报回的恒等于 desired ⇒ **`plan-not-applied` 恒判"已生效"**，
 * 而 runner 可能跑着旧计划。今天不可达，但那是"到 T5 才响"的坑。
 * ⇒ 内容派生：计划一变 revision 就变，**没有人需要记得去改它**。
 */
export function planRevision(instances: readonly unknown[]): string {
  return 'p' + createHash('sha256').update(JSON.stringify(instances)).digest('hex').slice(0, 12)
}

/**
 * 计划轮询间隔（32 号 §2.1：30s 轮询带抖动）。
 *
 * ⚠️ 这是**内置默认值，不是已标定的参数**：按 team-lead 的裁决「所有参数必须显式注入，
 * 无配置禁止进入 enforce」——而本项属于 observe 模式（轮询间隔不改变选机行为），
 * 所以暂用具名常量。**接进配置的落点记在 T4**（与计划拉取一起做，避免两处各写一份）。
 */
const TELEMETRY_POLL_INTERVAL_MS = 30_000

/**
 * 当前实际下发的计划内容——**GET /plan 与 POST /samples 的 `desiredCollectionRevision`
 * 必须从同一份数据算 revision**，否则两个端点各自维护一份字面量，将来改计划内容时
 * 极容易只改一处、让 runner 收到的"应用中"revision 与"期望"revision 永远对不上
 * （那正是 `plan-not-applied` 判据要检测的东西，不能让判据本身先失配）。
 *
 * 🔴 【这个常量从 `[]` 变成非空的来龙去脉，以及标签更正】这一步在任务表里**没有任何一条
 * 任务认领它**——它既不是 T5（T5 交付时明确保持 `[]`，见下方"T5 已交付"的历史记录）也
 * 不是 T6（T6 是 manager 磁盘并入统一抽象，跟采集计划完全无关；`docs/design/31` §五
 * 曾误标成"T6 清单"，已更正为"让计划第一次非空清单"）。**谁先动它，谁就要先读完那份清单
 * 和下面这两条前提**——本次改动（"让计划第一次非空"）已经读过、已经兑现，记录如下。
 *
 * 【前提⑥：manager 判「信号缺失」时必须核对自己下发过的 plan——已落地】判断"手里没收到
 * 某个 definitionId 的样本"该怎么解释，有两种候选：① 沉默——manager 从没让这台 runner
 * 采过这个信号，压根不该指望有数据；② 缺失——manager 让它采了，但没收到，值得报警/
 * 降级评分。今天（本次改动落地后）恒为①**是有条件的**——条件是 manager 未来判断
 * "信号缺失"（T7 的评分/告警开始消费 `TelemetrySampleStore` 时）**真的会先核对自己
 * 是否曾对这台 runner 的这个 definitionId 下发过计划**，不能把"没收到"想当然地解释成
 * "出问题了"。这个核对逻辑现在有了一个具体落点——`wasDefinitionEverPlanned()`（见下方）
 * ——它不是靠"记得调用"这条纪律生效，而是让它成为回答这个问题**唯一**现成、文档最全的
 * 答案：下一个要做"这个 runner 为什么没有 X 信号数据"这类判断的人，绕开它自己重新写一遍
 * "在 `CURRENT_PLAN_INSTANCES` 里 find 一下"，比直接调用它更麻烦——但这不是编译期强制，
 * TypeScript 没有"必须先调用 X 才能读 Y"这种语言级保证，诚实记录这一点，不夸大这道防线。
 *
 * 【前提⑦：上报链路首次真实执行必须在验收范围内——已落地】`CURRENT_PLAN_INSTANCES` 恒为
 * 空的那段时间，POST /me/telemetry/samples → `findDefinition` → `normalizeObservation` →
 * `telemetrySampleStore.ingest()` 这整条链路**在生产上从未真正被触发过**——不是"代码写了
 * 没用"的死代码，是一条真实存在、类型层面完全正常、但从未在真实流量下执行过的路径
 * （§㊻：一段代码第一次真正执行，往往发生在另一处改动之后，而那次改动的 diff 里这段代码
 * 一行都不会出现）。本次改动**把这条链路第一次真正打开**——验收范围因此不能只看
 * "计划里现在有东西了"，必须覆盖"runner 真的采到样本、真的 POST、manager 真的 ingest、
 * ack 真的如实回传"这条链路的首次真实执行，且**只在本地集成环境验**（`tests/integration/`），
 * 不碰生产、不发版本——原始输出记在验收报告里，不在这份注释里重复。
 *
 * 【填了哪些信号，为什么】registry 里现有三条（`cpu.busy_ratio`/`memory.available_ratio`/
 * `memory.pressure_level`），这里只填前两条——`memory.pressure_level` 是 macOS 专属定义
 * （`crates/forge-runner/src/telemetry/memory.rs` 用 `#[cfg(target_os = "macos")]` 二选一
 * 编译），本地集成环境的 runner 镜像是 Linux（`tests/integration/images/forge-runner/
 * Dockerfile`），填了也永远匹配不上、验证不到，纯粹是死配置——先不填，等有 macOS 集成
 * 环境或真机验证窗口再补（`wasDefinitionEverPlanned('memory.pressure_level')` 因此如实
 * 返回 `false`，这正是它该有的行为：这个 definitionId 确实**从未被下发过**）。
 * `scope` 字段填 `UNVERIFIED_SCOPE`——这个字段在 runner 侧被 `PlanInstance` 转换丢弃
 * （runner 用自己本地配置决定实际 scope，不听计划的，见 `collector.rs` 文件头「CPU 与
 * 内存的 scope 判定不对称」），wire 上仍是必填字段，填"未验证"是诚实的占位（manager 并
 * 不知道、也不该假装知道每台 runner 实际会报什么 scope）。`collector` 字段填
 * `docs/design/30` 示例里的原语名（`cpu-times`/`memory-available`）——它在 runner 侧同样
 * 被 `PlanInstance` 转换丢弃，纯粹为了跟设计文档的示例对齐、给未来的诊断/UI 留一个有意义
 * 的值，不是当前生效的判断依据。`intervalMs`/`windowMs`/`retainedWindows`/
 * `evidenceWindows`/`staleAfterMs` 用 32 号 §2.1 记录的初值（2000/10000/4/3/30000）。
 *
 * 新增的静态事实信号使用 `single-fresh`：采集器构造时读取一次，随后每隔 5 分钟重发
 * 同一个值，供 manager 重启后恢复内存态样本；它们不需要窗口聚合。`staleAfterMs` 给 15 分钟，
 * 是三个 5 分钟公告间隔，允许一次重发延迟而不会把变化极慢的硬件事实立即判成 stale。
 * `system.logical_cores` 的 scope 与 CPU 动态信号一致；`system.total_memory_bytes` 的 scope
 * 与内存动态信号一致，后者在有限 cgroup 下携带的是同源 cgroup limit。
 */
export const CURRENT_PLAN_INSTANCES: readonly TelemetryPlanInstance[] = [
  {
    instanceId: 'host-cpu',
    definitionId: 'cpu.busy_ratio',
    definitionRevision: 1,
    collector: 'cpu-times',
    consumers: ['scheduling', 'display'],
    scope: UNVERIFIED_SCOPE,
    aggregation: 'delta-ratio',
    intervalMs: 2_000,
    windowMs: 10_000,
    retainedWindows: 4,
    evidenceWindows: 3,
    staleAfterMs: 30_000,
  },
  {
    instanceId: 'host-memory',
    definitionId: 'memory.available_ratio',
    definitionRevision: 1,
    collector: 'memory-available',
    consumers: ['scheduling', 'display'],
    scope: UNVERIFIED_SCOPE,
    aggregation: 'min',
    intervalMs: 2_000,
    windowMs: 10_000,
    retainedWindows: 4,
    evidenceWindows: 3,
    staleAfterMs: 30_000,
  },
  {
    instanceId: 'system-logical-cores',
    definitionId: 'system.logical_cores',
    definitionRevision: 1,
    collector: 'system-facts',
    consumers: ['scheduling', 'display'],
    scope: UNVERIFIED_SCOPE,
    aggregation: 'single-fresh',
    intervalMs: 300_000,
    windowMs: 1,
    retainedWindows: 1,
    evidenceWindows: 1,
    staleAfterMs: 900_000,
  },
  {
    instanceId: 'system-total-memory',
    definitionId: 'system.total_memory_bytes',
    definitionRevision: 1,
    collector: 'system-facts',
    consumers: ['scheduling', 'display'],
    scope: UNVERIFIED_SCOPE,
    aggregation: 'single-fresh',
    intervalMs: 300_000,
    windowMs: 1,
    retainedWindows: 1,
    evidenceWindows: 1,
    staleAfterMs: 900_000,
  },
]

/**
 * 前提⑥的落地：manager 判断"信号缺失"之前，必须先回答"我有没有对（任何 runner）下发过
 * 这个 definitionId"。今天 `CURRENT_PLAN_INSTANCES` 是全 runner 共用的单一计划（不分
 * runner），所以这里不需要 `runnerId` 参数——**这是当前架构的真实前提，不是这个函数的
 * 局限**：将来如果计划变成按 runner 定制，这个函数的签名必须跟着加 `runnerId`，那时
 * 这条注释要一起改，不能让签名和注释各自代表一个时代。
 *
 * 🔴 今天没有真正的消费方（T7 的评分/告警还没落地，`latestFor()` 仍是 0 生产调用点）——
 * 这个函数存在的意义不是"实现一个判断"，是在第一个消费方出现之前，把"正确答案怎么算"
 * 这件事钉死在一处，不让它在没有人明确决定的情况下自然长出第二份实现。
 */
export function wasDefinitionEverPlanned(definitionId: string): boolean {
  return CURRENT_PLAN_INSTANCES.some((instance) => instance.definitionId === definitionId)
}

export function runnerTelemetryRoute(deps: AppDeps) {
  const { db, telemetrySampleStore } = deps
  const app = new Hono<{ Variables: AuthVariables }>()

  // GET /v1/runners/me/telemetry/plan：下发采集计划。
  //
  // 🔴 2026-09-10 起不再是空计划——`CURRENT_PLAN_INSTANCES`（本文件顶部）已经填了
  // cpu.busy_ratio / memory.available_ratio 两个实例，这是这条链路第一次真实下发内容。
  app.get('/me/telemetry/plan', runnerAuth(db), (c) => {
    // 🔴 用 `.parse()` 而不是只写 `z.infer` 类型：**把「声明的」和「实际用的」变成同一个对象**
    // ⇒ 归属错误从"没人检查的元数据"变成"运行时会炸的东西"。
    //
    // ⚠️ **理由更正（跨会话实测，team-lead 2026-09-10 转达）**：早先我写的是"防止 digest 覆盖错
    // 对象"——**那不准**。要区分两种改法：
    //   替换（A→B，B 不在集合里）⇒ 集合变了 ⇒ digest 变 ⇒ 常量守卫会抓
    //   互换（A↔B，集合不变）    ⇒ 集合没变 ⇒ digest 不变 ⇒ **覆盖对象其实仍然正确**
    // ⇒ digest 只由**扁平化后的 schema 集合**派生，不由「路由↔schema」的映射派生。
    // ⇒ 互换的真实危害是**审计准确性 + 延迟引爆**：将来有人照这份错误映射删路由时，
    //    才连带删掉不属于它的 schema——**那时守卫才红，而它指向的是删路由那次，不是很久以前那次互换。**
    //
    // 此前只写类型 ⇒ `bindings: []` 的 GET 路由没有任何东西把两者绑起来
    // （reviewer 变异 c：合同挂对路由、schemas 写成另一个真实存在的 schema ⇒ 7/7 全绿）。
    // 额外收益：顺带抓住"我们自己产出了不合规的响应"。代价是一次 parse——30s 轮询可忽略。
    const res = telemetryPlan.res.parse({
      version: 1,
      revision: planRevision(CURRENT_PLAN_INSTANCES),
      pollIntervalMs: TELEMETRY_POLL_INTERVAL_MS,
      instances: CURRENT_PLAN_INSTANCES,
    })
    return c.json(res)
  })

  // POST /v1/runners/me/telemetry/samples：接收样本批次（T5）。
  //
  // 三步，文件头承诺的落地：① definitionId+definitionRevision 都认识才继续，否则整条样本
  // `rejected`（reason=unknown-definition——manager 连这个信号的形状都不知道，没有"规范化"
  // 的基础，跟"认识但 scope 不认识"不是同一类）；② 真的查 scope 合法性并规范化
  // （`normalizeObservation`，scope 不合法时强制覆盖成 unsupported+UNKNOWN_SCOPE，
  // 不管 wire 上原来报的是什么 status）；③ 真的存进 `TelemetrySampleStore`，ack 如实反映
  // 存储结果（accepted 第一次存下、duplicate 内容相同的重发、rejected 同键内容冲突）。
  //
  // 🔴 T5 复核 J-2（team-lead 2026-09-10 裁决，方案 a）：`ageMs` 过旧的样本**不**在这里
  // 逐条判定——那是方案 b（会改 wire schema、动 digest）。改成 runner 侧在转 wire 之前就
  // 本地丢弃过旧样本（`SampleBuffer::prune_too_old`），本处理器因此完全不会收到过旧样本
  // （除非 runner 不遵守协议——那种情况下 wire schema 的 `.max()` 仍然保留、会整批 400，
  // 是已知且接受的最后防线，见 `schema/telemetry.ts` 里 `MAX_TELEMETRY_AGE_MS` 的完整文档）。
  app.post('/me/telemetry/samples', runnerAuth(db), zValidator('json', telemetrySamples.req, invalidBody), (c) => {
    const { runnerId } = c.get('runner')
    const body = c.req.valid('json')

    // 🔴 32 号 §341：只接受【当前】epoch，新旧两个方向都拒绝——遥测是报告通道，不能借它
    // 推进控制面对 epoch 的认知（那是心跳的事）。复用既有错误码 STALE_RUNNER_EPOCH
    // （`native.ts` 已有先例：`if (body.epoch < runner.epoch) throw ...`），这里从"只挡旧的"
    // 收紧成"必须相等"——理由是遥测通道被明确要求"不能借它推进"，比 native 心跳流更严格。
    const runnerRow = db.select({ epoch: runnersTable.epoch }).from(runnersTable).where(eq(runnersTable.id, runnerId)).get()
    if (!runnerRow) {
      // 同 heartbeat 的防御性分支：runnerAuth 已确认 token 对应的 runnerId 非空，
      // 但 runners 表里查不到——数据不一致，如实报 404，不掩盖成 500。
      throw new ApiError('NOT_FOUND', 'runner 记录不存在（token 与 runners 表不一致）')
    }
    if (body.epoch !== runnerRow.epoch) {
      throw new ApiError('STALE_RUNNER_EPOCH')
    }

    const t = now()
    const results = body.samples.map((sample) => {
      const definition = findDefinition(sample.definitionId, sample.definitionRevision)
      const base = {
        instanceId: sample.instanceId,
        definitionId: sample.definitionId,
        definitionRevision: sample.definitionRevision,
        collectorEpoch: sample.collectorEpoch,
        sampleSeq: sample.sampleSeq,
      }
      if (!definition) {
        return { ...base, outcome: 'rejected' as const, reason: 'unknown-definition' }
      }
      const observation = normalizeObservation(sample, definition)
      const ingestResult = telemetrySampleStore.ingest(runnerId, sample, observation, t)
      return { ...base, outcome: ingestResult.outcome, reason: ingestResult.reason }
    })

    // 🔴 同 GET /plan：用 `.parse()` 不是只标类型——把"声明的"和"实际用的"绑成同一个对象。
    const res = telemetrySamples.res.parse({
      desiredCollectionRevision: planRevision(CURRENT_PLAN_INSTANCES),
      results,
    })
    return c.json(res)
  })

  return app
}
