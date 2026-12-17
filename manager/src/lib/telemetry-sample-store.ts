// manager/src/lib/telemetry-sample-store.ts
//
// runner-telemetry-v1 样本的**内存**去重与暂存（T5，docs/design/33 §五·T5 清单 A⑤⑥）。
//
// 【为什么内存不落库】同 `lib/tunnel-registry.ts` 文件头的理由：这是"最近收到过什么"的
// 暂存，manager 重启后 runner 的本地缓冲（`SampleBuffer`，T4）还在，下一次上报周期会把
// 当前状态重新送过来——不需要跨进程持久化，落库只会多一层"重启后一份陈旧数据"的问题。
//
// 【去重键，32 号 §177 的身份键】(runnerId, instanceId, definitionId, definitionRevision,
// collectorEpoch, sampleSeq)。🔴 **collectorEpoch 必须在键里**：采集器实例重建（进程内
// task 重启 / 计划变更）后 `sampleSeq` 从 1 重新开始是**合法**的——把 (instanceId, sampleSeq)
// 当唯一键会把新实例的第一条样本误判成旧实例同序号那条的重复。wire 层已有反证测试钉住这条
// （`schema/__tests__/telemetry.test.ts` "collectorEpoch 是必填的样本身份字段"用例里
// "不同 epoch + 同 seq 是合法样本"那一断言）——这里的去重逻辑必须跟那条不变量一致。
//
// 【ack 三态语义，必须从第一天起说真话（runner-telemetry.ts 文件头已经讲过这条为什么重要）】
//   accepted  —— 这个身份键**第一次**被存下来了，runner 可以丢弃本地这一份
//   duplicate —— 同一个键、**内容也相同**的重发——已经存过，同样可以安全丢弃
//   rejected  —— 同一个键、内容**不同**——冲突，不后写覆盖（同 key 内容不同视为冲突，不是
//                谁最后到谁赢；哪个内容才是"对的"不由这一层判断，这里只负责如实报告冲突）

import type { TelemetryAckOutcome, TelemetrySample } from '../../schema/telemetry.ts'
import type { NormalizedTelemetryObservation } from './telemetry-normalize.ts'

/**
 * 内部存储形态——含原始 wire `sample`，只在本文件内部用于去重内容比对（`sameContent`），
 * **不对外导出**。见下方 `StoredTelemetrySample` 的文档注释：对外形态刻意不带 `sample`。
 */
interface InternalStoredSample {
  readonly runnerId: string
  readonly sample: TelemetrySample
  readonly observation: NormalizedTelemetryObservation
  readonly receivedAt: number
}

/**
 * 一条已接受样本对外可见的存储形态（`latestFor()` 的返回类型，供未来 T6+ 消费）。
 *
 * 🔴 T5 复核③：刻意**不包含**原始 wire `sample`，只暴露规范化后的 `observation`——
 * `normalizeObservation` 会在 scope 不合法等情况下把 `status=ok` 的样本强制覆盖成
 * `unsupported/UNKNOWN_SCOPE`（`telemetry-normalize.ts`），但覆盖只发生在这一层：wire 上
 * 的 `sample.value` 依然是那个原始、已被判定为不可信的值。如果这个类型继续把 `sample` 一起
 * 递给消费方，消费方结构上就能绕过 `observation` 直接读 `sample.value`，拿到一个"看起来是
 * ok"、实际已被丢弃的读数——这条路径不该靠"文档提醒别这么用"关闭，应该让它在类型层面就不
 * 存在（§㊽：假设读它的人完全不知道这条规矩，还会不会犯这个错——不narrow就会）。
 * `latestFor()` 今天 0 生产调用点，是收窄这个形状代价最低的时刻；`sample` 仍然留在内部
 * `InternalStoredSample`（`ingest()` 的去重比对需要原始 wire 内容），只是不再对外可见。
 */
export interface StoredTelemetrySample {
  readonly runnerId: string
  readonly observation: NormalizedTelemetryObservation
  readonly receivedAt: number
}

export interface TelemetryIngestResult {
  readonly outcome: TelemetryAckOutcome
  /** 仅 outcome=rejected 时有意义——诊断用（如 conflicting-content）。 */
  readonly reason?: string
}

/**
 * 🔴 T5 复核 E（主修，team-lead 2026-09-10 裁决）：key 编码从"分隔符拼接"换成**单射编码**
 * （`JSON.stringify` 数组）——字段之间的边界由 JSON 数组/字符串语法本身保证（逗号分隔
 * 元素、引号包裹字符串、引号内容按 JSON 转义规则处理），不依赖"这批字段值里恰好不会出现
 * 某个特定分隔符字符"这个假设。
 *
 * 为什么原来的分隔符方案不够：舍弃分隔符方案不是因为它今天能被利用——**实测过，今天不能**
 * （六个字段里 `definitionRevision`/`sampleSeq` 是 `z.number()`，数字的字符串形式不可能
 * 含 NUL 或任何分隔符字符，相邻两个 string 字段之间夹着 number 字段，穷举 324 个
 * schema-合法 tuple、52326 对比较，碰撞数 = 0）。真正的问题是**这份"今天安全"寄生在一个
 * 偶然结构上**——six 个字段里恰好没有相邻两个 string 类型。谁把 `definitionRevision` 改成
 * string、或往 key 里加第 7 个 string 字段，当场变得可利用，**而 `dedupKey`/`latestKey`
 * 这两个函数本身在那次改动的 diff 里可能一行都不会出现**（改的是别处的字段类型，不是这里）
 * ——这正是 §㊻ 的形态：一条防线的有效性依赖一个从未被检查过、也不会被未来的改动检查到的
 * 前提。单射编码把这份依赖直接消掉：不管以后往 key 里塞几个什么类型的字段，`JSON.stringify`
 * 都不会产生歧义边界。
 *
 * `schema/telemetry.ts` 里给 `telemetryName`/`telemetryRevision`/`telemetryCollectorEpoch`
 * 追加的"拒绝控制字符"校验依然保留，但角色降级成纵深防御，不再是这里的承重结构——
 * 详见那边 `CONTROL_CHAR_PATTERN` 的文档。
 *
 * 前提：六个参与编码的字段在 `telemetrySample` 里全部是必填（非 `.optional()`），
 * `JSON.stringify` 不会把其中任何一个静默丢成 `undefined`（那会破坏单射性——两条本该不同
 * 的样本可能因为都缺了同一个可选字段而编码成同一个数组形状）；`runnerId` 由调用方
 * （`runnerAuth` 中间件解出的 token 归属）传入，同样保证非空字符串。
 */
function dedupKey(runnerId: string, sample: TelemetrySample): string {
  return JSON.stringify([
    runnerId,
    sample.instanceId,
    sample.definitionId,
    sample.definitionRevision,
    sample.collectorEpoch,
    sample.sampleSeq,
  ])
}

function latestKey(runnerId: string, instanceId: string): string {
  return JSON.stringify([runnerId, instanceId])
}

/** 内容是否与已存的那条**逐字段相同**——用于区分"重发（可丢弃）"与"冲突（拒绝）"。
 * 用 JSON.stringify 比对而不是逐字段手写：字段一多，手写比对函数本身就会漏字段
 * （跟 `schema/telemetry.ts` 里"手工维护第二份表会漏改"是同一条纪律，§㊽）。
 * 前提：`TelemetrySample` 里的字段全是基本类型/数组（zod 已经校验过形状），不含引用相等
 * 敏感的内容（如 Map/Set/函数），JSON.stringify 深比对在这里是安全的。 */
function sameContent(a: TelemetrySample, b: TelemetrySample): boolean {
  return JSON.stringify(a) === JSON.stringify(b)
}

/** `InternalStoredSample` → 对外形态：丢掉 `sample`，只留规范化结果。见 `StoredTelemetrySample` 的文档。 */
function toPublic(internal: InternalStoredSample): StoredTelemetrySample {
  return { runnerId: internal.runnerId, observation: internal.observation, receivedAt: internal.receivedAt }
}

const DEFAULT_MAX_DEDUP_ENTRIES = 10_000

export class TelemetrySampleStore {
  private readonly byKey = new Map<string, InternalStoredSample>()
  private readonly latestByInstance = new Map<string, InternalStoredSample>()
  private readonly maxDedupEntries: number

  constructor(maxDedupEntries = DEFAULT_MAX_DEDUP_ENTRIES) {
    this.maxDedupEntries = Math.max(1, maxDedupEntries)
  }

  /**
   * 接收一条**已确定 definition 合法**的样本（definitionId/definitionRevision 是否认识由
   * 调用方在这之前用 `findDefinition` 判断——完全不认识的 definition 不该走到这里，见
   * `runner-telemetry.ts` 的 `unknown-definition` rejected 分支）。本方法只回答
   * "这个身份键之前见过没有、内容是否一致"，不做业务校验。
   */
  ingest(runnerId: string, sample: TelemetrySample, observation: NormalizedTelemetryObservation, now: number): TelemetryIngestResult {
    const key = dedupKey(runnerId, sample)
    const existing = this.byKey.get(key)
    if (existing) {
      if (sameContent(existing.sample, sample)) {
        return { outcome: 'duplicate' }
      }
      return { outcome: 'rejected', reason: 'conflicting-content' }
    }
    const stored: InternalStoredSample = { runnerId, sample, observation, receivedAt: now }
    this.byKey.set(key, stored)
    // 有界去重窗口：按插入顺序淘汰最旧键，防止长期运行内存无限增长（latestByInstance 独立保留）。
    while (this.byKey.size > this.maxDedupEntries) {
      const oldestKey = this.byKey.keys().next().value
      if (oldestKey === undefined) break
      this.byKey.delete(oldestKey)
    }
    this.latestByInstance.set(latestKey(runnerId, sample.instanceId), stored)
    return { outcome: 'accepted' }
  }

  /** 供未来（T6+ 评分/UI）消费：某个 runner 某个 instance 最近一次被接受的样本（规范化后的
   * `observation`，不含原始 wire `sample`——见 `StoredTelemetrySample` 的文档）。
   * T5 本身没有消费方——跟 T4 的 `SampleBuffer` 同一个形状：先把管道建对、建完整，
   * 不为了"这批还没有消费者"就不建真的。 */
  latestFor(runnerId: string, instanceId: string): StoredTelemetrySample | undefined {
    const internal = this.latestByInstance.get(latestKey(runnerId, instanceId))
    return internal ? toPublic(internal) : undefined
  }

  /** 仅供测试/诊断：当前仓库存了多少条不同身份键。不是产品需求，业务代码不应依赖它。 */
  size(): number {
    return this.byKey.size
  }
}
