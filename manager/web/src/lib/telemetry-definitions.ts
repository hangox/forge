// manager/web/src/lib/telemetry-definitions.ts
//
// definitionId → 人类可读标签/数值格式化——纯展示层的字典，权威定义仍是 manager 侧
// registry（`manager/src/lib/telemetry-registry.ts`）。这里不重复 registry 的判断逻辑
// （legalScopes 之类），只负责"给一个 definitionId，怎么给人看"。

import { formatBytes } from './format'

export const TELEMETRY_DEFINITION_LABELS: Record<string, string> = {
  'cpu.busy_ratio': 'CPU 忙碌率',
  'memory.available_ratio': '内存可用率',
  // macOS 专属（crates/forge-runner/src/telemetry/memory.rs 的 #[cfg(target_os="macos")]
  // 分支），未参与当前计划——见 runner-telemetry.ts 里 CURRENT_PLAN_INSTANCES 旁的注释。
  'memory.pressure_level': '内存压力等级（macOS）',
  'system.logical_cores': '逻辑核数',
  'system.total_memory_bytes': '总内存',
}

export function telemetryDefinitionLabel(definitionId: string): string {
  return TELEMETRY_DEFINITION_LABELS[definitionId] ?? definitionId
}

/** 按 definitionId 选择展示单位。`value` 是 `unknown`（wire 上就是这么定义的：不同
 * definitionId 的值域不同，manager 不假设"所有信号都是数字"），这里做类型收窄，不是数字
 * 就原样转字符串兜底（不留空白格——T7 裁决④同样适用于"格式化失败"这种边界）。 */
export function formatTelemetryValue(value: unknown, definitionId = ''): string {
  if (typeof value !== 'number') return String(value)
  if (definitionId === 'system.logical_cores') return `${value} 核`
  if (definitionId === 'system.total_memory_bytes') return formatBytes(value)
  return `${(value * 100).toFixed(2)}%`
}
