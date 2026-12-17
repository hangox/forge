// manager/src/routes/api-runner-telemetry.ts —— GET /api/runner-telemetry（T7）
//
// runner 资源视图的**只读** API 出口（docs/design/33 §五·T7）。这是
// `TelemetrySampleStore.latestFor()` 的第一个生产消费方（`grep` 全仓核实过，此前 0 个）、
// 也是 `wasDefinitionEverPlanned()` 第一次真正被使用（前提⑥第一次被兑现，不再只是"结构性
// 更方便"的空置备用件）。
//
// 🔴 **必须是纯读，不能碰 `deps.reduce`/`persistTransition`**——`GET /api/jobs/:id`
// （`api-jobs.ts:109-112`）会 `reduce(AdvanceTime)` + 落库，看一眼就可能推进 job 状态
// （team-lead T7 裁决①明确点名的反例）。本路由只读 `telemetrySampleStore`（内存态，
// `ingest()` 是唯一写入口，在 `runner-telemetry.ts`）和 `runnersTable`（普通 SELECT），
// 不调用 reducer，不产生任何副作用——一个用来"看资源"的页面绝不能改变被观察对象。

import { Hono } from 'hono'
import { runners as runnersTable } from '../db/schema.ts'
import { HEARTBEAT_OFFLINE_MS } from '../core/model/reducer.ts'
import type { AppDeps } from '../deps.ts'
import { now } from '../lib/time.ts'
import type { StoredTelemetrySample } from '../lib/telemetry-sample-store.ts'
import { TELEMETRY_DEFINITIONS } from '../lib/telemetry-registry.ts'
import { sessionAuth, type SessionVariables } from '../middleware/session-auth.ts'
import { listApiRunnerTelemetry, type TelemetrySampleView } from '../../schema/api.ts'
import { CURRENT_PLAN_INSTANCES, wasDefinitionEverPlanned } from './runner-telemetry.ts'

/**
 * manager 重启后，多久之内允许"没等到样本"被解释成"还在等"而不是"缺失"（team-lead T7
 * 裁决 b：仓库是纯内存的，manager 一重启页面就空，"暂时空"和"真的没有"不能长得一样）。
 *
 * 🔴 **必须 ≥ runner 侧 unsupported 诊断的重发间隔**（`UNSUPPORTED_REEMIT_INTERVAL` =
 * 5 分钟，`crates/forge-runner/src/telemetry/collector.rs`）——否则 manager 刚重启的
 * 头几分钟，所有走"低频重发"这条路径的诊断信号（本该在 ≤5 分钟内重新到达）会被这个页面
 * 误判成 `missing`，那正是上一轮才修完的同一个问题（reviewer 复核 `9ed6bd9` 发现的缺陷
 * A），不能在展示层重新引入一次。ok 样本本身节奏更快（≤10s），6 分钟这个窗口对它绰绰有余。
 *
 * 🔴 **这两个数字是两处独立维护的常量**（TS 这边、Rust 那边）——**不要只靠这句注释**
 * 记住"改一边要跟着改另一边"：`manager/src/__tests__/telemetry-cross-language-constants.test.ts`
 * 会直接读 `collector.rs` 源码把 `UNSUPPORTED_REEMIT_INTERVAL` 的值抠出来，跟这个常量
 * 做 `≥` 断言——改 Rust 那边的数字，这条测试会当场变红，不依赖改的人读没读过这条注释
 * （reviewer 2026-09-10 复核指出：只靠注释拴着这条约束，判据是"假设改的人完全不知道这条
 * 纪律，他还会不会犯这个错"——会，因为他在改一个 Rust 文件，不会来读这个 TS 文件）。
 * 6 分钟 = 5 分钟 + 1 分钟余量（网络延迟 + manager 处理时间）。
 */
export const AWAITING_FIRST_REPORT_WINDOW_MS = 6 * 60_000

/** manager 判定一条 ok/failed 读数"陈旧"时给的诊断码——不是 wire 上报的，是 manager 自己
 * 根据 `staleAfterMs` 算出来的，用同一张 `telemetryErrorCodeInfo` 字典（web 端）展示，
 * 跟三个 wire 报的诊断码走同一条渲染路径，不发明第二种"非 ok"展示形态。 */
export const NO_RECENT_REPORT_ERROR_CODE = 'NO_RECENT_REPORT'

/**
 * 把 `StoredTelemetrySample`（`normalizeObservation` 的四态判别联合）转成对外的
 * `TelemetrySampleView`——**这里真的做判断**：`staleAfterMs` 执行（reviewer 2026-09-10
 * 复核指出的真实缺陷，不是"预留态"：`runner-telemetry.ts` 已经把 `staleAfterMs: 30_000`
 * 下发进计划，但此前从来没有任何消费方去比较 `receivedAt` 与它——仓库是纯内存的
 * `latestFor()`，一台 runner 停止上报后，它最后一条读数会**永远**留在页面上、标着
 * "刚刚"，冒充当前值）。
 *
 * 🔴 **`ok`/`failed`/`unsupported` 三态各自用不同的"陈旧"阈值，不是同一个数字**——
 * 这不是疏漏，是三条机制的节奏本来就不一样：
 * ```
 * ok/failed      来自 WindowAggregator/GaugeAggregator 的正常窗口节奏（几秒到几十秒）
 *                ⇒ 阈值用该 instance 自己的 staleAfterMs（30s，plan 里下发的）
 * unsupported    来自 UnsupportedOnce 的低频重发（UNSUPPORTED_REEMIT_INTERVAL = 5 分钟，
 *                collector.rs，上一轮才从"只发一次"改成这个节奏）
 *                ⇒ 阈值用 AWAITING_FIRST_REPORT_WINDOW_MS（6 分钟）——**不是新发明的
 *                魔法数字**：它已经被 `telemetry-cross-language-constants.test.ts`
 *                机制化验证过 `>= UNSUPPORTED_REEMIT_INTERVAL`，复用它就是复用那条
 *                已经证明成立的不等式，不需要再造一个来源不明的常量（team-lead
 *                2026-09-10 裁决①）。
 * ```
 * 如果对 `unsupported` 套用 `staleAfterMs`（30s），一台完全健康、按设计低频重发的
 * runner，会在两次重发之间（4 分 30 秒 / 5 分钟的绝大部分时间）被这个页面误判成
 * "陈旧"——**那不是"runner 停止上报了"，是"这条结构性事实还没到下一次该公告的
 * 时候"**，两者混在一起会制造一次新的"说了但说错了"（正是这条线一直在消灭的那类
 * 东西）。这正是本函数**必须**按 `observation.status` 分流阈值、不能共用一个数字
 * 的理由——这条判断在实现这次修复**之前**就想清楚了，不是套用同一阈值撞车后回头改的
 * （team-lead 原话：先问会不会撞车，不是撞了再修）。
 *
 * `unsupported` 在超过 `AWAITING_FIRST_REPORT_WINDOW_MS` 仍未刷新时同样翻 `stale`——
 * 这就是上一版文档里记的"已知缺口"（曾经上报 unsupported 的 runner 彻底下线，最后一条
 * 诊断会永远冻结）：现在用一个已有来源的值补上了，不再是遗留。
 */
function toSampleView(stored: StoredTelemetrySample, now: number, staleAfterMs: number): TelemetrySampleView {
  const { observation, receivedAt } = stored
  const age = now - receivedAt
  switch (observation.status) {
    case 'ok':
      if (age > staleAfterMs) return { state: 'stale', errorCode: NO_RECENT_REPORT_ERROR_CODE, receivedAt }
      return { state: 'ok', value: observation.value, receivedAt }
    case 'failed':
      if (age > staleAfterMs) return { state: 'stale', errorCode: NO_RECENT_REPORT_ERROR_CODE, receivedAt }
      return { state: 'failed', errorCode: observation.errorCode, receivedAt }
    case 'unsupported':
      if (age > AWAITING_FIRST_REPORT_WINDOW_MS) return { state: 'stale', errorCode: NO_RECENT_REPORT_ERROR_CODE, receivedAt }
      return { state: 'unsupported', errorCode: observation.errorCode, receivedAt }
    case 'stale':
      // wire 今天没有任何路径会真的报 stale（Rust `SampleStatus` 枚举没有这个 variant）
      // ——万一以后有，已经陈旧的东西再陈旧一次没有意义，原样透传它自己的 errorCode。
      return { state: 'stale', errorCode: observation.errorCode, receivedAt }
  }
}

export function apiRunnerTelemetryRoute(deps: AppDeps) {
  const { db, config, telemetrySampleStore } = deps
  const app = new Hono<{ Variables: SessionVariables }>()

  app.get('/', sessionAuth(db, config), (c) => {
    const t = now()
    // 🔴 每次请求都从 `deps.managerStartedAt` 重新读取，不在函数顶部解构成一个固定常量
    // ——解构会在路由挂载那一刻把值拷贝死，后续任何变化（生产上这个值本来确实不该变；
    // 但测试需要能模拟"manager 已经启动很久"这个场景）都读不到。这不是"为了测试而扭曲
    // 生产代码"：生产路径下 `deps.managerStartedAt` 本来就只在进程启动时写一次，这里改成
    // 引用读取对生产行为零影响，只是让代码诚实地反映"这个字段活在 deps 上，不是路由自己的"。
    const managerStartedAt = deps.managerStartedAt
    const withinAwaitingWindow = t - managerStartedAt < AWAITING_FIRST_REPORT_WINDOW_MS

    const rows = db.select().from(runnersTable).orderBy(runnersTable.name).all()
    const runners = rows.map((row) => {
      const online = row.state === 'active' && row.lastHeartbeatAt !== null && t - row.lastHeartbeatAt <= HEARTBEAT_OFFLINE_MS

      const samples: Record<string, TelemetrySampleView> = {}
      // 🔴 遍历源是 registry 全集（TELEMETRY_DEFINITIONS），不是 CURRENT_PLAN_INSTANCES——
      // 见 schema/api.ts 里 `definitions` 字段的文档：遍历计划本身永远看不到"没参与计划"
      // 这一态，那样 not-planned 分支就是死代码。
      for (const definition of TELEMETRY_DEFINITIONS) {
        if (!wasDefinitionEverPlanned(definition.definitionId)) {
          samples[definition.definitionId] = { state: 'not-planned' }
          continue
        }
        // wasDefinitionEverPlanned 为 true ⇒ CURRENT_PLAN_INSTANCES 里必有一条 definitionId
        // 与它相同的 instance（两者是同一个判据的两种问法）——不会是 undefined。
        const instance = CURRENT_PLAN_INSTANCES.find((i) => i.definitionId === definition.definitionId)
        if (!instance) {
          throw new Error(
            `wasDefinitionEverPlanned('${definition.definitionId}') 返回 true，但 CURRENT_PLAN_INSTANCES 里找不到对应实例——两者已经不一致，这是代码 bug 不是运行时输入问题`,
          )
        }
        const stored = telemetrySampleStore.latestFor(row.id, instance.instanceId)
        if (!stored) {
          samples[definition.definitionId] = withinAwaitingWindow ? { state: 'awaiting-first-report' } : { state: 'missing' }
          continue
        }
        samples[definition.definitionId] = toSampleView(stored, t, instance.staleAfterMs)
      }

      return { runnerId: row.id, runnerName: row.name, online, samples }
    })

    const res = listApiRunnerTelemetry.res.parse({
      managerStartedAt,
      definitions: TELEMETRY_DEFINITIONS.map((d) => ({ definitionId: d.definitionId })),
      runners,
    })
    return c.json(res)
  })

  return app
}
