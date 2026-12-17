// manager/src/lib/telemetry-normalize.ts
//
// wire 上的 `TelemetrySample`（open string status，见 schema/telemetry.ts 文件头「分层：wire
// 宽松、入口严格」）→ 内部**封闭四态判别联合**（T5，docs/design/33 §五·T5 清单 A②）。
//
// 【为什么单独一层，不是在路由里内联判断】32 号 §3.2 原文：「原始 wire 需要开放解析，内部
// 必须立刻转成封闭类型；不是把松散的 Option<f64>+bool 一路传进 picker」。这个函数就是
// wire→内部那道唯一的转换点——它之后产出的 `NormalizedTelemetryObservation` 在 TypeScript
// 的判别联合下，任何"忘了处理某一态"的消费代码都是编译期报错，不是运行时兜底成 0/null。

import type { TelemetrySample } from '../../schema/telemetry.ts'
import { isLegalScope, type TelemetryDefinition } from './telemetry-registry.ts'

export type NormalizedTelemetryObservation =
  | { status: 'ok'; value: unknown }
  | { status: 'failed'; errorCode?: string }
  | { status: 'unsupported'; errorCode?: string }
  | { status: 'stale'; errorCode?: string }

const KNOWN_STATUSES = new Set(['ok', 'failed', 'unsupported', 'stale'])

/**
 * 规范化一条已通过 wire schema 校验的样本。**调用方必须先用 `findDefinition` 拿到
 * definition**——本函数不做"这个 definitionId 认不认识"的判断，那个分支在路由层就该拦下
 * （见 `runner-telemetry.ts` 的 `unknown-definition` rejected ack，跟这里的 UNKNOWN_SCOPE
 * 不是同一类：definitionId 完全不认识时 manager 连该信号的形状都不知道，没有"规范化"的
 * 基础；scope 不认识只是一个信号内部的一个字段没通过，信号本身还是认识的）。
 *
 * 🔴 **scope 不合法 ⇒ 强制覆盖成 unsupported + UNKNOWN_SCOPE，不管 wire 上原来报的是什么
 * status**（A②，team-lead/qa 已拍板）：一个 scope 是 manager 不认识的值时，即使 runner
 * 自己报的是 `status=ok` 带着一个具体数值，manager 也不能相信这个数值——它可能来自一个
 * 拼写错误的配置、或者一个还没进 registry 的新 scope，manager 没有曲线/口径去解释它。
 */
export function normalizeObservation(
  sample: TelemetrySample,
  definition: TelemetryDefinition,
): NormalizedTelemetryObservation {
  if (!isLegalScope(definition, sample.scope)) {
    return { status: 'unsupported', errorCode: 'UNKNOWN_SCOPE' }
  }
  switch (sample.status) {
    case 'ok':
      return { status: 'ok', value: sample.value }
    case 'failed':
      return { status: 'failed', errorCode: sample.errorCode }
    case 'unsupported':
      return { status: 'unsupported', errorCode: sample.errorCode }
    case 'stale':
      return { status: 'stale', errorCode: sample.errorCode }
    default:
      // 未知 status：wire 层的承诺是「放行，不让整批 400，由消费侧隔离该项」——隔离的具体
      // 形态就是这里：不装作认识它，按 unsupported 存，errorCode 里带着原始值方便排查
      // （下一个人看到 UNKNOWN_STATUS:xxx 就知道 runner 报了一个 manager 还没升级认识的状态，
      // 不是"这条信号真的不支持"）。⚠️ `sample.status` 在 wire schema 上是开放字符串
      // （不是封闭 enum，见 schema/telemetry.ts 文件头），这个 default 分支因此是真实可达的，
      // 不是防御性死代码——不能用 `never` 穷尽检查去标注它。
      return { status: 'unsupported', errorCode: `UNKNOWN_STATUS:${sample.status}`.slice(0, 64) }
  }
}

/** 供测试/排障用：这个 status 字符串是不是我们当前认识的四态之一。 */
export function isKnownStatus(status: string): boolean {
  return KNOWN_STATUSES.has(status)
}
