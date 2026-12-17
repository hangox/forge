// manager/src/lib/capabilities.ts
//
// #74：per-job 能力协商。job 需要哪些能力，是「job 配置」的纯派生——manager 提交构建时从
// `config` 现算，存进 Job 模型的 `requiredCapabilities`（不单独落库，能从 config 重新推导，
// 避免维护一份与 config 同步的冗余列）。调度时 picker 只把 job 派给「已报能力 ⊇ 所需能力」的
// runner。
//
// 能力名注册表在 `schema/protocol.ts::CONTROL_CAPABILITIES`（单一真相源，经 `_protocol.json`
// 流入 Rust 生成常量）。新增能力时：①在注册表加名字；②在这里接好「什么 job 配置需要它」的派生。

import type { JobConfig } from '../../schema/entities.ts'
import type { ControlCapability } from '../../schema/protocol.ts'

/** 由 job 配置派生「这次构建需要哪些 runner 能力」。按配置分别要求构建流量中继或执行计划协议：
 *  `config.relay?.enabled` 为真时，job 需要 runner 具备 `job.relay.client.v1`（能在 client↔runner
 *  之间起反向隧道）。executionPlan 要求 job.execution-plan.v1；两者均未声明则不要求额外能力。
 *
 * 【#113 向后兼容，重要】`config.relay` 用可选访问——`relay` 字段是 #36 才加进 JobConfig 的，
 *  数据库里 #36 之前落库的历史 job 行，其 `config` JSON 根本没有 `relay` 键。drizzle 的
 *  `$type<JobConfig>()` 只做类型断言、不会补 zod 默认值（`.default` 只对新提交的请求体生效），
 *  所以 `rowToJob` 拿 `row.config` 重算能力时，`config.relay` 在旧行上就是运行时 undefined——
 *  直接 `config.relay?.enabled` 会抛 TypeError，把 POST /v1/builds 打成 500。这里必须是
 *  `config.relay?.enabled`，不能用类型系统给的「relay 恒存在」假设。 */
export function requiredCapabilities(config: JobConfig): ControlCapability[] {
  const caps: ControlCapability[] = []
  if (config.relay?.enabled) caps.push('job.relay.client.v1')
  // 只表示执行协议已实现，不是机器工具链能力检测。
  if (config.executionPlan !== undefined) caps.push('job.execution-plan.v1')
  return caps
}
